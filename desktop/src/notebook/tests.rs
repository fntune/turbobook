use gpui_kit::TestAppContext;
use turbobook::protocol::{Cursor, SessionState};

use super::*;

fn completed_cell_run_state(
    run_id: &str,
    cell_id: &str,
    revision: u64,
    kernel_generation: Option<u64>,
) -> RunState {
    RunState {
        id: run_id.into(),
        cell: Some(cell_id.into()),
        revision: Some(revision),
        source: String::new(),
        actor: turbobook::protocol::Actor {
            id: "test-actor".into(),
            kind: ActorKind::Mac,
        },
        started: true,
        outcome: Some(turbobook::protocol::Outcome::Succeeded),
        outputs: OutputRange {
            owner: OutputOwner::Run { id: run_id.into() },
            count: 1,
        },
        duration_ms: Some(1),
        kernel_generation,
    }
}

fn prove_cell_run_in_current_kernel(book: &mut Notebook, cell_id: &str, run_id: &str) {
    let kgen = book.kernel_generation;
    let rev = book
        .state
        .as_mut()
        .and_then(|s| s.cells.iter_mut().find(|c| c.id == cell_id))
        .map(|cell| {
            let rev = cell.result_revision.unwrap_or(cell.revision);
            cell.result_revision = Some(rev);
            cell.result_actor = None;
            rev
        })
        .unwrap_or(1);
    book.upsert_run_with_kernel_generation(
        completed_cell_run_state(run_id, cell_id, rev, kgen),
        false,
        kgen,
    );
}

pub(crate) fn state(revision: u64, source: &str) -> Snapshot {
    Snapshot {
        id: "test".into(),
        path: None,
        lifetime: Lifetime::Editor,
        python: "/usr/local/bin/python3".into(),
        revision,
        saved_revision: 0,
        cells: vec![Cell {
            id: "cell".into(),
            kind: CellKind::Code,
            source: source.into(),
            revision,
            outputs: Vec::new(),
            result_revision: None,
            result_actor: None,
            previous_session: false,
            exec_count: None,
            exec_ms: None,
            collapsed: false,
            output_collapsed: false,
            sql_connection: None,
            sql_into: None,
            cell_view: None,
        }],
        active: None,
        pending: Vec::new(),
        pause: None,
        drafts: Vec::new(),
        editor_count: 1,
        recovery_available: false,
        recovered_drafts: Vec::new(),
        unknown_runs: Vec::new(),
        event: revision,
        stdin_prompt: None,
        kernel_pid: None,
        kernel_rss_bytes: None,
        python_version: None,
        vars_generation: 0,
        backend: Default::default(),
        drive: None,
        draft_generation: 0,
        kernel_generation: 0,
        drive_sync_in_flight: false,
        drive_sync_operation_id: None,
        last_drive_pull_outcome: None,
    }
}

fn accepted_cell(id: &str, revision: u64, sequence: u64, source: &str) -> Reply {
    Reply::AcceptedCell(AcceptedCell {
        cursor: Cursor {
            session: "test".into(),
            sequence,
        },
        id: id.into(),
        revision,
        source: source.into(),
    })
}

#[gpui_kit::test]
fn stream_output_keeps_channel_order_across_replies(cx: &mut TestAppContext) {
    use StreamChannel::{Stderr, Stdout};
    let owner = OutputOwner::Run { id: "run".into() };
    cx.update(|cx| {
        let mut loaded = LoadedOutput::default();
        loaded.append(
            vec![PresentedOutput::Stream(Stdout, "one".into())],
            &owner,
            cx,
        );
        let OutputItem::Stream(_, initial) = &loaded.values[0] else {
            panic!("missing stdout")
        };
        let first_id = initial.entity_id();
        loaded.append(
            vec![
                PresentedOutput::Stream(Stdout, " line\n".into()),
                PresentedOutput::Stream(Stderr, "error".into()),
                PresentedOutput::Stream(Stderr, "\n".into()),
                PresentedOutput::Text("result".into()),
                PresentedOutput::Stream(Stdout, "last".into()),
            ],
            &owner,
            cx,
        );
        assert_eq!(loaded.received, 6);
        let [
            OutputItem::Stream(Stdout, first),
            OutputItem::Stream(Stderr, _),
            OutputItem::Result(value),
            OutputItem::Stream(Stdout, last),
        ] = &loaded.values[..]
        else {
            panic!("stream order changed")
        };
        assert_eq!(first.entity_id(), first_id);
        assert_ne!(first.entity_id(), last.entity_id());
        assert!(matches!(value.as_ref(), PresentedOutput::Text(text) if text == "result"));
    });
}

#[gpui_kit::test]
fn cell_copy_action_requires_text_and_preserves_plot_copy(cx: &mut TestAppContext) {
    use gpui_kit::{ElementId, SharedString, base::Root, test::TestWindowExt as _};
    use turbobook::protocol::Output;

    cx.update(gpui_kit::init);
    let owner = OutputOwner::Cell {
        id: "cell".into(),
        generation: 1,
    };
    let book = cx.update(|cx| cx.new(|cx| Notebook::unconnected(None, cx)));
    let window = cx.open_window(gpui_kit::size(px(1000.), px(640.)), |window, cx| {
        book.update(cx, |book, cx| {
            book.receive(state(1, "display(fig)"), window, cx);
            book.enter_now("cell", false, false, window, cx);
            book.cell_outputs.insert(
                "cell".into(),
                OutputRange {
                    owner: owner.clone(),
                    count: 0,
                },
            );
        });
        Root::new(book.clone(), window, cx)
    });

    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4//8/AAX+Av4N70a4AAAAAElFTkSuQmCC";
    let plot = PresentedOutput::prepare(Output {
        data: [("image/png".into(), png.into())].into(),
        ..Output::default()
    });
    let copy_id = (
        ElementId::from("copy-cell-output"),
        SharedString::from("cell"),
    );
    let outputs = [
        (plot, None),
        (
            PresentedOutput::Stream(StreamChannel::Stdout, "model converged\n".into()),
            Some("model converged\n"),
        ),
        (
            PresentedOutput::Text("loss = 0.071".into()),
            Some("model converged\n\nloss = 0.071"),
        ),
    ];
    for (output, expected) in outputs {
        cx.update_window(window.into(), |_, window, cx| {
            book.update(cx, |book, cx| {
                let pending = Arc::new(());
                book.cell_outputs.get_mut("cell").unwrap().count += 1;
                book.outputs.entry(owner.clone()).or_default().pending = Some(pending.clone());
                book.complete_output(&owner, &pending, Ok(vec![output]), window, cx);
            });
            window.render_frame(cx);
            assert_eq!(
                window.find(("plot-copy", 0_usize)).label(),
                Some("Copy PNG")
            );
            if expected.is_some() {
                assert_eq!(
                    window.find(copy_id.clone()).label(),
                    Some("Copy output text")
                );
                window.click(copy_id.clone(), cx);
            } else {
                assert!(window.try_find(copy_id.clone()).is_none());
            }
        })
        .unwrap();
        if let Some(expected) = expected {
            assert_eq!(cx.read_from_clipboard().unwrap().text().unwrap(), expected);
        }
    }
}

#[gpui_kit::test]
fn output_completion_uses_the_pending_request_across_disconnects(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.add_window(|window, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        notebook.receive(state(1, "1"), window, cx);
        notebook
    });
    window
        .update(cx, |notebook, window, cx| {
            let range = OutputRange {
                owner: OutputOwner::Cell {
                    id: "cell".into(),
                    generation: 1,
                },
                count: 1,
            };
            let pending = Arc::new(());
            notebook.outputs.insert(
                range.owner.clone(),
                LoadedOutput {
                    pending: Some(pending.clone()),
                    requested: range.count,
                    ..Default::default()
                },
            );
            notebook.stream_frame(Err(anyhow::anyhow!("subscription lost")), window, cx);
            notebook.complete_output(
                &range.owner,
                &pending,
                Ok(vec![PresentedOutput::Text("first".into())]),
                window,
                cx,
            );
            assert!(matches!(
                notebook.output(&range, window, cx).values.as_slice(),
                [OutputItem::Result(output)]
                    if matches!(output.as_ref(), PresentedOutput::Text(text) if text == "first")
            ));
            let replacement = Arc::new(());
            notebook.outputs.insert(
                range.owner.clone(),
                LoadedOutput {
                    pending: Some(replacement.clone()),
                    requested: range.count,
                    ..Default::default()
                },
            );
            notebook.complete_output(
                &range.owner,
                &pending,
                Err(anyhow::anyhow!("stale result")),
                window,
                cx,
            );
            let output = notebook.output(&range, window, cx);
            assert!(output.loading && output.error.is_none());
            notebook.complete_output(
                &range.owner,
                &replacement,
                Ok(vec![PresentedOutput::Text("second".into())]),
                window,
                cx,
            );
            assert!(matches!(
                notebook.output(&range, window, cx).values.as_slice(),
                [OutputItem::Result(output)]
                    if matches!(output.as_ref(), PresentedOutput::Text(text) if text == "second")
            ));
        })
        .unwrap();
}

#[gpui_kit::test]
fn only_visible_live_transcripts_refresh_ahead_of_render(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(800.), px(520.)), |window, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        let mut fixture = state(1, "value = 10");
        let first = fixture.cells[0].clone();
        fixture.cells.extend((1..40).map(|index| Cell {
            id: format!("cell-{index}"),
            ..first.clone()
        }));
        fixture.active = Some("run".into());
        notebook.receive(fixture, window, cx);
        let mut run = scratch("run");
        run.cell = Some("cell".into());
        run.outcome = None;
        notebook.upsert_run(run, true);
        notebook
    });
    cx.run_until_parked();

    window
        .update(cx, |notebook, window, cx| {
            let range = &mut notebook.runs.get_mut("run").unwrap().outputs;
            range.count = 2;
            let range = range.clone();
            assert!(notebook.visible_stream_range("run", window).is_none());
            assert!(notebook.output(&range, window, cx).loading);

            let loaded = notebook.outputs.get_mut(&range.owner).unwrap();
            loaded.append(
                vec![PresentedOutput::Stream(
                    StreamChannel::Stdout,
                    "first\n".into(),
                )],
                &range.owner,
                cx,
            );
            assert_eq!(notebook.visible_stream_range("run", window), Some(&range));

            notebook.scroll.scroll_to(ListOffset {
                item_ix: 25,
                offset_in_item: px(0.),
            });
            assert!(notebook.visible_stream_range("run", window).is_none());
            notebook.shell.selected_run = Some("run".into());
            notebook.activity = true;
            notebook.shell.tab = PaneTab::Activity;
            notebook.shell.pane_open = true;
            assert_eq!(notebook.visible_stream_range("run", window), Some(&range));
            notebook.shell.tab = PaneTab::Threads;
            assert!(notebook.visible_stream_range("run", window).is_none());

            notebook.shell.tab = PaneTab::Activity;
            notebook.outputs.get_mut(&range.owner).unwrap().append(
                vec![PresentedOutput::Text("result".into())],
                &range.owner,
                cx,
            );
            assert!(notebook.visible_stream_range("run", window).is_none());
        })
        .unwrap();
}

#[gpui_kit::test]
fn remote_cell_change_keeps_a_local_draft(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.add_window(|window, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        notebook.receive(state(1, "price = 100\nrounding = 2"), window, cx);
        notebook.active = "cell".into();
        notebook.ensure_field("cell", window, cx);
        notebook
    });
    window
        .update(cx, |notebook, window, cx| {
            let input = notebook.fields["cell"].input.clone();
            input.update(cx, |input, cx| {
                input.replace_all("price = 90\nrounding = 2", window, cx);
            });
            notebook.receive(state(2, "price = 100\nrounding = 3"), window, cx);
            assert_eq!(
                notebook.fields["cell"].input.read(cx).value().as_ref(),
                "price = 90\nrounding = 2"
            );
            assert_eq!(notebook.fields["cell"].revision, Some(1));
            assert_eq!(notebook.state.as_ref().unwrap().cells[0].revision, 2);
            assert_eq!(notebook.active, "cell");
        })
        .unwrap();
}

#[gpui_kit::test]
fn clean_cells_adopt_new_source_and_preserve_the_caret(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.add_window(|window, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        notebook.receive(state(1, "x = 'é🙂'"), window, cx);
        notebook.active = "cell".into();
        notebook.ensure_field("cell", window, cx);
        notebook
    });
    window
        .update(cx, |notebook, window, cx| {
            let input = notebook.fields["cell"].input.clone();
            input.update(cx, |field, cx| field.set_selected_range(7..7, cx));
            notebook.receive(state(2, "x = 'é🙂漢'"), window, cx);
            assert_eq!(input.read(cx).value().as_ref(), "x = 'é🙂漢'");
            assert_eq!(input.read(cx).cursor(), 7);
            assert_eq!(notebook.fields["cell"].revision, Some(2));
        })
        .unwrap();
}
pub(crate) fn many_cells(count: usize) -> Snapshot {
    let mut notebook = state(1, "epoch = 6");
    let cell = notebook.cells.pop().unwrap();
    notebook.cells = (0..count)
        .map(|i| Cell {
            id: format!("row-{i}"),
            ..cell.clone()
        })
        .collect();
    notebook
}

#[gpui_kit::test]
fn vim_cell_navigation_reveals_the_target_and_enters_insert(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(900.), px(540.)), |window, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(many_cells(100), window, cx);
        book.enter_now("row-0", false, false, window, cx);
        book
    });
    cx.run_until_parked();
    for (keys, row) in [
        ("ctrl-d shift-g", 99),
        ("g g", 0),
        ("j j j j j j", 6),
        ("k", 5),
        ("end", 99),
        ("home", 0),
    ] {
        cx.simulate_keystrokes(*window, keys);
        cx.run_until_parked();
        window
            .update(cx, |book, _, _| {
                assert_eq!(book.active, format!("row-{row}"), "after {keys}");
                assert!(book.row_visible(row), "after {keys}");
            })
            .unwrap();
    }
    for (keys, mode) in [
        ("i", Mode::Insert),
        ("escape", Mode::Normal),
        ("v l", Mode::Visual),
        ("escape", Mode::Normal),
    ] {
        cx.simulate_keystrokes(*window, keys);
        cx.run_until_parked();
        window
            .update(cx, |book, win, cx| {
                assert_eq!(book.active_mode(), mode);
                assert!(
                    book.fields["row-0"]
                        .input
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(win)
                );
            })
            .unwrap();
    }
}

#[gpui_kit::test]
fn vim_search_handles_keys_before_notebook_shortcuts(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(800.), px(520.)), |window, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        notebook.receive(state(1, "first = 1\nsecond = 2"), window, cx);
        notebook.enter_now("cell", false, false, window, cx);
        notebook
    });
    cx.run_until_parked();
    cx.simulate_keystrokes(*window, "/ s e c");
    window
        .update(cx, |notebook, _, _| {
            assert_eq!(
                notebook
                    .active_prompt()
                    .as_ref()
                    .map(|(_, search)| search.as_str()),
                Some("sec")
            );
            assert!(
                notebook.message.is_none(),
                "Run tried to use the disconnected session"
            );
        })
        .unwrap();
    cx.simulate_keystrokes(*window, "ctrl-enter");
    window
        .update(cx, |notebook, window, cx| {
            let input = notebook.fields["cell"].input.read(cx);
            assert_eq!(notebook.active_mode(), Mode::Normal);
            assert!(notebook.active_prompt().is_none());
            assert_eq!(input.cursor(), 10);
            assert!(input.focus_handle(cx).is_focused(window));
            assert!(
                notebook.message.is_none(),
                "Run tried to use the disconnected session"
            );
        })
        .unwrap();
    cx.simulate_keystrokes(*window, "/ i escape");
    window
        .update(cx, |notebook, window, cx| {
            let input = notebook.fields["cell"].input.read(cx);
            assert_eq!(notebook.active_mode(), Mode::Normal);
            assert_eq!(input.cursor(), 10);
            assert!(input.focus_handle(cx).is_focused(window));
        })
        .unwrap();
}

#[gpui_kit::test]
fn standard_editing_uses_native_keys_and_scopes_run_shortcuts(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        cx.set_global(crate::preferences::Preferences {
            editing_mode: EditingMode::Standard,
            ..Default::default()
        });
    });
    let window = cx.open_window(gpui_kit::size(px(1000.), px(520.)), |window, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        notebook.receive(state(1, "x = 1"), window, cx);
        notebook.enter_now("cell", false, false, window, cx);
        notebook
    });
    cx.run_until_parked();
    cx.simulate_keystrokes(*window, "end i escape h enter h");
    for shortcut in ["shift-enter", "cmd-enter"] {
        window.update(cx, |book, _, _| book.message = None).unwrap();
        cx.simulate_keystrokes(*window, shortcut);
        window
            .update(cx, |book, _, cx| {
                assert_eq!(
                    book.fields["cell"].input.read(cx).value().as_ref(),
                    "x = 1ih"
                );
                assert_eq!(
                    book.message.as_deref(),
                    Some("Reconnect to Python before running a cell.")
                );
            })
            .unwrap();
    }
    window
        .update(cx, |book, window, cx| {
            book.dismiss_notice(cx);
            book.open_pane(window, cx);
        })
        .unwrap();
    cx.simulate_keystrokes(*window, "shift-enter cmd-enter");
    window
        .update(cx, |book, _, _| assert!(book.message.is_none()))
        .unwrap();
}

#[gpui_kit::test]
fn result_and_python_technical_details_copy_to_clipboard(cx: &mut TestAppContext) {
    use gpui_kit::{KeyBinding, base::Root, test::TestWindowExt as _};

    cx.update(|cx| {
        gpui_kit::init(cx);
        cx.bind_keys([KeyBinding::new(
            "cmd-alt-i",
            crate::ShowSessionDetails,
            None,
        )]);
    });
    let window = cx.open_window(gpui_kit::size(px(900.), px(520.)), |window, cx| {
        let book = cx.new(|cx| {
            let mut book = Notebook::unconnected(None, cx);
            let mut snapshot = state(1, "x = 1");
            snapshot.cells[0].result_revision = Some(1);
            book.receive(snapshot, window, cx);
            book.enter_now("cell", false, false, window, cx);
            book
        });
        Root::new(book, window, cx)
    });
    cx.update_window(window.into(), |_, window, cx| {
        window.draw(cx).clear(cx);
        window.click("result-details", cx);
    })
    .unwrap();
    cx.executor().advance_clock(Duration::from_millis(200));
    cx.update_window(window.into(), |_, window, cx| {
        window.draw(cx).clear(cx);
        window.click("copy-technical-details", cx);
    })
    .unwrap();
    let details = cx.read_from_clipboard().unwrap().text().unwrap();
    assert!(details.contains("Actor ID: Unknown"));
    assert!(details.contains("Cell ID: cell"));
    assert!(details.contains("Source revision: 1"));
    cx.simulate_keystrokes(*window, "escape");
    cx.executor().advance_clock(Duration::from_millis(200));
    cx.simulate_keystrokes(*window, "cmd-alt-i");
    cx.executor().advance_clock(Duration::from_millis(200));
    cx.update_window(window.into(), |_, window, cx| {
        window.draw(cx).clear(cx);
        window.click("copy-technical-details", cx);
    })
    .unwrap();
    let details = cx.read_from_clipboard().unwrap().text().unwrap();
    assert!(details.contains("Python path: /usr/local/bin/python3"));
    assert!(details.contains("Session ID: test"));
}

#[gpui_kit::test]
fn ime_geometry_ignores_a_row_start_from_before_an_edit(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(800.), px(520.)), |window, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        notebook.receive(state(1, "abcdef\nx"), window, cx);
        notebook.enter_now("cell", true, false, window, cx);
        notebook
    });
    cx.run_until_parked();

    window
        .update(cx, |notebook, window, cx| {
            notebook.fields["cell"].input.update(cx, |input, cx| {
                let bounds = input.text_bounds().unwrap();
                let previous = input.bounds_for_range(7..7, bounds, window, cx).unwrap();

                input.replace_text_in_range(Some(1..6), "", window, cx);
                assert_eq!(input.text(), "a\nx");
                let fallback = input.bounds_for_range(2..2, bounds, window, cx).unwrap();
                assert_eq!(
                    fallback.top() + input.line_height().unwrap(),
                    previous.top()
                );

                input.set_selected_range(2..2, cx);
                assert!(input.bounds_for_range(2..2, bounds, window, cx).is_none());
            });
        })
        .unwrap();
    cx.run_until_parked();

    window
        .update(cx, |notebook, window, cx| {
            notebook.fields["cell"].input.update(cx, |input, cx| {
                let bounds = input.text_bounds().unwrap();
                let caret = input.bounds_for_range(2..2, bounds, window, cx).unwrap();
                assert_eq!(caret.top(), bounds.top() + input.line_height().unwrap());
            });
        })
        .unwrap();
}

#[gpui_kit::test]
fn remote_output_keeps_the_top_cell_and_marked_text(cx: &mut TestAppContext) {
    use turbobook::protocol::{CellState, Cursor, Output};

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(800.), px(520.)), |window, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        let mut fixture = state(1, "");
        fixture.cells = (0..160)
            .map(|index| Cell {
                id: format!("cell-{index}"),
                kind: CellKind::Code,
                source: "value = 10".into(),
                revision: 1,
                outputs: Vec::new(),
                result_revision: None,
                result_actor: None,
                previous_session: false,
                exec_count: None,
                exec_ms: None,
                collapsed: false,
                output_collapsed: false,
                sql_connection: None,
                sql_into: None,
                cell_view: None,
            })
            .collect();
        notebook.receive(fixture, window, cx);
        notebook.enter_now("cell-14", true, false, window, cx);
        notebook.scroll.scroll_to(ListOffset {
            item_ix: 13,
            offset_in_item: px(19.),
        });
        notebook
    });
    cx.run_until_parked();
    let (before, top) = window
        .update(cx, |notebook, window, cx| {
            let input = notebook.fields["cell-14"].input.clone();
            input.update(cx, |input, cx| {
                input.replace_and_mark_text_in_range(Some(8..10), "候補", Some(0..1), window, cx);
            });
            assert!(
                notebook.fields.len() < 30,
                "The notebook mounted too many editors."
            );
            let top = notebook.scroll.logical_scroll_top();
            let y = notebook.scroll.bounds_for_item(top.item_ix).unwrap().top();
            assert_eq!(notebook.rows[top.item_ix], "cell-13");
            (y, top)
        })
        .unwrap();
    let marked = window
        .update(cx, |notebook, window, cx| {
            let input = notebook.fields["cell-14"].input.clone();
            let marked = input.update(cx, |input, cx| input.marked_text_range(window, cx));
            assert!(marked.is_some());
            let range = OutputRange {
                owner: OutputOwner::Cell {
                    id: "cell-12".into(),
                    generation: 2,
                },
                count: 1,
            };
            notebook.outputs.insert(
                range.owner.clone(),
                LoadedOutput {
                    pending: None,
                    values: vec![OutputItem::Result(Arc::new(PresentedOutput::prepare(
                        Output {
                            text: Some("one line of output\n".repeat(25)),
                            ..Output::default()
                        },
                    )))],
                    has_copyable_result: true,
                    received: 1,
                    requested: 1,
                    error: None,
                    ..Default::default()
                },
            );
            notebook.stream_frame(
                Ok(ReceivedFrame::new(StreamFrame::Change(Box::new(
                    SessionChange {
                        cursor: Cursor {
                            session: "test".into(),
                            sequence: 2,
                        },
                        kind: "run_finished".into(),
                        actor: None,
                        edit: None,
                        state: None,
                        cell: Some(CellChange::Upsert {
                            index: 12,
                            cell: CellState {
                                id: "cell-12".into(),
                                kind: CellKind::Code,
                                source: "value = 10".into(),
                                revision: 1,
                                outputs: range,
                                result_revision: Some(1),
                                result_actor: None,
                                previous_session: false,
                                exec_count: None,
                                exec_ms: None,
                                collapsed: false,
                                output_collapsed: false,
                                sql_connection: None,
                                sql_into: None,
                                cell_view: None,
                            },
                        }),
                        run: None,
                    },
                )))),
                window,
                cx,
            );
            cx.notify();
            marked
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |notebook, window, cx| {
            let after = notebook.scroll.logical_scroll_top();
            assert_eq!(notebook.rows[after.item_ix], "cell-13");
            assert_eq!(after.offset_in_item, top.offset_in_item);
            let bound = notebook.scroll.bounds_for_item(after.item_ix).unwrap();
            assert!((bound.top() - before).abs() <= px(1.));
            let input = notebook.fields["cell-14"].input.clone();
            assert!(input.read(cx).focus_handle(cx).is_focused(window));
            assert_eq!(input.read(cx).value().as_ref(), "value = 候補");
            assert_eq!(
                input.update(cx, |input, cx| input.marked_text_range(window, cx)),
                marked
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn continuous_edits_flush_the_latest_draft_at_the_first_deadline(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(700.), px(500.)), |_, cx| {
        Notebook::unconnected(None, cx)
    });
    for revision in 0..4 {
        window
            .update(cx, |notebook, window, cx| {
                notebook.pending_draft = Some(LocalDraft {
                    cell: None,
                    base_revision: None,
                    base: "".into(),
                    source: Rope::from(format!("print({revision})").as_str()),
                });
                notebook.start_draft_timer(window, cx, |notebook, _, _| {
                    let draft = notebook.pending_draft.clone().unwrap();
                    notebook.message = Some(Draft::from(draft).source);
                });
                assert!(notebook.message.is_none());
            })
            .unwrap();
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(40));
        cx.run_until_parked();
    }
    window
        .update(cx, |notebook, _, _| {
            assert_eq!(notebook.message.as_deref(), Some("print(3)"));
        })
        .unwrap();
}

#[gpui_kit::test]
fn late_edit_ack_keeps_the_newest_published_source(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.add_window(|window, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        notebook.receive(state(1, "value = 10"), window, cx);
        notebook.enter_now("cell", true, false, window, cx);
        notebook
    });
    window
        .update(cx, |notebook, window, cx| {
            let input = notebook.fields["cell"].input.clone();
            input.update(cx, |input, cx| {
                input.replace_all("value = 11", window, cx);
                input.set_selected_range(8..10, cx);
            });
            notebook.receive(state(3, "value = 12"), window, cx);
            assert_eq!(input.read(cx).value().as_ref(), "value = 11");
            notebook.published(
                Ok(accepted_cell("cell", 2, 2, "value = 11")),
                Box::new(|notebook, accepted, window, cx| {
                    assert!(notebook.reconcile_publish_reply(
                        "cell",
                        "value = 11".into(),
                        accepted,
                        window,
                        cx
                    ));
                }),
                window,
                cx,
            );
            assert_eq!(input.read(cx).value().as_ref(), "value = 12");
            assert_eq!(input.read(cx).selected_range(), 8..10);
            assert_eq!(notebook.fields["cell"].revision, Some(3));
            assert!(!notebook.has_draft());
        })
        .unwrap();
}

#[gpui_kit::test]
fn deleted_cell_releases_an_in_flight_publish_with_its_draft_intact(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.add_window(|window, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        notebook.receive(state(1, "value = 10"), window, cx);
        notebook.enter_now("cell", true, false, window, cx);
        notebook
    });
    window
        .update(cx, |notebook, window, cx| {
            let input = notebook.fields["cell"].input.clone();
            input.update(cx, |input, cx| input.replace_all("value = 11", window, cx));
            notebook.note_draft(window, cx);
            notebook.publishing = true;
            notebook.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "test".into(),
                        sequence: 3,
                    },
                    kind: "cell_deleted".into(),
                    actor: None,
                    edit: None,
                    state: None,
                    cell: Some(CellChange::Delete { id: "cell".into() }),
                    run: None,
                },
                window,
                cx,
            );
            notebook.published(
                Ok(accepted_cell("cell", 2, 2, "value = 11")),
                Box::new(|_, _, _, _| panic!("The deleted cell cannot complete publication.")),
                window,
                cx,
            );
            assert!(!notebook.publishing);
            assert!(!notebook.rows.is_empty());
            assert!(notebook.has_draft());
            assert_eq!(input.read(cx).value().as_ref(), "value = 11");
            assert!(
                notebook
                    .message
                    .as_ref()
                    .is_some_and(|message| message.contains("was deleted"))
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn replacement_projection_releases_new_or_edited_cells_deleted_in_a_gap(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    for (draft_cell, deleted, revision) in [("cell", "cell", 2), (EMPTY_CELL, "new", 1)] {
        let window = cx.add_window(|window, cx| {
            let mut notebook = Notebook::unconnected(None, cx);
            notebook.receive(state(1, "value = 10"), window, cx);
            notebook.enter_now(draft_cell, true, false, window, cx);
            notebook
        });
        window
            .update(cx, |notebook, window, cx| {
                let input = notebook.fields[draft_cell].input.clone();
                input.update(cx, |input, cx| input.replace_all("value = 11", window, cx));
                notebook.note_draft(window, cx);
                notebook.publishing = true;
                notebook.published(
                    Ok(accepted_cell(deleted, revision, 2, "value = 11")),
                    Box::new(|_, _, _, _| panic!("The deleted cell cannot complete publication.")),
                    window,
                    cx,
                );
                assert!(notebook.publishing);
                assert!(notebook.has_draft());

                notebook.project(
                    Projection {
                        cursor: Cursor {
                            session: "test".into(),
                            sequence: 3,
                        },
                        state: SessionState {
                            path: None,
                            lifetime: Lifetime::Editor,
                            python: "/usr/local/bin/python3".into(),
                            revision: 3,
                            saved_revision: 0,
                            active: None,
                            pending: Vec::new(),
                            pause: None,
                            drafts: Vec::new(),
                            editor_count: 1,
                            recovery_available: false,
                            recovered_drafts: Vec::new(),
                            unknown_runs: Vec::new(),
                            stdin_prompt: None,
                            kernel_pid: None,
                            kernel_rss_bytes: None,
                            python_version: None,
                            vars_generation: 0,
                            backend: Default::default(),
                            drive: None,
                            draft_generation: 0,
                            kernel_generation: 0,
                            drive_sync_in_flight: false,
                            drive_sync_operation_id: None,
                            last_drive_pull_outcome: None,
                        },
                        cells: Vec::new(),
                        runs: Vec::new(),
                    },
                    window,
                    cx,
                );
                assert!(!notebook.publishing);
                assert!(notebook.has_draft());
                assert_eq!(input.read(cx).text(), "value = 11");
                assert!(notebook.message.as_deref().unwrap().contains("was deleted"));
            })
            .unwrap();
    }
}

#[gpui_kit::test]
fn an_editor_can_open_one_of_two_recovered_drafts_for_the_same_cell(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.add_window(|window, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        let mut fixture = state(1, "base");
        fixture.recovered_drafts = ["first draft", "second draft"]
            .into_iter()
            .map(|source| Draft {
                cell: Some("cell".into()),
                base_revision: Some(1),
                base: "base".into(),
                source: source.into(),
            })
            .collect();
        notebook.receive(fixture, window, cx);
        notebook
    });
    window
        .update(cx, |notebook, window, cx| {
            let drafts = notebook.state.as_ref().unwrap().recovered_drafts.clone();
            notebook.open_recovered_draft(drafts[1].clone(), window, cx);
            assert_eq!(
                notebook.fields["cell"].input.read(cx).text(),
                "second draft"
            );
            notebook.open_recovered_draft(drafts[0].clone(), window, cx);
            assert_eq!(
                notebook.fields["cell"].input.read(cx).text(),
                "second draft"
            );
            assert_eq!(notebook.active, "cell");
        })
        .unwrap();
}

#[gpui_kit::test]
fn hidden_window_applies_results_at_the_same_source_revision(cx: &mut TestAppContext) {
    use turbobook::protocol::{CellState, Cursor};

    cx.update(gpui_kit::init);
    let (sender, receiver) = async_channel::bounded(2);
    let window = cx.add_window(|window, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        notebook.receive(state(1, "value = 10"), window, cx);
        notebook.subscribe(receiver, window, cx);
        notebook
    });
    cx.simulate_window_visibility_change(*window, gpui_kit::WindowVisibility::Hidden);
    for generation in [2, 3] {
        sender
            .try_send(Ok(ReceivedFrame::new(StreamFrame::Change(Box::new(
                SessionChange {
                    cursor: Cursor {
                        session: "test".into(),
                        sequence: generation,
                    },
                    kind: "run_finished".into(),
                    actor: None,
                    edit: None,
                    state: None,
                    cell: Some(CellChange::Upsert {
                        index: 0,
                        cell: CellState {
                            id: "cell".into(),
                            kind: CellKind::Code,
                            source: "value = 10".into(),
                            revision: 1,
                            outputs: OutputRange {
                                owner: OutputOwner::Cell {
                                    id: "cell".into(),
                                    generation,
                                },
                                count: 1,
                            },
                            result_revision: Some(1),
                            result_actor: None,
                            previous_session: false,
                            exec_count: None,
                            exec_ms: None,
                            collapsed: false,
                            output_collapsed: false,
                            sql_connection: None,
                            sql_into: None,
                            cell_view: None,
                        },
                    }),
                    run: None,
                },
            )))))
            .unwrap();
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        window
            .update(cx, |notebook, _, _| {
                assert_eq!(notebook.cell("cell").unwrap().revision, 1);
                assert_eq!(
                    notebook.cell_outputs["cell"].owner,
                    OutputOwner::Cell {
                        id: "cell".into(),
                        generation
                    },
                );
            })
            .unwrap();
    }
}

pub(super) fn scratch(id: &str) -> RunState {
    use turbobook::protocol::{Actor, Outcome};

    RunState {
        id: id.into(),
        cell: None,
        revision: None,
        source: "2 + 2".into(),
        actor: Actor {
            id: "cli".into(),
            kind: ActorKind::Cli,
        },
        started: true,
        outcome: Some(Outcome::Succeeded),
        outputs: OutputRange {
            owner: OutputOwner::Run { id: id.into() },
            count: 0,
        },
        duration_ms: None,
        kernel_generation: None,
    }
}

#[gpui_kit::test]
fn scratch_output_updates_state_without_redrawing_closed_activity(cx: &mut TestAppContext) {
    use turbobook::protocol::Cursor;

    cx.update(gpui_kit::init);
    let window = cx.add_window(|window, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        notebook.receive(state(1, "value = 10"), window, cx);
        notebook.shell.pane_open = false;
        notebook.upsert_run(scratch("scratch"), true);
        notebook
    });
    window
        .update(cx, |notebook, window, cx| {
            let append = |sequence| SessionChange {
                cursor: Cursor {
                    session: "test".into(),
                    sequence,
                },
                kind: "run_output".into(),
                actor: None,
                edit: None,
                state: None,
                cell: None,
                run: Some(RunChange::Output {
                    id: "scratch".into(),
                    outputs: OutputRange {
                        owner: OutputOwner::Run {
                            id: "scratch".into(),
                        },
                        count: sequence as usize,
                    },
                }),
            };
            assert!(!notebook.apply(append(2), window, cx));
            assert_eq!(notebook.runs["scratch"].outputs.count, 2);
            notebook.activity = true;
            assert!(notebook.apply(append(3), window, cx));
            assert_eq!(notebook.runs["scratch"].outputs.count, 3);
        })
        .unwrap();
}

#[gpui_kit::test]
fn first_save_uses_the_project_and_save_as_uses_the_document_folder(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let project = tempfile::tempdir().unwrap();
    let notebook = cx.new(|cx| Notebook::unconnected(None, cx));
    notebook.update(cx, |book, cx| {
        assert_eq!(book.local_save_directory(cx), std::env::home_dir().unwrap());
        book.set_initial_project_root(project.path().to_owned());
        assert_eq!(book.local_save_directory(cx), project.path());
        let nested = project.path().join("analysis");
        book.path = Some(nested.join("loss.tb"));
        assert_eq!(book.local_save_directory(cx), nested);
    });
}

#[gpui_kit::test]
fn activity_measures_only_nearby_runs(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(800.), px(600.)), |window, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        notebook.receive(state(1, "value = 10"), window, cx);
        for index in 0..400 {
            notebook.upsert_run(scratch(&format!("scratch-{index}")), false);
        }
        notebook.activity_scroll.reset(notebook.activity_rows.len());
        notebook.activity = true;
        notebook.shell.tab = PaneTab::Activity;
        notebook.shell.pane_open = true;
        notebook
    });
    cx.run_until_parked();
    window
        .update(cx, |notebook, _, _| {
            assert_eq!(notebook.scratch_count, 400);
            assert_eq!(notebook.activity_rows[0], "scratch-399");
            let viewport = notebook.activity_scroll.viewport_bounds();
            let first = notebook.activity_scroll.bounds_for_item(0).unwrap();
            assert!(viewport.size.height >= first.size.height);
            assert!(first.top() >= viewport.top() && first.bottom() <= viewport.bottom());
            assert!(notebook.activity_scroll.bounds_for_item(25).is_none());
            assert!(notebook.activity_scroll.bounds_for_item(399).is_none());
        })
        .unwrap();
}

#[test]
fn closing_reports_only_the_work_that_this_window_will_stop() {
    let mut snapshot = state(3, "x = 1");
    snapshot.active = Some("active".into());
    snapshot.pending = vec!["first".into(), "second".into()];
    let detail = CloseFacts::new(&snapshot, false, true).detail();
    assert_eq!(
        detail,
        "This notebook has unsaved edits. Closing stops the active run. Closing cancels 2 queued runs."
    );
    snapshot.editor_count = 2;
    assert!(!CloseFacts::new(&snapshot, false, true).needs_prompt());
    assert_eq!(
        CloseFacts::new(&snapshot, true, true).detail(),
        "This notebook has unsaved edits."
    );
    snapshot.editor_count = 1;
    snapshot.lifetime = Lifetime::Headless;
    assert!(!CloseFacts::new(&snapshot, false, true).needs_prompt());
    assert!(
        CloseFacts::new(&snapshot, false, false)
            .detail()
            .contains("unknown")
    );
    assert!(recovery_detail(1).contains("unknown outcome"));
    assert!(recovery_detail(3).contains("3 previous runs"));
    assert!(!recovery_detail(0).contains("unknown"));
}

#[gpui_kit::test]
fn offline_focus_and_close_preserve_unsaved_edits(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(800.), px(520.)), |window, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snapshot = state(3, "x = 1");
        let mut other = snapshot.cells[0].clone();
        other.id = "other".into();
        snapshot.cells.push(other);
        book.receive(snapshot, window, cx);
        book.enter_now("cell", true, false, window, cx);
        book
    });
    cx.run_until_parked();
    window
        .update(cx, |book, window, cx| {
            let input = book.fields["cell"].input.clone();
            input.update(cx, |field, cx| field.set_value("x = 2", window, cx));
            book.note_draft(window, cx);
            cx.notify();
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |book, window, cx| {
            assert!(book.source_readonly("other"));
            book.fields["other"]
                .input
                .read(cx)
                .focus_handle(cx)
                .focus(window, cx);
        })
        .unwrap();
    cx.simulate_keystrokes(*window, "shift-enter i");
    window
        .update(cx, |book, window, cx| {
            assert!(
                book.fields["other"]
                    .input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
            );
            assert_eq!(book.fields["other"].input.read(cx).text(), "x = 1");
            assert_eq!(book.fields["cell"].input.read(cx).text(), "x = 2");
            assert!(book.has_draft());
            book.save(false, false, window, cx);
            assert_eq!(
                book.message.as_deref(),
                Some("Reconnect to Python before saving this notebook.")
            );
            assert!(!book.ask_close(window, cx));
        })
        .unwrap();
    cx.run_until_parked();
    let (title, text) = cx.pending_prompt().unwrap();
    assert_eq!(title, "Close notebook?");
    assert!(text.contains("Reconnect to save your edits before closing."));
    assert_eq!(
        CloseFacts::new(&state(3, "x = 1"), true, false)
            .choices()
            .iter()
            .map(CloseChoice::label)
            .collect::<Vec<_>>(),
        ["Reconnect", "Close Without Saving", "Keep Open"],
    );
    cx.simulate_prompt_answer("Keep Open");
    window
        .update(cx, |book, _, _| assert!(book.has_draft()))
        .unwrap();
}

#[gpui_kit::test]
fn save_notice_uses_the_file_name_and_expires(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.add_window(|_, cx| Notebook::unconnected(None, cx));
    window
        .update(cx, |book, window, cx| {
            book.saved(
                Ok(Reply::Saved {
                    revision: 1,
                    path: "/notebooks/Temperatures.tb".into(),
                    drafts: vec![],
                }),
                None,
                window,
                cx,
            );
            assert_eq!(book.saved_notice(), Some("Saved Temperatures.tb"));
        })
        .unwrap();
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(4));
    cx.run_until_parked();
    window
        .update(cx, |book, _, _| assert!(book.saved_notice().is_none()))
        .unwrap();
}

#[gpui_kit::test]
fn failed_and_unconfirmed_saves_keep_the_window_open(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let handle = cx.add_window(|_, cx| Notebook::unconnected(None, cx));
    for (outcome, expected) in [
        (
            Err(anyhow::anyhow!("Disk is full")),
            "Could not save the notebook.",
        ),
        (Ok(Reply::Ok), "The session did not confirm the save."),
    ] {
        handle
            .update(cx, |book, window, cx| {
                let attempt_id = book.begin_close_attempt();
                book.saved(outcome, Some(attempt_id), window, cx);
                assert!(!book.close.is_awaiting_draft_clear());
                assert_eq!(book.message.as_deref(), Some(expected));
            })
            .unwrap();
        assert_eq!(cx.windows().len(), 1);
    }
}

#[gpui_kit::test]
fn typing_updates_private_drafts_and_only_notifies_for_visible_changes(cx: &mut TestAppContext) {
    use std::{cell::Cell as Counter, rc::Rc};
    cx.update(gpui_kit::init);
    let window = cx.add_window(|w, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        notebook.receive(state(1, "x = 1"), w, cx);
        notebook.enter_now("cell", true, false, w, cx);
        notebook
    });
    cx.run_until_parked();
    let count = Rc::new(Counter::new(0));
    let _observer = window
        .update(cx, |_, _, cx| {
            let count = count.clone();
            let entity = cx.entity();
            App::observe(cx, &entity, move |_, _| count.set(count.get() + 1))
        })
        .unwrap();

    cx.simulate_input(*window, "#");
    window
        .update(cx, |n, _, _| {
            assert_eq!(
                n.pending_draft.as_ref().unwrap().source.to_string(),
                "#x = 1"
            );
            assert_eq!(
                count.get(),
                1,
                "offline editing makes the other sources read-only"
            );
        })
        .unwrap();
    cx.simulate_input(*window, " ");
    assert_eq!(
        count.get(),
        1,
        "further private typing only changes the edited field"
    );
    cx.simulate_keystrokes(*window, "backspace");
    assert_eq!(count.get(), 1);
    cx.simulate_keystrokes(*window, "backspace");
    window
        .update(cx, |n, _, _| {
            assert!(!n.has_draft());
            assert_eq!(count.get(), 2);
            n.state.as_mut().unwrap().saved_revision = 1;
        })
        .unwrap();
    // On a saved notebook the same edit first shows the unsaved title, then clears it.
    cx.simulate_input(*window, "#");
    assert_eq!(count.get(), 3);
    cx.simulate_keystrokes(*window, "backspace");
    assert_eq!(count.get(), 4);
    window
        .update(cx, |n, _, _| {
            let state = n.state.as_mut().unwrap();
            state.saved_revision = 0;
            state.cells[0].result_revision = Some(1);
        })
        .unwrap();
    // A private edit also changes the result's source label on an unsaved notebook.
    cx.simulate_input(*window, "#");
    assert_eq!(count.get(), 5);
    cx.simulate_keystrokes(*window, "backspace");
    assert_eq!(count.get(), 6);
    window
        .update(cx, |n, w, cx| {
            n.state.as_mut().unwrap().cells[0].result_revision = None;
            n.open_inline("cell", w, cx);
            n.fields["cell"]
                .input
                .read(cx)
                .focus_handle(cx)
                .focus(w, cx);
        })
        .unwrap();
    cx.run_until_parked();
    let before = count.get();
    cx.simulate_input(*window, "#");
    assert_eq!(
        count.get(),
        before + 1,
        "the ask form must expose Publish draft and ask"
    );
}

#[gpui_kit::test]
fn draft_acknowledgements_update_session_state_without_requesting_a_redraw(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let window = cx.add_window(|w, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        notebook.receive(state(1, "x = 1"), w, cx);
        notebook
    });
    window
        .update(cx, |n, w, cx| {
            let mut meta = SessionState {
                path: None,
                lifetime: Lifetime::Editor,
                python: "/other/python".into(),
                revision: 1,
                saved_revision: 0,
                active: None,
                pending: vec![],
                pause: None,
                drafts: vec!["cell".into()],
                editor_count: 2,
                recovery_available: false,
                recovered_drafts: vec![],
                unknown_runs: vec![],
                stdin_prompt: None,
                kernel_pid: None,
                kernel_rss_bytes: None,
                python_version: None,
                vars_generation: 0,
                backend: Default::default(),
                drive: None,
                draft_generation: 0,
                kernel_generation: 0,
                drive_sync_in_flight: false,
                drive_sync_operation_id: None,
                last_drive_pull_outcome: None,
            };
            let change = |meta: &SessionState, sequence| SessionChange {
                cursor: Cursor {
                    session: "test".into(),
                    sequence,
                },
                kind: "draft_changed".into(),
                actor: None,
                edit: None,
                cell: None,
                run: None,
                state: Some(meta.clone()),
            };
            assert!(!n.apply(change(&meta, 2), w, cx));
            let state = n.state.as_ref().unwrap();
            assert_eq!(state.event, 2);
            assert_eq!(state.editor_count, 2);
            assert_eq!(state.drafts, ["cell"]);
            assert_eq!(state.python, meta.python);
            meta.drafts.clear();
            assert!(!n.apply(change(&meta, 3), w, cx));
            assert!(n.state.as_ref().unwrap().drafts.is_empty());
            meta.saved_revision = meta.revision;
            assert!(n.apply(change(&meta, 4), w, cx));
            meta.pending.push("queued".into());
            assert!(n.apply(change(&meta, 5), w, cx));
            meta.unknown_runs.push("lost".into());
            assert!(n.apply(change(&meta, 6), w, cx));
        })
        .unwrap();
}

#[test]
fn save_as_sets_overwrite_while_in_place_save_does_not() {
    let save_as = Notebook::save_request(4, Some(PathBuf::from("/tmp/existing.tb")), true);
    assert_eq!(
        save_as,
        Request::Save {
            revision: 4,
            path: Some(PathBuf::from("/tmp/existing.tb")),
            overwrite: true,
            strip_outputs: false,
        }
    );
    let save = Notebook::save_request(4, None, false);
    assert_eq!(
        save,
        Request::Save {
            revision: 4,
            path: None,
            overwrite: false,
            strip_outputs: false,
        }
    );
}

#[gpui_kit::test]
fn markdown_cells_preview_edit_toggle_and_advance_on_shift_enter(cx: &mut TestAppContext) {
    use gpui_kit::base::test_support::snapshots;
    use turbobook::protocol::CellState;

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(900.), px(600.)), |window, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        let mut snapshot = state(1, "# Heading\n\nSome **bold** text");
        snapshot.cells[0].id = "md".into();
        snapshot.cells[0].kind = CellKind::Markdown;
        snapshot.cells[0].exec_count = Some(9);
        snapshot.cells.push(Cell {
            id: "code".into(),
            kind: CellKind::Code,
            source: "x = 1".into(),
            revision: 1,
            outputs: Vec::new(),
            result_revision: None,
            result_actor: None,
            previous_session: false,
            exec_count: Some(2),
            exec_ms: Some(42),
            collapsed: false,
            output_collapsed: false,
            sql_connection: None,
            sql_into: None,
            cell_view: None,
        });
        notebook.receive(snapshot, window, cx);
        notebook.active = "md".into();
        notebook.ensure_field("md", window, cx);
        notebook.focus.focus(window, cx);
        notebook
    });
    cx.run_until_parked();

    // Preview mode initially: not editing, highlighter is plaintext, Run button hidden for MD cell.
    window
        .update(cx, |notebook, window, cx| {
            assert!(!notebook.is_markdown_editing("md"));
            assert_eq!(notebook.fields["md"].kind, CellKind::Markdown);
            assert_eq!(
                notebook.fields["md"].input.read(cx).language_name(),
                "plaintext"
            );
            let labels: Vec<_> = snapshots(window)
                .into_iter()
                .filter_map(|e| e.label().map(str::to_owned))
                .collect();
            assert!(!labels.iter().any(|l| l == "Markdown source for cell 1"));
            // Only the Code cell and trailing new-cell slot should expose Run buttons (NOT the Markdown cell).
            assert_eq!(
                labels.iter().filter(|l| l.starts_with("Run cell")).count(),
                2
            );
        })
        .unwrap();

    // Pressing Enter in command mode enters Markdown edit mode.
    cx.simulate_keystrokes(*window, "enter");
    window
        .update(cx, |notebook, window, cx| {
            assert!(notebook.is_markdown_editing("md"));
            assert!(
                notebook.fields["md"]
                    .input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
            );
        })
        .unwrap();

    // Pressing Escape in Vim Normal mode returns to preview mode.
    cx.simulate_keystrokes(*window, "escape");
    window
        .update(cx, |notebook, window, _| {
            assert!(!notebook.is_markdown_editing("md"));
            assert!(notebook.focus.is_focused(window));
        })
        .unwrap();

    // Entering edit mode and pressing Shift+Enter renders preview and advances to next cell.
    window
        .update(cx, |notebook, window, cx| {
            notebook.edit_markdown("md", true, window, cx);
            assert!(notebook.is_markdown_editing("md"));
        })
        .unwrap();
    cx.run_until_parked();
    cx.simulate_keystrokes(*window, "shift-enter");
    window
        .update(cx, |notebook, window, _| {
            assert!(!notebook.is_markdown_editing("md"));
            assert_eq!(notebook.active, "code");
            assert!(notebook.focus.is_focused(window));
            assert!(notebook.message.is_none());
        })
        .unwrap();

    // Remote CellChange::Upsert changing cell kind updates highlighter and placeholder.
    window
        .update(cx, |notebook, window, cx| {
            notebook.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "test".into(),
                        sequence: 2,
                    },
                    kind: "cell_kind_changed".into(),
                    actor: None,
                    edit: None,
                    state: None,
                    cell: Some(CellChange::Upsert {
                        index: 0,
                        cell: CellState {
                            id: "md".into(),
                            kind: CellKind::Code,
                            source: "# Heading\n\nSome **bold** text".into(),
                            revision: 2,
                            outputs: OutputRange {
                                owner: OutputOwner::Cell {
                                    id: "md".into(),
                                    generation: 1,
                                },
                                count: 0,
                            },
                            result_revision: None,
                            result_actor: None,
                            previous_session: false,
                            exec_count: None,
                            exec_ms: None,
                            collapsed: false,
                            output_collapsed: false,
                            sql_connection: None,
                            sql_into: None,
                            cell_view: None,
                        },
                    }),
                    run: None,
                },
                window,
                cx,
            );
            assert_eq!(notebook.fields["md"].kind, CellKind::Code);
            assert_eq!(
                notebook.fields["md"].input.read(cx).language_name(),
                "python"
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn soft_wrap_and_long_cells_grow_beyond_thirteen_lines(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let long_source = (1..=20)
        .map(|i| format!("x_{i} = {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let wrapped_source = format!("long_text = '{}'", "abcdefghij".repeat(35));
    let window = cx.open_window(gpui_kit::size(px(620.), px(700.)), |window, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        let mut snapshot = state(1, &long_source);
        snapshot.cells[0].id = "multi".into();
        snapshot.cells.push(Cell {
            id: "wrapped".into(),
            kind: CellKind::Code,
            source: wrapped_source.clone(),
            revision: 1,
            outputs: Vec::new(),
            result_revision: None,
            result_actor: None,
            previous_session: false,
            exec_count: None,
            exec_ms: None,
            collapsed: false,
            output_collapsed: false,
            sql_connection: None,
            sql_into: None,
            cell_view: None,
        });
        notebook.receive(snapshot, window, cx);
        notebook.ensure_field("multi", window, cx);
        notebook.ensure_field("wrapped", window, cx);
        notebook
    });
    cx.run_until_parked();
    window
        .update(cx, |notebook, _, cx| {
            assert_eq!(
                notebook.fields["multi"].lines, 20,
                "multi-line cells must grow naturally past the old 13-line cap"
            );
            let wrapped_rows = notebook.fields["wrapped"]
                .input
                .read(cx)
                .display_map()
                .display_row_count();
            assert!(
                wrapped_rows > 1,
                "expected soft wrap to produce multiple display rows, got {wrapped_rows}"
            );
            assert_eq!(notebook.fields["wrapped"].lines, wrapped_rows);
        })
        .unwrap();
}

#[gpui_kit::test]
fn cell_nav_shortcuts_handle_a_b_dd_move_duplicate_and_kind_toggle(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(800.), px(520.)), |window, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        let mut snapshot = state(1, "x = 1");
        snapshot.cells.push(Cell {
            id: "second".into(),
            kind: CellKind::Code,
            source: "y = 2".into(),
            revision: 1,
            outputs: Vec::new(),
            result_revision: None,
            result_actor: None,
            previous_session: false,
            exec_count: None,
            exec_ms: None,
            collapsed: false,
            output_collapsed: false,
            sql_connection: None,
            sql_into: None,
            cell_view: None,
        });
        notebook.receive(snapshot, window, cx);
        notebook.enter_now("cell", false, false, window, cx);
        notebook
    });
    cx.run_until_parked();

    // Ctrl+D leaves cell into command mode.
    cx.simulate_keystrokes(*window, "ctrl-d");
    window
        .update(cx, |notebook, window, _| {
            assert!(notebook.focus.is_focused(window));
            assert!(!notebook.is_pending_chord(PendingChord::Delete));
        })
        .unwrap();

    // First 'd' arms pending_delete; a different key cancels it.
    cx.simulate_keystrokes(*window, "d");
    window
        .update(cx, |notebook, _, _| {
            assert!(notebook.is_pending_chord(PendingChord::Delete))
        })
        .unwrap();
    cx.simulate_keystrokes(*window, "j");
    window
        .update(cx, |notebook, _, _| {
            assert!(!notebook.is_pending_chord(PendingChord::Delete));
            assert_eq!(notebook.active, "second");
        })
        .unwrap();

    // 'dd' dispatches delete (on unconnected notebook, triggers reconnect error rather than hanging).
    cx.simulate_keystrokes(*window, "d d");
    window
        .update(cx, |notebook, _, _| {
            assert!(!notebook.is_pending_chord(PendingChord::Delete));
            assert!(notebook.message.is_some());
            notebook.message = None;
        })
        .unwrap();

    // 'a' (below), 'b' (above), 'shift-k' (move up), 'alt-down' (move down), 'cmd-shift-d' (dup), 'm' (markdown).
    for keys in ["a", "b", "shift-k", "alt-down", "cmd-shift-d", "m"] {
        window
            .update(cx, |notebook, _, _| notebook.message = None)
            .unwrap();
        cx.simulate_keystrokes(*window, keys);
        window
            .update(cx, |notebook, _, _| {
                assert!(
                    notebook.message.is_some(),
                    "expected shortcut {keys} to dispatch cell operation"
                );
            })
            .unwrap();
    }

    // CellChange::Move reorders cells cleanly while keeping active cell selected.
    window
        .update(cx, |notebook, window, cx| {
            notebook.message = None;
            assert!(notebook.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "test".into(),
                        sequence: 2,
                    },
                    kind: "cell_moved".into(),
                    actor: None,
                    edit: None,
                    state: None,
                    cell: Some(CellChange::Move {
                        id: "second".into(),
                        index: 0,
                    }),
                    run: None,
                },
                window,
                cx,
            ));
            assert_eq!(notebook.rows[0], "second");
            assert_eq!(notebook.rows[1], "cell");
            assert_eq!(notebook.active, "second");
        })
        .unwrap();
}

#[gpui_kit::test]
fn non_focus_stealing_sync_and_inactive_enter_preserve_focus(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(1000.), px(600.)), |window, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        let mut snapshot = state(1, "x = 1");
        snapshot.cells.push(Cell {
            id: "second".into(),
            kind: CellKind::Code,
            source: "y = 2".into(),
            revision: 1,
            outputs: Vec::new(),
            result_revision: None,
            result_actor: None,
            previous_session: false,
            exec_count: None,
            exec_ms: None,
            collapsed: false,
            output_collapsed: false,
            sql_connection: None,
            sql_into: None,
            cell_view: None,
        });
        notebook.receive(snapshot, window, cx);
        notebook.enter_now("cell", true, false, window, cx);
        notebook
    });
    cx.run_until_parked();

    window
        .update(cx, |notebook, window, cx| {
            // Open the right pane (focus moves to pane), then receive a remote update to cell.
            notebook.open_pane(window, cx);
            let pane_focus = notebook.shell.pane_focus.clone().unwrap();
            assert!(pane_focus.contains_focused(window, cx));

            let mut updated = state(2, "x = 99");
            updated.cells.push(Cell {
                id: "second".into(),
                kind: CellKind::Code,
                source: "y = 200".into(),
                revision: 2,
                outputs: Vec::new(),
                result_revision: None,
                result_actor: None,
                previous_session: false,
                exec_count: None,
                exec_ms: None,
                collapsed: false,
                output_collapsed: false,
                sql_connection: None,
                sql_into: None,
                cell_view: None,
            });
            notebook.receive(updated, window, cx);
            assert!(
                pane_focus.contains_focused(window, cx),
                "external sync must not steal focus from the side pane"
            );

            // Switching active cell with focus: false keeps focus in the side pane.
            notebook.enter_with_focus("second", false, false, false, window, cx);
            assert_eq!(notebook.active, "second");
            assert!(pane_focus.contains_focused(window, cx));
        })
        .unwrap();
}

#[gpui_kit::test]
fn vim_and_standard_undo_survive_mode_switch_cell_switch_and_sync(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        cx.set_global(crate::preferences::Preferences {
            editing_mode: EditingMode::Vim,
            ..Default::default()
        });
    });
    let window = cx.open_window(gpui_kit::size(px(800.), px(520.)), |window, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        let mut snapshot = state(1, "alpha beta");
        snapshot.cells.push(Cell {
            id: "second".into(),
            kind: CellKind::Code,
            source: "gamma".into(),
            revision: 1,
            outputs: Vec::new(),
            result_revision: None,
            result_actor: None,
            previous_session: false,
            exec_count: None,
            exec_ms: None,
            collapsed: false,
            output_collapsed: false,
            sql_connection: None,
            sql_into: None,
            cell_view: None,
        });
        notebook.receive(snapshot, window, cx);
        notebook.enter_now("cell", false, false, window, cx);
        notebook
    });
    cx.run_until_parked();

    // Perform a Vim edit ("d w" deletes "alpha "), leaving "beta".
    cx.simulate_keystrokes(*window, "d w");
    window
        .update(cx, |notebook, _, cx| {
            assert_eq!(notebook.fields["cell"].input.read(cx).text(), "beta");
        })
        .unwrap();

    // Toggle Vim -> Standard -> Vim and verify per-cell Vim editor undo ('u') still works!
    cx.update(|cx| {
        cx.set_global(crate::preferences::Preferences {
            editing_mode: EditingMode::Standard,
            ..Default::default()
        });
    });
    window
        .update(cx, |notebook, _, cx| {
            notebook.refresh_editing_mode(cx);
            assert_eq!(notebook.editing_mode, EditingMode::Standard);
        })
        .unwrap();
    cx.update(|cx| {
        cx.set_global(crate::preferences::Preferences {
            editing_mode: EditingMode::Vim,
            ..Default::default()
        });
    });
    window
        .update(cx, |notebook, window, cx| {
            notebook.refresh_editing_mode(cx);
            assert_eq!(notebook.editing_mode, EditingMode::Vim);
            // Switch to second cell and back (unchanged sync): cell's own Editor stays intact.
            notebook.enter_now("second", false, false, window, cx);
            notebook.enter_now("cell", false, false, window, cx);
        })
        .unwrap();
    cx.simulate_keystrokes(*window, "u");
    window
        .update(cx, |notebook, _, cx| {
            assert_eq!(
                notebook.fields["cell"].input.read(cx).text(),
                "alpha beta",
                "Vim undo must survive mode switches and cell switches"
            );
        })
        .unwrap();

    // Verify replace_source preserves GPUI undo stack on remote updates.
    window
        .update(cx, |notebook, window, cx| {
            notebook.enter_now("second", true, false, window, cx);
            let input = notebook.fields["second"].input.clone();
            replace_source(&input, "gamma updated", window, cx);
            assert_eq!(input.read(cx).text(), "gamma updated");
            window.dispatch_action(Box::new(gpui_kit::component::input::Undo), cx);
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |notebook, _, cx| {
            assert_eq!(
                notebook.fields["second"].input.read(cx).text(),
                "gamma",
                "replace_source must preserve GPUI undo history"
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn execution_count_duration_stderr_error_and_kernel_pill_render(cx: &mut TestAppContext) {
    use gpui_kit::{base::Root, test::TestWindowExt as _};
    use turbobook::protocol::Output;

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(1100.), px(640.)), |window, cx| {
        let book = cx.new(|cx| {
            let mut book = Notebook::unconnected(None, cx);
            let mut snapshot = state(1, "1 / 0");
            snapshot.python = "/Users/dev/project/.venv/bin/python".into();
            snapshot.cells[0].exec_count = Some(7);
            snapshot.cells[0].exec_ms = Some(1450);
            snapshot.cells[0].result_revision = Some(1);
            let owner = OutputOwner::Cell {
                id: "cell".into(),
                generation: 1,
            };
            let range = OutputRange {
                owner: owner.clone(),
                count: 2,
            };
            book.receive(snapshot, window, cx);
            book.cell_outputs.insert("cell".into(), range);
            book.outputs.insert(
                owner,
                LoadedOutput {
                    pending: None,
                    values: vec![
                        OutputItem::Result(Arc::new(PresentedOutput::Stream(
                            StreamChannel::Stderr,
                            "\x1b[33mwarn\x1b[0m: slow path".into(),
                        ))),
                        OutputItem::Result(Arc::new(PresentedOutput::prepare(Output {
                            kind: "error".into(),
                            ename: Some("ZeroDivisionError".into()),
                            evalue: Some("division by zero".into()),
                            traceback: vec![
                                "Traceback (most recent call last):\n".into(),
                                "  File \"<cell>\", line 1, in <module>\n".into(),
                                "ZeroDivisionError: division by zero\n".into(),
                            ],
                            ..Output::default()
                        }))),
                    ],
                    has_copyable_result: true,
                    received: 2,
                    requested: 2,
                    error: None,
                    ..Default::default()
                },
            );
            book.enter_now("cell", false, false, window, cx);
            book
        });
        Root::new(book, window, cx)
    });
    cx.update_window(window.into(), |_, window, cx| {
        window.draw(cx).clear(cx);
        let pill = window.find("kernel-pill");
        assert!(pill.label().is_some_and(|l| l.contains("Kernel status")));
        let error = window.find("error-summary");
        assert_eq!(error.label(), Some("ZeroDivisionError: division by zero"));
    })
    .unwrap();
}

#[gpui_kit::test]
fn markdown_focus_and_edit_state_stay_consistent_across_switches_recovery_and_inline(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(900.), px(600.)), |window, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        let mut snapshot = state(1, "x = 1");
        snapshot.cells[0].id = "code".into();
        snapshot.cells.push(Cell {
            id: "md".into(),
            kind: CellKind::Markdown,
            source: "# Title".into(),
            revision: 1,
            outputs: Vec::new(),
            result_revision: None,
            result_actor: None,
            previous_session: false,
            exec_count: None,
            exec_ms: None,
            collapsed: false,
            output_collapsed: false,
            sql_connection: None,
            sql_into: None,
            cell_view: None,
        });
        snapshot.recovered_drafts.push(Draft {
            cell: Some("md".into()),
            base_revision: Some(1),
            base: "# Title".into(),
            source: "# Recovered".into(),
        });
        notebook.receive(snapshot, window, cx);
        notebook.enter_now("code", true, false, window, cx);
        notebook
    });
    cx.run_until_parked();

    // 1. Clicking/editing a Markdown cell while the active Code cell has an unpublishable draft
    //    must NOT leave `editing_markdown` pointing at the inactive Markdown cell.
    window
        .update(cx, |notebook, window, cx| {
            let input = notebook.fields["code"].input.clone();
            input.update(cx, |state, cx| state.replace_all("x = 2", window, cx));
            notebook.note_draft(window, cx);
            notebook.edit_markdown("md", true, window, cx);
            assert_eq!(notebook.active, "code");
            assert!(
                !notebook.is_markdown_editing("md"),
                "edit_markdown must not open before previous cell publishes"
            );
            // Clean up draft so subsequent switches succeed.
            input.update(cx, |state, cx| state.replace_all("x = 1", window, cx));
            notebook.note_draft(window, cx);
        })
        .unwrap();

    // 2. Switching away from an edited Markdown cell clears `editing_markdown` (both focus true/false).
    window
        .update(cx, |notebook, window, cx| {
            notebook.edit_markdown("md", true, window, cx);
            assert_eq!(notebook.active, "md");
            assert!(notebook.is_markdown_editing("md"));

            notebook.enter_with_focus("code", false, false, false, window, cx);
            assert_eq!(notebook.active, "code");
            assert!(
                !notebook.is_markdown_editing("md"),
                "switching away with focus=false must clear editing_markdown"
            );

            notebook.edit_markdown("md", true, window, cx);
            assert!(notebook.is_markdown_editing("md"));
            notebook.enter_now("code", false, false, window, cx);
            assert!(!notebook.is_markdown_editing("md"));
        })
        .unwrap();

    // 3. Entering a previewed Markdown cell via enter_now (e.g. after adjacent delete or inline ask)
    //    focuses `notebook.focus` rather than the unmounted EditorState, keeping keyboard nav alive.
    window
        .update(cx, |notebook, window, cx| {
            notebook.enter_now("md", false, false, window, cx);
            assert_eq!(notebook.active, "md");
            assert!(!notebook.is_markdown_editing("md"));
            assert!(
                notebook.focus.is_focused(window),
                "previewed Markdown cell must focus command-mode root handle"
            );
            assert!(
                !notebook.fields["md"]
                    .input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
            );
        })
        .unwrap();
    cx.simulate_keystrokes(*window, "k");
    window
        .update(cx, |notebook, _, _| {
            assert_eq!(
                notebook.active, "code",
                "keyboard navigation must stay alive after entering a previewed Markdown cell"
            );
        })
        .unwrap();

    // 4. Opening and closing inline ask on a previewed Markdown cell also restores command focus.
    window
        .update(cx, |notebook, window, cx| {
            notebook.open_inline("md", window, cx);
        })
        .unwrap();
    cx.simulate_keystrokes(*window, "escape");
    window
        .update(cx, |notebook, window, _| {
            assert_eq!(notebook.active, "md");
            assert!(!notebook.is_markdown_editing("md"));
            assert!(notebook.focus.is_focused(window));
        })
        .unwrap();

    // 5. Opening a recovered Markdown draft enters Markdown edit mode and focuses its editor.
    window
        .update(cx, |notebook, window, cx| {
            let draft = notebook.state.as_ref().unwrap().recovered_drafts[0].clone();
            notebook.open_recovered_draft(draft, window, cx);
            assert_eq!(notebook.active, "md");
            assert!(notebook.is_markdown_editing("md"));
            assert!(
                notebook.fields["md"]
                    .input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn cell_collapse_yank_paste_split_merge_and_export_ergonomics(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(900.), px(600.)), |window, cx| {
        let mut notebook = Notebook::unconnected(None, cx);
        let mut snapshot = state(1, "x = 1\ny = 2");
        snapshot.cells.push(Cell {
            id: "second".into(),
            kind: CellKind::Markdown,
            source: "# Notes\nDetails".into(),
            revision: 1,
            outputs: Vec::new(),
            result_revision: None,
            result_actor: None,
            previous_session: false,
            exec_count: None,
            exec_ms: None,
            collapsed: false,
            output_collapsed: false,
            sql_connection: None,
            sql_into: None,
            cell_view: None,
        });
        notebook.receive(snapshot, window, cx);
        notebook.enter_now("cell", false, false, window, cx);
        notebook
    });
    cx.run_until_parked();

    // Enter cell command mode with Ctrl+D.
    cx.simulate_keystrokes(*window, "ctrl-d");

    // zc collapses, zo expands, za toggles; output collapse toggles independently.
    cx.simulate_keystrokes(*window, "z c");
    window
        .update(cx, |n, _, _| {
            assert!(n.is_cell_collapsed("cell"));
            assert!(!n.is_pending_chord(PendingChord::Fold));
        })
        .unwrap();
    cx.simulate_keystrokes(*window, "z o");
    window
        .update(cx, |n, _, _| {
            assert!(!n.is_cell_collapsed("cell"));
        })
        .unwrap();
    cx.simulate_keystrokes(*window, "z a");
    window
        .update(cx, |n, _, cx| {
            assert!(n.is_cell_collapsed("cell"));
            n.toggle_output_collapsed("cell", cx);
            assert!(n.is_output_collapsed("cell"));
            n.toggle_output_collapsed("cell", cx);
            assert!(!n.is_output_collapsed("cell"));
            n.set_cell_collapsed("cell", false, cx);
        })
        .unwrap();

    // yy yanks active cell into internal clipboard; p & P dispatch paste below/above.
    cx.simulate_keystrokes(*window, "y");
    window
        .update(cx, |n, _, _| {
            assert!(n.is_pending_chord(PendingChord::Yank))
        })
        .unwrap();
    cx.simulate_keystrokes(*window, "y");
    window
        .update(cx, |n, _, cx| {
            assert!(!n.is_pending_chord(PendingChord::Yank));
            assert_eq!(
                n.yanked_cell(cx),
                Some(YankedCell {
                    kind: CellKind::Code,
                    source: "x = 1\ny = 2".into(),
                })
            );
        })
        .unwrap();
    for keys in ["p", "shift-p", "cmd-shift--", "cmd-shift-m"] {
        window.update(cx, |n, _, _| n.message = None).unwrap();
        cx.simulate_keystrokes(*window, keys);
        window
            .update(cx, |n, _, _| {
                assert!(
                    n.message.is_some(),
                    "expected {keys} to dispatch cell operation"
                );
            })
            .unwrap();
    }

    // Export formatters produce valid .ipynb, .py, .md, and zero-radius .html.
    let cells = vec![
        StoredCell::new_with_kind(CellKind::Markdown, "# Demo\nHello <world>".into()),
        StoredCell::new("x = 42\nprint(x)".into()),
    ];
    let py = export_cells_py(&cells);
    assert!(py.contains("# %% [markdown]\n# # Demo\n"));
    assert!(py.contains("# %%\nx = 42\nprint(x)\n"));

    let md = export_cells_md(&cells);
    assert!(md.contains("# Demo\nHello <world>\n\n```python\nx = 42\nprint(x)\n```"));

    let html = export_cells_html("Demo", &cells);
    assert!(html.contains(
        "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; img-src data:;\">"
    ));
    assert!(html.contains("border-radius:0"));
    assert!(html.contains("&lt;world&gt;"));

    let link_cells = vec![StoredCell::new_with_kind(
        CellKind::Markdown,
        "[safe](https://example.com) [anchor](#sec) [relok](docs/notes.html) [relbs](docs\\notes) [proto](//evil.example/a) [unc](\\\\evil.example\\share) [mix](/\\evil.example/b) [httpsbs](https://example.com/a\\b) [js](javascript:alert(1))".into(),
    )];
    let link_html = export_cells_html("Links", &link_cells);
    assert!(link_html.contains(
        "<a href=\"https://example.com\" target=\"_blank\" rel=\"noopener noreferrer\">safe</a>"
    ));
    assert!(link_html.contains("<a href=\"#sec\" rel=\"noopener noreferrer\">anchor</a>"));
    assert!(
        link_html.contains("<a href=\"docs/notes.html\" rel=\"noopener noreferrer\">relok</a>")
    );
    assert!(!link_html.contains("href=\"docs\\notes\""));
    assert!(!link_html.contains("href=\"https://example.com/a\\b\""));
    assert!(!link_html.contains("href=\"//evil.example"));
    assert!(!link_html.contains("href=\"\\\\evil.example"));
    assert!(!link_html.contains("href=\"/\\evil.example"));
    assert!(!link_html.contains("href=\"javascript:"));

    let ipynb_bytes = turbobook::ipynb::build_ipynb_bytes(&ExportNotebook {
        cells,
        ..Default::default()
    })
    .unwrap();
    let ipynb_val: serde_json::Value = serde_json::from_slice(&ipynb_bytes).unwrap();
    assert_eq!(ipynb_val["nbformat"], 4);
    assert_eq!(ipynb_val["cells"][0]["cell_type"], "markdown");
    assert_eq!(ipynb_val["cells"][1]["cell_type"], "code");
}
#[gpui_kit::test]
fn wheel_over_a_tall_editor_moves_the_notebook_and_fold_preserves_source(cx: &mut TestAppContext) {
    use gpui_kit::{VisualTestContext, point};
    cx.update(gpui_kit::init);
    let source = "loss = 0.34\n".repeat(120);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |win, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(state(1, &source), win, cx);
        book.enter_now("cell", false, false, win, cx);
        book
    });
    cx.run_until_parked();
    let (pos, height) = window
        .update(cx, |book, _, cx| {
            let input = book.fields["cell"].input.read(cx);
            let inside = input.input_bounds().origin + point(px(128.), px(104.));
            let height = book.scroll.bounds_for_item(0).unwrap().size.height;
            assert!(height >= input.line_height().unwrap() * 121.);
            (inside, height)
        })
        .unwrap();
    let mut visual = VisualTestContext::from_window(*window, cx);
    for _ in 0..4 {
        visual.simulate_event(gpui_kit::ScrollEvent {
            position: pos,
            delta: gpui_kit::ScrollDelta::Pixels(point(px(0.), px(-72.))),
            ..Default::default()
        });
        visual.run_until_parked();
    }
    window
        .update(cx, |book, _, cx| {
            assert!(book.scroll.logical_scroll_top().offset_in_item >= px(280.));
            let input = book.fields["cell"].input.read(cx);
            assert_eq!(input.scroll_offset().y, px(0.));
            assert_eq!(book.scroll.bounds_for_item(0).unwrap().size.height, height);
            assert!(input.visible_row_range().unwrap().start > 0);
            let viewport = book.scroll.viewport_bounds();
            let viewport_rows = viewport.size.height / input.line_height().unwrap();
            assert!(input.laid_out_visual_rows().unwrap() <= viewport_rows.ceil() as usize + 10);
            assert_eq!(input.display_map().display_row_count(), 121);
            assert_eq!(input.cursor(), 0);
            let caret = input.prepaint_caret_geometry().unwrap();
            assert!(caret.cursor_bounds().bottom() < viewport.top());
        })
        .unwrap();
    cx.simulate_keystrokes(*window, "ctrl-d z c");
    cx.run_until_parked();
    window
        .update(cx, |book, _, _| {
            assert!(book.scroll.bounds_for_item(0).unwrap().size.height < px(100.));
        })
        .unwrap();
    cx.simulate_keystrokes(*window, "z o");
    cx.run_until_parked();
    window
        .update(cx, |book, _, cx| {
            assert_eq!(book.scroll.bounds_for_item(0).unwrap().size.height, height);
            assert_eq!(book.fields["cell"].input.read(cx).value().as_ref(), source);
        })
        .unwrap();
}

#[gpui_kit::test]
fn scrolling_over_a_table_follows_focus_and_returns_at_both_edges(cx: &mut TestAppContext) {
    use turbobook::protocol::Output;

    let table = serde_json::json!({
        "total_rows": 100, "total_columns": 1, "truncated_values": 0,
        "columns": [{"name": "step", "dtype": "int"}],
        "rows": (0..100).map(|i| [i]).collect::<Vec<_>>()
    });
    let output = PresentedOutput::prepare(Output {
        data: [(
            "application/vnd.turbobook.table+json".into(),
            table.to_string(),
        )]
        .into(),
        ..Output::default()
    });
    check_output_scrolling(output, cx);
}

#[gpui_kit::test]
fn scrolling_over_a_log_follows_focus_and_returns_at_both_edges(cx: &mut TestAppContext) {
    check_output_scrolling(
        PresentedOutput::Stream(StreamChannel::Stdout, "epoch\n".repeat(100).into()),
        cx,
    );
}

fn check_output_scrolling(output: PresentedOutput, cx: &mut TestAppContext) {
    use gpui_kit::{Modifiers, ScrollDelta, ScrollEvent, VisualTestContext, point};

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(900.), px(600.)), |win, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snapshot = many_cells(20);
        let id = snapshot.cells[0].id.clone();
        snapshot.cells[0].result_revision = Some(1);
        book.receive(snapshot, win, cx);
        let owner = OutputOwner::Cell {
            id: id.clone(),
            generation: 1,
        };
        book.outputs
            .entry(owner.clone())
            .or_default()
            .append(vec![output], &owner, cx);
        book.cell_outputs
            .insert(id, OutputRange { owner, count: 1 });
        book
    });
    cx.run_until_parked();
    let scroll = window.update(cx, |book, _, _| book.scroll.clone()).unwrap();
    let bounds = scroll.bounds_for_item(0).unwrap();
    assert!(bounds.size.height > px(300.));
    let position = point(bounds.left() + px(110.), bounds.bottom() - px(150.));
    let mut visual = VisualTestContext::from_window(*window, cx);
    let mut wheel = |y, click| {
        if click {
            visual.simulate_click(position, Modifiers::none());
            visual.run_until_parked();
        }
        visual.simulate_event(ScrollEvent {
            position,
            delta: ScrollDelta::Pixels(point(px(0.), px(y))),
            ..Default::default()
        });
        visual.run_until_parked();
        scroll.logical_scroll_top().offset_in_item
    };
    assert_eq!(wheel(-40., false), px(40.));
    assert_eq!(wheel(-40., true), px(40.));
    // A virtual list measures further rows as they come into view.
    // Keep the pointer inside the output through the first external step.
    for (step, start) in [(-80., 40.), (80., 120.)] {
        let inside = (0..40)
            .take_while(|_| wheel(step, false) == px(start))
            .count();
        assert!((15..40).contains(&inside), "inner scroll steps: {inside}");
        assert_eq!(scroll.logical_scroll_top().offset_in_item, px(start - step));
    }
}

#[gpui_kit::test]
fn large_notebook_bounds_preview_editors_and_preserves_the_active_draft(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(920.), px(640.)), |win, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(many_cells(10_000), win, cx);
        book.enter_now("row-0", true, false, win, cx);
        book
    });
    cx.run_until_parked();
    cx.simulate_keystrokes(*window, "x");
    cx.run_until_parked();
    for row in (0..12).map(|i| 500 * i).chain([9999, 0]) {
        window
            .update(cx, |book, _, cx| {
                book.scroll.scroll_to(ListOffset {
                    item_ix: row,
                    offset_in_item: px(0.),
                });
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |book, win, cx| {
                assert!(book.row_visible(row), "target {row} must be visible");
                assert!(book.scroll.max_offset_for_scrollbar().y > px(1_000_000.));
                assert!(book.fields.len() <= PREVIEW_FIELDS + 2);
                assert!(book.fields.values().filter(|f| f.editor.is_some()).count() <= 2);
                let input = book.fields["row-0"].input.read(cx);
                assert!(input.focus_handle(cx).is_focused(win));
                assert_eq!(input.value().as_ref(), "xepoch = 6");
            })
            .unwrap();
    }
}

#[gpui_kit::test]
fn opening_the_agent_pane_reflows_existing_source(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(1160.), px(760.)), |win, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(state(1, &"validation_loss ".repeat(80)), win, cx);
        book.shell.pane_open = false;
        book
    });
    cx.run_until_parked();
    let mut heights = Vec::new();
    for open in [false, true, false] {
        window
            .update(cx, |book, _, cx| {
                book.shell.pane_open = open;
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |book, _, cx| {
                let field = &book.fields["cell"];
                let input = field.input.read(cx);
                assert_eq!(field.lines, input.display_map().display_row_count());
                let h = book.scroll.bounds_for_item(0).unwrap().size.height;
                assert!(h >= input.line_height().unwrap() * field.lines as f32);
                heights.push(h);
            })
            .unwrap();
    }
    assert!(heights[1] > heights[0]);
    assert_eq!(heights[2], heights[0]);
}

#[gpui_kit::test]
fn vim_motion_follows_the_caret_across_a_tall_cell(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |win, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(state(1, &"loss = 0.34\n".repeat(120)), win, cx);
        book.enter_now("cell", false, false, win, cx);
        book
    });
    cx.run_until_parked();
    for keys in ["shift-g", "g g"] {
        cx.simulate_keystrokes(*window, keys);
        cx.run_until_parked();
        window
            .update(cx, |book, _, cx| {
                let field = book.fields["cell"].input.read(cx);
                let caret = field.prepaint_caret_geometry().unwrap();
                let y = caret.cursor_bounds().top() + caret.scroll_offset().y;
                let viewport = book.scroll.viewport_bounds();
                assert!(
                    y >= viewport.top() && y + caret.line_height() <= viewport.bottom(),
                    "{keys} y={y:?}, view={viewport:?}"
                );
                assert_eq!(field.scroll_offset().y, px(0.));
                assert_eq!(field.cursor() == 0, keys == "g g");
            })
            .unwrap();
    }
}

#[gpui_kit::test]
fn range_run_stops_if_a_selected_editor_has_unsubmitted_edits(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(1000.), px(540.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(many_cells(3), w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book
    });
    cx.run_until_parked();
    cx.simulate_keystrokes(*window, "escape shift-down");
    window
        .update(cx, |book, w, cx| {
            assert_eq!(book.selection(), 0..=1);
            book.fields["row-0"].input.update(cx, |input, cx| {
                input.set_value("print('new')", w, cx);
            });
            book.run_selected(Destination::Next, w, cx);
            assert!(
                book.message
                    .as_deref()
                    .unwrap()
                    .contains("Cell 1 has an unsaved edit")
            );
            assert!(!book.publishing);
            assert_eq!(book.controls.advance, 0);
        })
        .unwrap();
}

#[gpui_kit::test]
fn notebook_modes_ranges_and_inspector_preserve_cursor(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(1000.), px(540.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(many_cells(10000), w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book
    });
    cx.run_until_parked();
    cx.simulate_keystrokes(*window, "i escape escape shift-down shift-down y y");
    window
        .update(cx, |book, w, cx| {
            assert!(book.focus.is_focused(w));
            assert_eq!(book.selection(), 0..=2);
            assert_eq!(cx.global::<SharedCellClipboard>().0.len(), 3);
            assert_eq!(book.active, "row-2");
        })
        .unwrap();
    cx.simulate_keystrokes(*window, "escape space");
    window
        .update(cx, |book, _, _| {
            assert_eq!(book.selection(), 2..=2);
            let inspector = &book.controls.overlay.as_ref().unwrap().content;
            assert!(matches!(inspector, Inspector::Output(id) if id == "row-2"));
        })
        .unwrap();
    cx.simulate_keystrokes(*window, "escape shift-g i");
    window
        .update(cx, |book, w, cx| {
            assert_eq!(book.active, "row-9999");
            assert_eq!(book.active_mode(), Mode::Insert);
            assert!(book.active_cell_focus_handle(cx).is_focused(w));
            book.controls.latest = Some("row-0".into());
        })
        .unwrap();
    cx.simulate_keystrokes(*window, "cmd-alt-enter escape");
    window
        .update(cx, |book, w, cx| {
            assert!(book.controls.overlay.is_none());
            assert_eq!(book.active, "row-9999");
            assert!(book.active_cell_focus_handle(cx).is_focused(w));
        })
        .unwrap();
}

#[gpui_kit::test]
fn resizing_a_visible_preceding_cell_keeps_the_editor_at_the_same_y(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(640.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snapshot = many_cells(100);
        snapshot.cells[6].source = "loss = 0.34\n".repeat(6);
        book.receive(snapshot, w, cx);
        book.enter_now("row-7", false, false, w, cx);
        book
    });
    cx.run_until_parked();
    window
        .update(cx, |book, _, cx| {
            book.scroll.scroll_to(ListOffset {
                item_ix: 5,
                offset_in_item: px(12.),
            });
            cx.notify();
        })
        .unwrap();
    cx.run_until_parked();
    let y = window
        .update(cx, |book, _, _| {
            book.scroll.bounds_for_item(7).unwrap().top()
        })
        .unwrap();
    for _ in 0..2 {
        window
            .update(cx, |book, _, cx| {
                book.toggle_cell_collapsed("row-6", cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |book, w, cx| {
                assert!(book.active_cell_focus_handle(cx).is_focused(w));
                assert_eq!(book.scroll.bounds_for_item(7).unwrap().top(), y);
            })
            .unwrap();
    }
}

#[gpui_kit::test]
fn live_ipynb_preserves_edited_sql_and_connection(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |win, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snapshot = state(1, "select 1");
        let sql = &mut snapshot.cells[0];
        sql.kind = CellKind::Sql;
        sql.sql_connection = Some("warehouse".into());
        sql.sql_into = Some("sales".into());
        book.receive(snapshot, win, cx);
        book.enter_now("cell", false, false, win, cx);
        book
    });
    let spec = window
        .update(cx, |book, win, cx| {
            book.fields["cell"]
                .input
                .update(cx, |input, cx| input.set_value("select 2", win, cx));
            book.collect_export_spec("Demo", cx)
        })
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.ipynb");
    write_export_file(&path, ExportFormat::Ipynb, spec).unwrap();
    let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let cell = &doc["cells"][0];
    assert_eq!(cell["source"][0], "select 2");
    assert_eq!(
        cell["metadata"]["turbobook"],
        serde_json::json!({
            "type": "sql", "connection": "warehouse", "into": "sales"
        })
    );
}

#[gpui_kit::test]
fn multi_cell_replace_all_and_colab_run_auto_queue_serializes_cleanly(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(3);
        snap.cells[0].source = "alpha = 1".into();
        snap.cells[1].source = "alpha = 2".into();
        snap.cells[2].source = "alpha = 3".into();
        book.receive(snap, w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book
    });
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            // Find & Replace All across 3 cells updates every cell locally.
            book.open_find_bar(true, w, cx);
            let (find_input, replace_input) = {
                let bar = book.find_bar.as_ref().unwrap();
                (bar.find_input.clone(), bar.replace_input.clone())
            };
            find_input.update(cx, |input, cx| {
                input.set_value("alpha", w, cx);
                cx.emit(InputEvent::Change);
            });
            replace_input.update(cx, |input, cx| input.set_value("beta", w, cx));
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            assert_eq!(book.find_bar.as_ref().unwrap().matches.len(), 3);
            book.replace_all_matches(w, cx);
            assert_eq!(book.fields["row-0"].input.read(cx).value(), "beta = 1");
            assert_eq!(book.fields["row-1"].input.read(cx).value(), "beta = 2");
            assert_eq!(book.fields["row-2"].input.read(cx).value(), "beta = 3");
            assert!(book.find_bar.as_ref().unwrap().matches.is_empty());

            // Verify pending_replacements preserves distinct cells and coalesces repeated edits + run_auto.
            book.pending_replacements.push_back(PendingCellReplacement {
                id: "row-0".into(),
                base_text: Arc::from("alpha = 1"),
                base_revision: Some(1),
                source: "beta = 10".into(),
                run: false,
            });
            book.pending_replacements.push_back(PendingCellReplacement {
                id: "row-1".into(),
                base_text: Arc::from("alpha = 2"),
                base_revision: Some(1),
                source: "beta = 20".into(),
                run: true,
            });
            if let Some(existing) = book
                .pending_replacements
                .iter_mut()
                .find(|entry| entry.id == "row-0")
            {
                existing.source = "beta = 11".into();
                existing.run |= true;
            }
            assert_eq!(book.pending_replacements.len(), 2);
            assert_eq!(book.pending_replacements[0].source, "beta = 11");
            assert!(book.pending_replacements[0].run);
            assert_eq!(book.pending_replacements[1].id, "row-1");
            assert!(book.pending_replacements[1].run);
        })
        .unwrap();
}

#[gpui_kit::test]
fn inactive_cell_resolve_draft_targets_clicked_cell_and_preserves_active_draft(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(2);
        snap.cells[0].source = "a_base".into();
        snap.cells[0].revision = 1;
        snap.cells[1].source = "b_remote_v2".into();
        snap.cells[1].revision = 2;
        book.receive(snap, w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book
    });
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            // Make row-0 active with a dirty local draft.
            book.fields["row-0"].input.update(cx, |input, cx| {
                input.set_value("a_local_draft", w, cx);
                cx.emit(InputEvent::Change);
            });
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            assert!(book.has_draft());

            // Give inactive cell row-1 a conflict against revision 2.
            book.ensure_field("row-1", w, cx);
            book.fields["row-1"]
                .input
                .update(cx, |input, cx| input.set_value("b_local_edit", w, cx));
            book.show_conflict("row-1", Some("b_remote_v2".into()), Some(2), cx);
            assert!(book.fields["row-1"].conflict.is_some());

            // Disconnected "Keep my edits" on row-1 keeps row-1's conflict AND preserves row-0's draft.
            book.resolve_draft("row-1", true, w, cx);
            assert!(book.fields["row-1"].conflict.is_some());
            assert_eq!(book.fields["row-0"].input.read(cx).value(), "a_local_draft");
            assert!(book.has_draft());

            // "Use latest" on inactive row-1 resolves row-1 to server source without touching active row-0.
            book.resolve_draft("row-1", false, w, cx);
            assert!(book.fields["row-1"].conflict.is_none());
            assert_eq!(book.fields["row-1"].input.read(cx).value(), "b_remote_v2");
            assert_eq!(book.fields["row-0"].input.read(cx).value(), "a_local_draft");
            assert!(book.has_draft());
        })
        .unwrap();
}

#[gpui_kit::test]
fn aborted_close_and_save_errors_clear_pending_close_and_quit(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        cx.set_global(crate::Quitting(false));
    });
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(state(1, "x = 1"), w, cx);
        book.enter_now("cell", false, false, w, cx);
        book
    });
    cx.run_until_parked();
    let attempt_id = window
        .update(cx, |book, w, cx| {
            // 1. ask_close while publishing must cancel Quitting(true).
            cx.global_mut::<crate::Quitting>().0 = true;
            book.publishing = true;
            assert!(!book.ask_close(w, cx));
            assert!(!cx.global::<crate::Quitting>().0);
            book.publishing = false;

            // 2. saved(..., close_attempt: Some(id)) when a new local draft exists must cancel pending close.
            cx.global_mut::<crate::Quitting>().0 = true;
            let attempt_id = book.begin_close_attempt();
            book.fields["cell"].input.update(cx, |input, cx| {
                input.set_value("x = 2", w, cx);
                cx.emit(InputEvent::Change);
            });
            attempt_id
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            assert!(book.has_draft());
            book.saved(
                Ok(Reply::Saved {
                    path: PathBuf::from("/tmp/demo.tb"),
                    revision: 1,
                    drafts: Vec::new(),
                }),
                Some(attempt_id),
                w,
                cx,
            );
            assert!(!book.close.is_awaiting_draft_clear());
            assert!(!book.close.has_pending_close());
            assert!(!cx.global::<crate::Quitting>().0);

            // 3. stream_frame(Err) while close_after_draft/pending_close is armed cancels quit.
            cx.global_mut::<crate::Quitting>().0 = true;
            let _ = book.arm_close_after_draft_for_test();
            book.stream_frame(Err(anyhow::anyhow!("lost connection")), w, cx);
            assert!(!book.close.has_pending_close());
            assert!(!book.close.is_awaiting_draft_clear());
            assert!(!cx.global::<crate::Quitting>().0);
        })
        .unwrap();
}

#[gpui_kit::test]
fn disconnect_resets_loading_flags_and_receive_rejects_stale_snapshot(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(state(5, "latest"), w, cx);
        book
    });
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            book.variables_panel.loading = true;
            book.colab_loading = true;
            book.pending_replacements.push_back(PendingCellReplacement {
                id: "cell".into(),
                base_text: Arc::from("latest"),
                base_revision: Some(5),
                source: "queued".into(),
                run: false,
            });
            book.stream_frame(Err(anyhow::anyhow!("socket dropped")), w, cx);
            assert!(!book.variables_panel.loading);
            assert!(!book.colab_loading);
            assert!(book.pending_replacements.is_empty());

            // Older snapshot event from the same session must be rejected.
            book.receive(state(3, "stale"), w, cx);
            assert_eq!(book.state.as_ref().unwrap().event, 5);
            assert_eq!(book.cell("cell").unwrap().source, "latest");
        })
        .unwrap();
}

#[gpui_kit::test]
fn export_ipynb_and_html_include_outputs_metadata_and_empty_cell_draft(cx: &mut TestAppContext) {
    use turbobook::protocol::Output;

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(2);
        snap.cells[0].kind = CellKind::Markdown;
        snap.cells[0].source =
            "# Report\n\n- **bold** and `code` and [bad](javascript:alert(1)) and [ok](https://example.com)".into();
        snap.cells[1].kind = CellKind::Code;
        snap.cells[1].source = "print('hi')".into();
        snap.cells[1].exec_count = Some(7);
        snap.cells[1].outputs = vec![
            Output {
                kind: "stdout".into(),
                text: Some("\x1b[32mhello\x1b[0m\n".into()),
                ..Output::default()
            },
            Output {
                data: [(
                    "application/vnd.turbobook.table+json".into(),
                    serde_json::json!({
                        "total_rows": 1,
                        "total_columns": 2,
                        "truncated_values": 0,
                        "columns": [{"name": "k", "dtype": "str"}, {"name": "v", "dtype": "int"}],
                        "rows": [["score", 99]]
                    })
                    .to_string(),
                )]
                .into(),
                ..Output::default()
            },
            Output {
                data: [(
                    "image/svg+xml".into(),
                    "<svg width=\"10\" height=\"10\"><script>alert(1)</script></svg>".into(),
                )]
                .into(),
                ..Output::default()
            },
        ];
        book.receive(snap, w, cx);
        book.ensure_field(EMPTY_CELL, w, cx);
        book.fields[EMPTY_CELL]
            .input
            .update(cx, |input, cx| input.set_value("unsaved = 42", w, cx));
        book
    });
    cx.run_until_parked();
    let dir = tempfile::tempdir().unwrap();
    let ipynb_path = dir.path().join("report.ipynb");
    let html_path = dir.path().join("report.html");
    window
        .update(cx, |book, _, cx| {
            let ipynb_spec = book.collect_export_spec("Report", cx);
            assert_eq!(ipynb_spec.cells.len(), 3);
            assert_eq!(ipynb_spec.cells[2].stored.source, "unsaved = 42");
            write_export_file(&ipynb_path, ExportFormat::Ipynb, ipynb_spec).unwrap();

            let html_spec = book.collect_export_spec("Report", cx);
            write_export_file(&html_path, ExportFormat::Html, html_spec).unwrap();
        })
        .unwrap();

    let ipynb: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&ipynb_path).unwrap()).unwrap();
    assert_eq!(ipynb["cells"].as_array().unwrap().len(), 3);
    assert_eq!(ipynb["cells"][1]["execution_count"], 7);
    assert!(!ipynb["cells"][1]["outputs"].as_array().unwrap().is_empty());
    assert_eq!(ipynb["cells"][2]["source"][0], "unsaved = 42");

    let html = std::fs::read_to_string(&html_path).unwrap();
    assert!(html.contains(
        "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; img-src data:;\">"
    ));
    assert!(html.contains("<h1>Report</h1>"));
    assert!(html.contains("<strong>bold</strong>"));
    assert!(html.contains("<code>code</code>"));
    assert!(html.contains(
        "<a href=\"https://example.com\" target=\"_blank\" rel=\"noopener noreferrer\">ok</a>"
    ));
    assert!(!html.contains("href=\"javascript:"));
    assert!(html.contains("[7]"));
    assert!(html.contains("hello"));
    assert!(!html.contains("\x1b[32m"));
    assert!(html.contains("<table>"));
    assert!(html.contains("score"));
    assert!(html.contains("data:image/svg+xml;base64,"));
    assert!(!html.contains("<script>alert(1)</script>"));
    assert!(html.contains("unsaved = 42"));
}

#[gpui_kit::test]
fn output_cache_prunes_orphaned_widgets_and_tracks_bytes(cx: &mut TestAppContext) {
    use turbobook::protocol::Output;

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(many_cells(3), w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book
    });
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            let owner = OutputOwner::Cell {
                id: "row-1".into(),
                generation: 1,
            };
            prove_cell_run_in_current_kernel(book, "row-1", "run-slider");
            let token = Arc::new(());
            book.outputs.insert(
                owner.clone(),
                LoadedOutput {
                    pending: Some(token.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.widgets
                .set_value("w_slider", serde_json::json!(10));
            let widget = PresentedOutput::prepare(Output {
                data: [(
                    "application/vnd.turbobook.widget+json".into(),
                    r#"{"widget_id":"w_slider","kind":"slider","label":"Step","value":10,"min":0,"max":20,"step":1}"#
                        .into(),
                )]
                .into(),
                ..Output::default()
            });
            book.complete_output(&owner, &token, Ok(vec![widget]), w, cx);
            assert!(book.cached_output_bytes > 0);
            assert_eq!(book.widgets.tracked_widget_count(), 1);

            // Removing the cached output prunes the orphaned widget and reclaims tracked bytes.
            book.remove_cached_output(&owner);
            assert_eq!(book.cached_output_bytes, 0);
            assert_eq!(book.widgets.tracked_widget_count(), 0);
        })
        .unwrap();
}

#[gpui_kit::test]
fn plot_lightbox_traps_keys_and_restores_focus_on_escape(cx: &mut TestAppContext) {
    use gpui_kit::RenderImage;
    use image::Frame;

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(many_cells(3), w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book
    });
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            book.focus.focus(w, cx);
            assert!(book.focus.is_focused(w));
            let plot = crate::output::Plot {
                image: Arc::new(RenderImage::new([Frame::new(image::RgbaImage::new(2, 2))])),
                png_bytes: Arc::new(vec![1, 2, 3]),
                width: 2,
                height: 2,
            };
            book.open_plot_lightbox(plot, w, cx);
            assert!(book.plot_lightbox.is_some());
            assert!(book.plot_lightbox_focus.is_focused(w));
        })
        .unwrap();
    cx.run_until_parked();

    // Notebook navigation/editing keys must be trapped while the lightbox is open.
    cx.simulate_keystrokes(*window, "j j d d");
    window
        .update(cx, |book, _, _| {
            assert!(book.plot_lightbox.is_some());
            assert_eq!(book.active, "row-0");
            assert!(!book.is_pending_chord(PendingChord::Delete));
        })
        .unwrap();

    // Escape closes the lightbox and restores previous focus.
    cx.simulate_keystrokes(*window, "escape");
    window
        .update(cx, |book, w, _| {
            assert!(book.plot_lightbox.is_none());
            assert!(book.focus.is_focused(w));
        })
        .unwrap();
}

#[gpui_kit::test]
fn variables_panel_delete_guard_matches_inherited_boundary(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(many_cells(3), w, cx);
        book.branches.attached = Some(turbobook::branches::BranchInfo {
            id: "b1".into(),
            name: "exp".into(),
            parent: Some("root".into()),
            checkpoint: None,
            inherited: 2,
            path: None,
            session: None,
            available: true,
            last_run: None,
            compute: "local".into(),
        });
        book
    });
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            // Row 0 -> insert after active is index 1 (< inherited 2): blocked!
            book.active = "row-0".into();
            assert_eq!(book.positions_index_after_active(), Some(1));
            assert!(book.positions_index_after_active().unwrap() < book.inherited_count());
            assert!(!book.can_delete_variable());

            // Row 1 (last inherited cell) -> insert after active is index 2 (>= inherited 2): allowed when connected!
            book.active = "row-1".into();
            assert_eq!(book.positions_index_after_active(), Some(2));
            assert!(book.positions_index_after_active().unwrap() >= book.inherited_count());

            // Disconnected call sets an explanatory message instead of silently doing nothing.
            book.delete_variable("x", w, cx);
            assert!(
                book.message
                    .as_deref()
                    .is_some_and(|m| m.contains("Reconnect"))
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn replace_all_concurrent_external_edit_merges_or_conflicts_without_overwriting(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(2);
        snap.cells[0].source = "alpha = 1\nkeep = 1".into();
        snap.cells[0].revision = 1;
        snap.cells[1].source = "alpha = 2".into();
        snap.cells[1].revision = 1;
        book.receive(snap, w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book
    });
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            // Queue replacements computed against revision 1.
            let non_overlapping = PendingCellReplacement {
                id: "row-0".into(),
                base_text: Arc::from("alpha = 1\nkeep = 1"),
                base_revision: Some(1),
                source: "beta = 1\nkeep = 1".into(),
                run: false,
            };
            let overlapping = PendingCellReplacement {
                id: "row-1".into(),
                base_text: Arc::from("alpha = 2"),
                base_revision: Some(1),
                source: "beta = 2".into(),
                run: false,
            };

            // Simulate concurrent external edits arriving before the queued edits drain.
            book.ensure_field("row-0", w, cx);
            book.ensure_field("row-1", w, cx);
            book.fields["row-0"]
                .input
                .update(cx, |i, cx| i.set_value("beta = 1\nkeep = 1", w, cx));
            book.fields["row-1"]
                .input
                .update(cx, |i, cx| i.set_value("beta = 2", w, cx));
            let mut remote = book.state.clone().unwrap();
            remote.event = 2;
            remote.revision = 2;
            remote.cells[0].revision = 2;
            remote.cells[0].source = "alpha = 1\nkeep = 999".into();
            remote.cells[1].revision = 2;
            remote.cells[1].source = "gamma = 2".into();
            book.receive(remote, w, cx);

            // Non-overlapping concurrent edit on row-0 performs 3-way merge instead of overwriting.
            let (submission, edit_id, local_submitted, _) = book
                .prepare_replacement_submission(non_overlapping, w, cx)
                .expect("non-overlapping concurrent edit should 3-way merge");
            assert_eq!(edit_id, "row-0");
            assert_eq!(local_submitted, "beta = 1\nkeep = 1");
            match submission {
                CellSubmission::Edit {
                    cell,
                    revision,
                    source,
                    ..
                } => {
                    assert_eq!(cell, "row-0");
                    assert_eq!(revision, 2);
                    assert_eq!(source, "beta = 1\nkeep = 999");
                }
                other => panic!("expected Edit submission, got {other:?}"),
            }

            // Overlapping concurrent edit on row-1 opens conflict UI instead of overwriting.
            assert!(
                book.prepare_replacement_submission(overlapping, w, cx)
                    .is_none()
            );
            let conflict = book.fields["row-1"].conflict.as_ref().unwrap();
            assert_eq!(conflict.published.as_deref(), Some("gamma = 2"));
            assert_eq!(conflict.revision, Some(2));

            // Advancing base_revision updates ONLY a queued replacement for the SAME cell
            // (and never advances another cell's base_revision or an externally merged revision).
            book.pending_replacements.push_back(PendingCellReplacement {
                id: "row-0".into(),
                base_text: Arc::from("alpha = 1"),
                base_revision: Some(1),
                source: "delta = 1".into(),
                run: false,
            });
            book.pending_replacements.push_back(PendingCellReplacement {
                id: "row-1".into(),
                base_text: Arc::from("alpha = 2"),
                base_revision: Some(1),
                source: "delta = 2".into(),
                run: false,
            });
            book.advance_same_cell_replacement_base(
                "row-0",
                "beta = 1",
                &AcceptedCell {
                    cursor: Cursor {
                        session: "test".into(),
                        sequence: 3,
                    },
                    id: "row-0".into(),
                    revision: 3,
                    source: "beta = 1".into(),
                },
            );
            assert_eq!(book.pending_replacements[0].base_revision, Some(3));
            assert_eq!(book.pending_replacements[0].base_text.as_ref(), "beta = 1");
            assert_eq!(book.pending_replacements[1].base_revision, Some(1));
            assert_eq!(book.pending_replacements[1].base_text.as_ref(), "alpha = 2");

            // If accepted.source differed from submitted (externally merged), base_revision clears
            // to None so the next queued edit merges against the submitted pre-merge text.
            book.advance_same_cell_replacement_base(
                "row-0",
                "beta = 1",
                &AcceptedCell {
                    cursor: Cursor {
                        session: "test".into(),
                        sequence: 4,
                    },
                    id: "row-0".into(),
                    revision: 4,
                    source: "beta = 1\nexternal = 9".into(),
                },
            );
            assert_eq!(book.pending_replacements[0].base_revision, None);
            assert_eq!(book.pending_replacements[0].base_text.as_ref(), "beta = 1");
        })
        .unwrap();
}

#[gpui_kit::test]
fn rejected_replacement_and_disconnect_retain_unpublished_fields_for_dirty_save_and_close(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(3);
        snap.saved_revision = snap.revision;
        snap.cells[0].source = "alpha = 1".into();
        snap.cells[1].source = "alpha = 2".into();
        snap.cells[2].source = "alpha = 3".into();
        book.receive(snap, w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book
    });
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            // Apply multi-cell replacements across row-0, row-1, row-2 while row-0 is active.
            book.apply_cell_text_replacement("row-0", "beta = 1".into(), w, cx);
            book.apply_cell_text_replacement("row-1", "beta = 2".into(), w, cx);
            book.apply_cell_text_replacement("row-2", "beta = 3".into(), w, cx);
            // Queue row-1 and row-2 as if row-0 were in flight, then reject row-0.
            book.pending_replacements.push_back(PendingCellReplacement {
                id: "row-1".into(),
                base_text: Arc::from("alpha = 2"),
                base_revision: Some(1),
                source: "beta = 2".into(),
                run: false,
            });
            book.pending_replacements.push_back(PendingCellReplacement {
                id: "row-2".into(),
                base_text: Arc::from("alpha = 3"),
                base_revision: Some(1),
                source: "beta = 3".into(),
                run: false,
            });
            book.publishing = true;
            book.published(
                Err(anyhow::anyhow!("revision conflict on row-0")),
                Box::new(|_, _, _, _| {}),
                w,
                cx,
            );
            assert!(!book.publishing);
            assert!(book.pending_replacements.is_empty());

            // Revert active row-0 back to clean: row-1 and row-2 MUST still mark the notebook dirty!
            book.fields["row-0"].input.update(cx, |i, cx| {
                i.set_value("alpha = 1", w, cx);
                cx.emit(InputEvent::Change);
            });
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            assert!(!book.has_active_draft());
            assert!(book.has_draft());
            assert!(book.is_dirty());
            assert!(book.needs_close_confirmation(cx));
            let facts = CloseFacts::new(book.state.as_ref().unwrap(), book.has_draft(), true);
            assert!(facts.unsaved);
            assert!(facts.needs_prompt());
            // Save's publish_all_unpublished discovers row-1 first, then row-2.
            assert_eq!(book.next_unpublished_cell(w, cx).as_deref(), Some("row-1"));

            // Disconnect also retains unpublished fields until explicitly accepted or discarded.
            book.stream_frame(Err(anyhow::anyhow!("connection dropped")), w, cx);
            assert!(book.has_draft());
            assert!(book.is_dirty());
            assert!(book.unpublished_fields.contains("row-1"));
            assert!(book.unpublished_fields.contains("row-2"));

            // Explicitly accepting row-1 and row-2 clears dirty state.
            book.reconcile_publish_reply(
                "row-1",
                "beta = 2".into(),
                AcceptedCell {
                    cursor: Cursor {
                        session: "test".into(),
                        sequence: 2,
                    },
                    id: "row-1".into(),
                    revision: 2,
                    source: "beta = 2".into(),
                },
                w,
                cx,
            );
            assert!(book.has_draft());
            assert_eq!(book.next_unpublished_cell(w, cx).as_deref(), Some("row-2"));
            book.reconcile_publish_reply(
                "row-2",
                "beta = 3".into(),
                AcceptedCell {
                    cursor: Cursor {
                        session: "test".into(),
                        sequence: 3,
                    },
                    id: "row-2".into(),
                    revision: 2,
                    source: "beta = 3".into(),
                },
                w,
                cx,
            );
            assert!(!book.has_draft());
            assert!(!book.is_dirty());
        })
        .unwrap();
}

#[gpui_kit::test]
fn selection_run_and_structural_edit_completion_drain_pending_replacements(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(2);
        snap.cells[0].source = "a = 1".into();
        snap.cells[1].source = "b = 2".into();
        book.receive(snap, w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book
    });
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            book.drain_calls = 0;

            // 1. Multi-cell selection run completion invokes unified finish_publish_step -> drains queue.
            book.publishing = true;
            book.finish_selection_run_reply(
                Ok(Reply::Runs(Vec::new())),
                Destination::Stay,
                "row-0",
                "row-1",
                None,
                w,
                cx,
            );
            assert!(!book.publishing);
            assert_eq!(book.drain_calls, 1);

            // 2. Selection run error also clears publishing and drains queue.
            book.publishing = true;
            book.controls.advance = 2;
            book.finish_selection_run_reply(
                Err(anyhow::anyhow!("run failed")),
                Destination::Next,
                "row-0",
                "row-1",
                None,
                w,
                cx,
            );
            assert!(!book.publishing);
            assert_eq!(book.controls.advance, 0);
            assert_eq!(book.drain_calls, 2);

            // 3. Structural edit (finish_block) STILL drains pending_replacements even when focus changed!
            let other_focus = cx.focus_handle();
            book.focus.focus(w, cx);
            book.arm_pending_block_for_test(
                Cursor {
                    session: "test".into(),
                    sequence: 1,
                },
                "row-0".into(),
                Some(other_focus),
            );
            book.finish_block(w, cx);
            assert!(!book.publishing);
            assert_eq!(
                book.drain_calls, 3,
                "finish_block must drain pending_replacements even when focus moved away"
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn export_respects_cleared_outputs_skips_managed_disk_meta_and_checks_disconnect(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::{Actor, Output};

    cx.update(gpui_kit::init);
    let dir = tempfile::tempdir().unwrap();
    let disk_path = dir.path().join("cleared.tb");
    let mut disk_cell = StoredCell::new_with_kind(CellKind::Code, "x = 1".into());
    disk_cell.id = "cell".into();
    disk_cell
        .meta
        .insert("exec_count".into(), serde_json::json!(9));
    disk_cell
        .meta
        .insert("exec_ms".into(), serde_json::json!(500));
    disk_cell.record_result(
        1,
        &Actor {
            id: "u1".into(),
            kind: ActorKind::Mac,
        },
    );
    disk_cell
        .meta
        .insert("custom_unmanaged".into(), serde_json::json!("preserve-me"));
    disk_cell.meta.insert(
        "ipynb".into(),
        serde_json::json!({
            "cellView": "form",
            "tags": ["report"]
        }),
    );
    disk_cell.outputs.push(Output {
        kind: "stdout".into(),
        text: Some("stale disk output\n".into()),
        ..Output::default()
    });
    let mut disk_nb = ExportNotebook {
        cells: vec![disk_cell],
        ..ExportNotebook::default()
    };
    turbobook::storage::write_notebook(&disk_path, &mut disk_nb).unwrap();

    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(Some(disk_path.clone()), cx);
        let mut snap = state(2, "x = 1");
        snap.path = Some(disk_path.clone());
        // Live session cleared outputs: count == 0 and no exec metadata.
        book.receive(snap, w, cx);
        book.cell_outputs.insert(
            "cell".into(),
            OutputRange {
                owner: OutputOwner::Cell {
                    id: "cell".into(),
                    generation: 2,
                },
                count: 0,
            },
        );
        book
    });
    cx.run_until_parked();

    let cleared_ipynb = dir.path().join("out_cleared.ipynb");
    let cleared_html = dir.path().join("out_cleared.html");
    window
        .update(cx, |book, _, cx| {
            let spec = book.collect_export_spec("Cleared", cx);
            write_export_file(&cleared_ipynb, ExportFormat::Ipynb, spec).unwrap();
            let spec = book.collect_export_spec("Cleared", cx);
            write_export_file(&cleared_html, ExportFormat::Html, spec).unwrap();
        })
        .unwrap();

    let ipynb: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&cleared_ipynb).unwrap()).unwrap();
    let exported_cell = &ipynb["cells"][0];
    assert!(
        exported_cell["outputs"].as_array().unwrap().is_empty(),
        "cleared outputs must NOT be restored from disk"
    );
    assert!(exported_cell["execution_count"].is_null());
    assert!(exported_cell["metadata"].get("cellView").is_none());
    assert_eq!(
        exported_cell["metadata"]["tags"],
        serde_json::json!(["report"])
    );
    let html = std::fs::read_to_string(&cleared_html).unwrap();
    assert!(!html.contains("stale disk output"));

    // Now simulate unhydrated session outputs (count > 0) while disconnected.
    let unhydrated_py = dir.path().join("out.py");
    let unhydrated_md = dir.path().join("out.md");
    let unhydrated_ipynb = dir.path().join("unhydrated.ipynb");
    let unhydrated_html = dir.path().join("unhydrated.html");
    window
        .update(cx, |book, w, cx| {
            book.cell_outputs.insert(
                "cell".into(),
                OutputRange {
                    owner: OutputOwner::Cell {
                        id: "cell".into(),
                        generation: 3,
                    },
                    count: 2,
                },
            );
            // Python and Markdown exports skip output fetching and succeed while disconnected.
            let py_spec = book.collect_export_spec("Demo", cx);
            write_export_file(&unhydrated_py, ExportFormat::Py, py_spec).unwrap();
            let md_spec = book.collect_export_spec("Demo", cx);
            write_export_file(&unhydrated_md, ExportFormat::Md, md_spec).unwrap();

            // .ipynb and .html exports fail clearly instead of silently omitting outputs.
            let ipynb_spec = book.collect_export_spec("Demo", cx);
            let err =
                write_export_file(&unhydrated_ipynb, ExportFormat::Ipynb, ipynb_spec).unwrap_err();
            assert!(err.to_string().contains("Reconnect"));
            let html_spec = book.collect_export_spec("Demo", cx);
            let err =
                write_export_file(&unhydrated_html, ExportFormat::Html, html_spec).unwrap_err();
            assert!(err.to_string().contains("Reconnect"));

            // export_as also surfaces the reconnect error immediately.
            book.export_as(ExportFormat::Ipynb, w, cx);
            assert!(
                book.message
                    .as_deref()
                    .is_some_and(|m| m.contains("Reconnect"))
            );
        })
        .unwrap();
    assert!(
        std::fs::read_to_string(&unhydrated_py)
            .unwrap()
            .contains("x = 1")
    );
    assert!(
        std::fs::read_to_string(&unhydrated_md)
            .unwrap()
            .contains("x = 1")
    );
}

#[gpui_kit::test]
fn equal_revision_projection_refreshes_clean_editor_for_drive_pull(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(2);
        snap.cells[0].revision = 1;
        snap.cells[0].source = "old_clean = 1".into();
        snap.cells[1].revision = 1;
        snap.cells[1].source = "old_dirty = 1".into();
        book.receive(snap, w, cx);
        book.ensure_field("row-0", w, cx);
        book.ensure_field("row-1", w, cx);
        book.fields["row-1"]
            .input
            .update(cx, |i, cx| i.set_value("user_typing = 99", w, cx));
        book
    });
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            // Simulate Drive Pull projection where both cells still have revision == 1,
            // but new remote source arrived.
            let mut pulled = book.state.clone().unwrap();
            pulled.event = 2;
            pulled.cells[0].revision = 1;
            pulled.cells[0].source = "pulled_from_drive = 2".into();
            pulled.cells[1].revision = 1;
            pulled.cells[1].source = "pulled_other = 2".into();
            book.receive(pulled, w, cx);

            // Clean editor must refresh even though cell.revision matched!
            assert_eq!(
                book.fields["row-0"].input.read(cx).value(),
                "pulled_from_drive = 2"
            );
            assert_eq!(book.fields["row-0"].base.as_ref(), "pulled_from_drive = 2");

            // Dirty editor preserves the user's in-progress local draft.
            assert_eq!(
                book.fields["row-1"].input.read(cx).value(),
                "user_typing = 99"
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn drive_pull_failure_keeps_drafts_and_success_preserves_typing_during_download(
    cx: &mut TestAppContext,
) {
    use turbobook::drive::{DriveSyncMeta, DriveSyncOutcome, DriveSyncState};

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(Some(PathBuf::from("/tmp/demo.tb")), cx);
        let mut snap = many_cells(3);
        snap.path = Some(PathBuf::from("/tmp/demo.tb"));
        snap.cells[0].source = "orig_0".into();
        snap.cells[1].source = "orig_1".into();
        snap.cells[2].source = "orig_2".into();
        book.receive(snap, w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book.ensure_field("row-1", w, cx);
        book.ensure_field("row-2", w, cx);
        book.fields["row-0"]
            .input
            .update(cx, |i, cx| i.set_value("pre_pull_draft_0", w, cx));
        book.fields["row-1"]
            .input
            .update(cx, |i, cx| i.set_value("pre_pull_draft_1", w, cx));
        book
    });
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            let pre_pull = book.snapshot_local_drafts_for_pull(cx);
            assert_eq!(pre_pull.len(), 2);

            // 1. Failed pull must NOT discard any local draft.
            book.finish_drive_sync_reply(
                crate::drive_ui::DriveSyncReplyContext {
                    pull: true,
                    discard_local: true,
                    expected_session_id: None,
                    sync_id: None,
                    operation_id: None,
                    pre_pull_drafts: &pre_pull,
                },
                Err(anyhow::anyhow!("network timeout")),
                w,
                cx,
            );
            assert_eq!(
                book.fields["row-0"].input.read(cx).value(),
                "pre_pull_draft_0"
            );
            assert_eq!(
                book.fields["row-1"].input.read(cx).value(),
                "pre_pull_draft_1"
            );

            // 2. While a second pull is downloading, user types new edits into row-1 and row-2.
            let (pull_id_2, pre_pull_2) = book
                .begin_pending_destructive_drive_pull_with_operation_id("op-pull-2".into(), cx)
                .expect("start second pull");
            book.fields["row-1"]
                .input
                .update(cx, |i, cx| i.set_value("typed_during_download_1", w, cx));
            book.fields["row-2"]
                .input
                .update(cx, |i, cx| i.set_value("typed_during_download_2", w, cx));

            // Server sends pulled projection + completion confirmation, then DriveSynced(pulled) reply confirms success.
            let mut pulled = book.state.clone().unwrap();
            pulled.event = 2;
            pulled.cells[0].source = "remote_0".into();
            pulled.cells[1].source = "remote_1".into();
            pulled.cells[2].source = "remote_2".into();
            book.receive(pulled, w, cx);
            book.drive_sync
                .set_last_observed_pull_outcome(Some(("op-pull-2".into(), true, true)));

            let outcome = DriveSyncOutcome {
                action: "pulled".into(),
                conflict: false,
                local_path: PathBuf::from("/tmp/demo.tb"),
                drive: DriveSyncMeta {
                    file_id: "f1".into(),
                    name: "demo.ipynb".into(),
                    web_view_link: None,
                    last_synced_at: None,
                    remote_modified_time: None,
                    head_revision_id: None,
                    state: DriveSyncState::Synced,
                    message: None,
                },
                remote: None,
            };
            book.finish_drive_sync_reply(
                crate::drive_ui::DriveSyncReplyContext {
                    pull: true,
                    discard_local: true,
                    expected_session_id: None,
                    sync_id: Some(pull_id_2),
                    operation_id: None,
                    pre_pull_drafts: &pre_pull_2,
                },
                Ok(Reply::DriveSynced(outcome)),
                w,
                cx,
            );

            // row-0 (untouched during download) was discarded and updated to remote_0.
            assert_eq!(book.fields["row-0"].input.read(cx).value(), "remote_0");
            // row-1 and row-2 (edited while downloading) MUST be preserved!
            assert_eq!(
                book.fields["row-1"].input.read(cx).value(),
                "typed_during_download_1"
            );
            assert_eq!(
                book.fields["row-2"].input.read(cx).value(),
                "typed_during_download_2"
            );
            assert!(book.has_draft());
        })
        .unwrap();
}

#[gpui_kit::test]
fn consecutive_stream_chunks_sum_all_estimated_bytes(cx: &mut TestAppContext) {
    let owner = OutputOwner::Run { id: "run-1".into() };
    cx.update(|cx| {
        let mut loaded = LoadedOutput::default();
        loaded.append(
            vec![
                PresentedOutput::Stream(StreamChannel::Stdout, "a".repeat(100).into()),
                PresentedOutput::Stream(StreamChannel::Stdout, "b".repeat(250).into()),
                PresentedOutput::Stream(StreamChannel::Stdout, "c".repeat(400).into()),
            ],
            &owner,
            cx,
        );
        assert_eq!(loaded.estimated_bytes, 750);
    });
}

#[gpui_kit::test]
fn repeated_runs_on_visible_cell_release_superseded_outputs_and_allow_eviction(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::{Actor, Outcome};

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(2);
        snap.cells[0].result_revision = Some(1);
        snap.cells[0].result_actor = Some(Actor {
            id: "u1".into(),
            kind: ActorKind::Mac,
        });
        book.receive(snap, w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book
    });
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            let make_run = |id: &str, rev: u64| RunState {
                id: id.into(),
                cell: Some("row-0".into()),
                revision: Some(rev),
                source: "x = 1".into(),
                actor: Actor {
                    id: "u1".into(),
                    kind: ActorKind::Mac,
                },
                started: true,
                outcome: Some(Outcome::Succeeded),
                duration_ms: Some(10),
                outputs: OutputRange {
                    owner: OutputOwner::Run { id: id.into() },
                    count: 1,
                },
                kernel_generation: None,
            };
            book.upsert_run(make_run("run-1", 1), false);
            let owner_1 = OutputOwner::Run { id: "run-1".into() };
            let token_1 = Arc::new(());
            book.outputs.insert(
                owner_1.clone(),
                LoadedOutput {
                    pending: Some(token_1.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &owner_1,
                &token_1,
                Ok(vec![PresentedOutput::Text("first".repeat(100).into())]),
                w,
                cx,
            );
            assert!(book.output_owner_pinned(&owner_1, w));

            // Execute the same visible cell again -> run-2 supersedes run-1!
            let change = SessionChange {
                cursor: Cursor {
                    session: "test".into(),
                    sequence: 2,
                },
                kind: "run_completed".into(),
                actor: None,
                state: None,
                cell: None,
                run: Some(RunChange::Upsert {
                    run: make_run("run-2", 1),
                }),
                edit: None,
            };
            book.apply(change, w, cx);

            // Superseded run-1 was released immediately and is no longer pinned.
            assert!(!book.outputs.contains_key(&owner_1));
            assert!(!book.output_owner_pinned(&owner_1, w));
            assert_eq!(book.cached_output_bytes, 0);

            // Populate run-2: current displayed run IS pinned.
            let owner_2 = OutputOwner::Run { id: "run-2".into() };
            let token_2 = Arc::new(());
            book.outputs.insert(
                owner_2.clone(),
                LoadedOutput {
                    pending: Some(token_2.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &owner_2,
                &token_2,
                Ok(vec![PresentedOutput::Text("second".into())]),
                w,
                cx,
            );
            assert!(book.output_owner_pinned(&owner_2, w));
        })
        .unwrap();
}

#[gpui_kit::test]
fn expired_run_output_falls_back_to_retained_cell_output_when_revision_matches(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::{Actor, Outcome};

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = state(1, "x = 1");
        snap.cells[0].result_revision = Some(1);
        snap.cells[0].result_actor = Some(Actor {
            id: "u1".into(),
            kind: ActorKind::Mac,
        });
        book.receive(snap, w, cx);
        book
    });
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            let cell_range = OutputRange {
                owner: OutputOwner::Cell {
                    id: "cell".into(),
                    generation: 1,
                },
                count: 1,
            };
            book.cell_outputs.insert("cell".into(), cell_range.clone());
            book.upsert_run(
                RunState {
                    id: "pruned-run".into(),
                    cell: Some("cell".into()),
                    revision: Some(1),
                    source: "x = 1".into(),
                    actor: Actor {
                        id: "u1".into(),
                        kind: ActorKind::Mac,
                    },
                    started: true,
                    outcome: Some(Outcome::Succeeded),
                    duration_ms: Some(5),
                    outputs: OutputRange {
                        owner: OutputOwner::Run {
                            id: "pruned-run".into(),
                        },
                        count: 1,
                    },
                    kernel_generation: None,
                },
                false,
            );

            // Simulate server returning "output reference is no longer available" after 512-run pruning.
            let run_owner = OutputOwner::Run {
                id: "pruned-run".into(),
            };
            let token = Arc::new(());
            book.outputs.insert(
                run_owner.clone(),
                LoadedOutput {
                    pending: Some(token.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &run_owner,
                &token,
                Err(anyhow::anyhow!("output reference is no longer available")),
                w,
                cx,
            );

            assert!(book.is_run_output_expired("pruned-run"));
            assert!(!book.outputs.contains_key(&run_owner));
            assert_eq!(book.result_range("cell"), Some(cell_range.clone()));
            assert_eq!(
                book.cell_fallback_range_for_run("cell", "pruned-run"),
                Some(cell_range)
            );

            // If result_revision changes to a newer revision, old run must NOT fall back.
            book.state.as_mut().unwrap().cells[0].result_revision = Some(2);
            assert!(
                book.cell_fallback_range_for_run("cell", "pruned-run")
                    .is_none()
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn output_lru_eviction_preserves_live_widget_value_and_pending_ipc(cx: &mut TestAppContext) {
    use turbobook::protocol::Output;

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(many_cells(3), w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book
    });
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            let owner = OutputOwner::Cell {
                id: "row-2".into(),
                generation: 1,
            };
            prove_cell_run_in_current_kernel(book, "row-2", "run-live");
            let token = Arc::new(());
            book.outputs.insert(
                owner.clone(),
                LoadedOutput {
                    pending: Some(token.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            let spec_json = r#"{"widget_id":"w_live","kind":"slider","label":"LR","value":1,"min":0,"max":10,"step":1}"#;
            let spec = crate::widgets::WidgetSpec::parse(spec_json).unwrap();
            let widget = PresentedOutput::prepare(Output {
                data: [("application/vnd.turbobook.widget+json".into(), spec_json.into())].into(),
                ..Output::default()
            });
            book.complete_output(&owner, &token, Ok(vec![widget]), w, cx);
            // Render the slider so its GPUI render cache is populated, then update its live value + pending IPC.
            let _ = book.render_widget_output(&spec, crate::appearance::Colors::from(cx), w, cx);
            assert_eq!(book.widgets.render_cache_count(), 1);
            book.widgets.set_value("w_live", serde_json::json!(8));
            book.widgets
                .pending_updates_for_test_insert("w_live".into(), serde_json::json!(8), cx);

            // LRU eviction frees the cached output + widget render cache,
            // while preserving the live widget value and pending 80ms IPC update!
            book.evict_cached_output(&owner);
            assert_eq!(book.cached_output_bytes, 0);
            assert_eq!(book.widgets.render_cache_count(), 0);
            assert_eq!(
                book.widgets.value("w_live"),
                Some(&serde_json::json!(8))
            );
            assert!(book.widgets.has_pending_update("w_live"));
            assert!(book.widgets.has_debounce_task("w_live"));
        })
        .unwrap();
}

#[gpui_kit::test]
fn output_lru_protects_overdraw_and_skips_notify_after_offscreen_eviction(cx: &mut TestAppContext) {
    use gpui_kit::base::Root;
    use std::{cell::Cell as Counter, rc::Rc};

    cx.update(gpui_kit::init);
    let book = cx.update(|cx| cx.new(|cx| Notebook::unconnected(None, cx)));
    let window = cx.open_window(gpui_kit::size(px(900.), px(400.)), |w, cx| {
        book.update(cx, |book, cx| {
            book.receive(many_cells(30), w, cx);
            book.enter_now("row-0", false, false, w, cx);
        });
        Root::new(book.clone(), w, cx)
    });
    cx.update_window(window.into(), |_, w, cx| {
        w.draw(cx).clear(cx);
    })
    .unwrap();
    cx.run_until_parked();

    let notify_count = Rc::new(Counter::new(0));
    let _obs = cx.update(|cx| {
        let count = notify_count.clone();
        App::observe(cx, &book, move |_, _| count.set(count.get() + 1))
    });

    cx.update_window(window.into(), |_, w, cx| {
        book.update(cx, |book, cx| {
            // Find a row that GPUI measured in its 260px overdraw buffer (outside raw viewport).
            let viewport = book.scroll.viewport_bounds();
            let overdraw_row = (0..30).find_map(|i| {
                let id = format!("row-{i}");
                let idx = *book.positions.get(&id)?;
                let b = book.scroll.bounds_for_item(idx)?;
                (!b.intersects(&viewport) && book.cell_within_overdraw(&id)).then_some(id)
            });
            let overdraw_id =
                overdraw_row.expect("260px overdraw buffer should contain a measured row");
            let owner = OutputOwner::Cell {
                id: overdraw_id,
                generation: 1,
            };
            book.outputs.insert(owner.clone(), LoadedOutput::default());
            assert!(
                book.output_owner_pinned(&owner, w),
                "overdraw row must be pinned against LRU eviction"
            );

            // Simulate complete_output finishing for an offscreen row (row-29) that pushes cache
            // over MAX_CACHED_OUTPUT_BYTES: prune_output_cache evicts it and complete_output MUST
            // return without calling remeasure or cx.notify().
            let offscreen = OutputOwner::Cell {
                id: "row-29".into(),
                generation: 1,
            };
            assert!(!book.cell_within_overdraw("row-29"));
            let token = Arc::new(());
            book.outputs.insert(
                offscreen.clone(),
                LoadedOutput {
                    pending: Some(token.clone()),
                    requested: 1,
                    estimated_bytes: MAX_CACHED_OUTPUT_BYTES + 1,
                    ..Default::default()
                },
            );
            book.cached_output_bytes = MAX_CACHED_OUTPUT_BYTES + 1;
            book.force_output_eviction = true;
            let before = notify_count.get();
            book.complete_output(
                &offscreen,
                &token,
                Ok(vec![PresentedOutput::Text("offscreen payload".into())]),
                w,
                cx,
            );
            assert!(
                !book.outputs.contains_key(&offscreen),
                "offscreen entry exceeding byte budget must be evicted"
            );
            assert_eq!(
                notify_count.get(),
                before,
                "evicting an offscreen entry in complete_output must not remeasure/notify"
            );
        });
    })
    .unwrap();
}

#[gpui_kit::test]
fn reused_revision_with_different_server_text_merges_or_conflicts_without_overwriting(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(3);
        // Server has revision 1 on all cells, but its text diverged from the local base_text
        // (simulating a reused revision after recovery/pull/undo).
        snap.cells[0].revision = 1;
        snap.cells[0].source = "top_remote = 99\nmid = 2\nbottom = 3".into();
        snap.cells[1].revision = 1;
        snap.cells[1].source = "x = remote_conflict".into();
        snap.cells[2].revision = 1;
        snap.cells[2].source = "y = remote_publish_conflict".into();
        book.receive(snap, w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book
    });
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            // 1. Replace All with reused revision + non-overlapping server text -> 3-way merge!
            let merge_entry = PendingCellReplacement {
                id: "row-0".into(),
                base_text: Arc::from("top = 1\nmid = 2\nbottom = 3"),
                base_revision: Some(1),
                source: "top = 1\nmid = 2\nbottom = 300".into(),
                run: false,
            };
            let (submission, _, _, _) = book
                .prepare_replacement_submission(merge_entry, w, cx)
                .expect("non-overlapping same-revision edit must three-way merge");
            match submission {
                CellSubmission::Edit { source, .. } => {
                    assert_eq!(source, "top_remote = 99\nmid = 2\nbottom = 300");
                }
                other => panic!("expected Edit submission, got {other:?}"),
            }

            // 2. Replace All with reused revision + conflicting server text -> opens conflict!
            book.ensure_field("row-1", w, cx);
            let conflict_entry = PendingCellReplacement {
                id: "row-1".into(),
                base_text: Arc::from("x = original"),
                base_revision: Some(1),
                source: "x = local_replace".into(),
                run: false,
            };
            assert!(
                book.prepare_replacement_submission(conflict_entry, w, cx)
                    .is_none(),
                "conflicting same-revision Replace All must NOT directly overwrite"
            );
            let conflict = book.fields["row-1"]
                .conflict
                .as_ref()
                .expect("conflict UI must open");
            assert_eq!(conflict.published.as_deref(), Some("x = remote_conflict"));
            assert_eq!(conflict.revision, Some(1));

            // 3. Save / publish_cell with reused revision + conflicting server text -> opens conflict!
            book.ensure_field("row-2", w, cx);
            {
                let field = book.fields.get_mut("row-2").unwrap();
                field.base = Arc::from("y = original");
                field.revision = Some(1);
                field
                    .input
                    .update(cx, |i, cx| i.set_value("y = local_draft", w, cx));
            }
            book.publish_cell("row-2".into(), false, Box::new(|_, _, _| {}), w, cx);
            let pub_conflict = book.fields["row-2"].conflict.as_ref().expect(
                "publish_cell must trigger conflict on reused revision with diverged source",
            );
            assert_eq!(
                pub_conflict.published.as_deref(),
                Some("y = remote_publish_conflict")
            );
            assert_eq!(pub_conflict.revision, Some(1));
        })
        .unwrap();
}

#[gpui_kit::test]
fn deleted_inactive_cell_with_unpublished_edits_remains_reachable_and_cleans_up_on_resolve(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(many_cells(3), w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book
    });
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            // Dirty an INACTIVE cell (`row-1`) while `row-0` stays active.
            book.ensure_field("row-1", w, cx);
            book.fields["row-1"].input.update(cx, |input, cx| {
                input.set_value("unsaved_inactive_edit", w, cx);
                cx.emit(InputEvent::Change);
            });
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            assert_eq!(book.active, "row-0");
            assert!(book.has_cell_draft("row-1"));

            // Another window deletes inactive `row-1`.
            let change = SessionChange {
                cursor: Cursor {
                    session: "test".into(),
                    sequence: 2,
                },
                kind: "cell_deleted".into(),
                actor: None,
                state: None,
                cell: Some(CellChange::Delete { id: "row-1".into() }),
                run: None,
                edit: None,
            };
            book.apply(change, w, cx);

            // Inactive deleted `row-1` MUST stay in displayed rows and positions so Attention
            // can reveal it and keep/discard buttons are reachable!
            assert!(book.cell("row-1").is_none());
            assert!(book.rows.contains(&"row-1".to_owned()));
            assert!(book.positions.contains_key("row-1"));
            assert!(book.fields["row-1"].conflict.is_some());
            assert!(book.has_draft());

            // Resolving inactive deleted `row-1` with Discard removes its row and draft cleanly.
            book.resolve_draft("row-1", false, w, cx);
            assert!(!book.rows.contains(&"row-1".to_owned()));
            assert!(!book.positions.contains_key("row-1"));
            assert!(!book.fields.contains_key("row-1"));
            assert!(!book.unpublished_fields.contains("row-1"));
            assert!(!book.has_draft());
            assert_eq!(book.active, "row-0");
        })
        .unwrap();
}

#[gpui_kit::test]
fn late_save_and_close_and_discard_and_close_replies_preserve_subsequent_typing(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        cx.set_global(crate::Quitting(false));
    });
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(state(1, "x = 1"), w, cx);
        book.enter_now("cell", false, false, w, cx);
        book
    });
    cx.run_until_parked();

    // 1. Save-and-Close: user types while Save is in flight, then even reverts to original text;
    // late Saved reply with the stale attempt_id MUST NOT close!
    let stale_save_attempt = window
        .update(cx, |book, w, cx| {
            let attempt = book.begin_close_attempt();
            book.fields["cell"].input.update(cx, |input, cx| {
                input.set_value("x = 2", w, cx);
                cx.emit(InputEvent::Change);
            });
            attempt
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            assert!(!book.is_close_attempt_active(stale_save_attempt));
            // Revert text back to base so has_draft() is false — stale attempt STILL must be rejected!
            book.fields["cell"].input.update(cx, |input, cx| {
                input.set_value("x = 1", w, cx);
                cx.emit(InputEvent::Change);
            });
            book.saved(
                Ok(Reply::Saved {
                    path: PathBuf::from("/tmp/demo.tb"),
                    revision: 1,
                    drafts: Vec::new(),
                }),
                Some(stale_save_attempt),
                w,
                cx,
            );
            assert!(!book.close.is_awaiting_draft_clear());
            assert!(!book.close.has_pending_close());
            assert!(book.close.active_attempt_id().is_none());
        })
        .unwrap();

    // 2. Discard-and-Close: CloseEditor marks editors readonly while in flight; error re-enables;
    // cancellation via typing rejects late Ok(Reply::Ok) and preserves typed edits!
    let stale_discard_attempt = window
        .update(cx, |book, w, cx| {
            let attempt = book.begin_close_attempt();
            book.close.begin_closing_editor(attempt);
            assert!(
                book.source_readonly("cell"),
                "editors must be read-only while CloseEditor is in flight"
            );

            // Simulate programmatic/queued typing cancelling the in-flight close attempt.
            book.fields["cell"].input.update(cx, |input, cx| {
                input.set_value("x = typed_during_close", w, cx);
                cx.emit(InputEvent::Change);
            });
            attempt
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            assert!(!book.is_close_attempt_active(stale_discard_attempt));
            assert!(
                !book.source_readonly("cell"),
                "cancelling close must immediately re-enable editor writability"
            );

            // Late CloseEditor Ok reply for the stale attempt must NOT close or discard typing!
            book.finish_close_editor_reply(stale_discard_attempt, Ok(Reply::Ok), w, cx);
            assert_eq!(
                book.fields["cell"].input.read(cx).value(),
                "x = typed_during_close"
            );
            assert!(!book.close.has_pending_close());
            assert!(!book.close.is_closing_editor());
            assert!(
                book.message
                    .as_deref()
                    .is_some_and(|m| m.contains("Close cancelled"))
            );

            // Also verify CloseEditor error re-enables editors.
            let attempt_err = book.begin_close_attempt();
            book.close.begin_closing_editor(attempt_err);
            assert!(book.source_readonly("cell"));
            book.finish_close_editor_reply(
                attempt_err,
                Err(anyhow::anyhow!("close refused")),
                w,
                cx,
            );
            assert!(!book.source_readonly("cell"));
            assert!(!book.close.has_pending_close());
        })
        .unwrap();
}

#[gpui_kit::test]
fn expired_run_output_blocks_repeated_requests_distinguishes_transient_errors_and_checks_identity(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::{Actor, ErrorCause, Outcome, SessionRefusal};

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = state(1, "x = 1");
        snap.cells[0].result_revision = Some(1);
        snap.cells[0].result_actor = Some(Actor {
            id: "u1".into(),
            kind: ActorKind::Mac,
        });
        book.receive(snap, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            let cell_range = OutputRange {
                owner: OutputOwner::Cell {
                    id: "cell".into(),
                    generation: 1,
                },
                count: 1,
            };
            book.cell_outputs.insert("cell".into(), cell_range.clone());
            let make_run = |id: &str, cell: Option<&str>| RunState {
                id: id.into(),
                cell: cell.map(Into::into),
                revision: Some(1),
                source: "x = 1".into(),
                actor: Actor {
                    id: "u1".into(),
                    kind: ActorKind::Mac,
                },
                started: true,
                outcome: Some(Outcome::Succeeded),
                duration_ms: Some(4),
                outputs: OutputRange {
                    owner: OutputOwner::Run { id: id.into() },
                    count: 1,
                },
                kernel_generation: None,
            };

            // run-1 completed first, then run-2 superseded it at the SAME revision and actor.
            book.upsert_run(make_run("run-1", Some("cell")), false);
            book.upsert_run(make_run("run-2", Some("cell")), false);
            book.upsert_run(make_run("scratch-old", None), false);

            // 1. Transient transport error must NOT permanently expire run-2.
            let run2_owner = OutputOwner::Run { id: "run-2".into() };
            let tok_transient = Arc::new(());
            book.outputs.insert(
                run2_owner.clone(),
                LoadedOutput {
                    pending: Some(tok_transient.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &run2_owner,
                &tok_transient,
                Err(SessionRefusal {
                    cause: Some(ErrorCause::Disconnected),
                    code: "disconnected".into(),
                    message: "socket reset".into(),
                }
                .into()),
                w,
                cx,
            );
            assert!(
                !book.is_run_output_expired("run-2"),
                "transient transport failure must not mark run permanently expired"
            );

            // 2. Permanent NotFound expiry on superseded run-1 marks it expired permanently,
            // evicts cached outputs without dropping the expiry marker, and does NOT fall back
            // to cell output because run-2 is now the cell's latest completed run!
            let run1_owner = OutputOwner::Run { id: "run-1".into() };
            let tok_expired = Arc::new(());
            book.outputs.insert(
                run1_owner.clone(),
                LoadedOutput {
                    pending: Some(tok_expired.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &run1_owner,
                &tok_expired,
                Err(SessionRefusal {
                    cause: None,
                    code: "not_found".into(),
                    message: "output reference is no longer available".into(),
                }
                .into()),
                w,
                cx,
            );
            assert!(book.is_run_output_expired("run-1"));
            assert!(!book.outputs.contains_key(&run1_owner));
            assert!(
                book.cell_fallback_range_for_run("cell", "run-1").is_none(),
                "superseded run-1 must NOT reuse run-2's retained cell output"
            );
            assert_eq!(
                book.cell_fallback_range_for_run("cell", "run-2"),
                Some(cell_range)
            );

            // 3. Subsequent output/Activity requests for expired run-1 MUST NOT insert a loading
            // entry or loop, and MUST return an explicit unavailable/expired state.
            let run1_range = OutputRange {
                owner: run1_owner.clone(),
                count: 1,
            };
            let view = book.output(&run1_range, w, cx);
            assert!(!view.loading);
            assert_eq!(view.error.as_deref(), Some(EXPIRED_RUN_OUTPUT_MESSAGE));
            assert!(
                !book.outputs.contains_key(&run1_owner),
                "expired run lookup must never queue a new output fetch entry"
            );

            // 4. Activity panel run_detail renders explicit unavailable state without re-requesting.
            let colors = crate::appearance::Colors::from(cx);
            let _ = book.run_detail("run-1", colors, w, cx);
            assert!(!book.outputs.contains_key(&run1_owner));
            assert!(book.is_run_output_expired("run-1"));
        })
        .unwrap();
}

#[gpui_kit::test]
fn deleting_dirty_cell_clears_unpublished_indicator_in_either_reply_order(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(many_cells(3), w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book
    });
    cx.run_until_parked();

    // Order A: subscription CellChange::Delete arrives BEFORE local Delete reply Ok!
    window
        .update(cx, |book, w, cx| {
            book.fields["row-0"].input.update(cx, |input, cx| {
                input.set_value("dirty_before_delete_0", w, cx);
                cx.emit(InputEvent::Change);
            });
            book.ensure_field("row-1", w, cx);
            book.fields["row-1"].input.update(cx, |input, cx| {
                input.set_value("dirty_before_delete_1", w, cx);
                cx.emit(InputEvent::Change);
            });
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            assert!(book.has_cell_draft("row-0"));
            assert!(book.has_cell_draft("row-1"));

            let snap0 = book.capture_field_snapshot("row-0", cx);
            let snap1 = book.capture_field_snapshot("row-1", cx);

            // Subscription deletes row-0 first (retaining dirty field until reply arrives).
            book.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "test".into(),
                        sequence: 2,
                    },
                    kind: "cell_deleted".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Delete { id: "row-0".into() }),
                    run: None,
                    edit: None,
                },
                w,
                cx,
            );
            assert!(book.unpublished_fields.contains("row-0"));

            // Now local Delete reply arrives -> snapshot unchanged so shared cleanup clears it!
            book.finish_delete_cell_reply("row-0", 0, 1, false, snap0, Ok(Reply::Ok), w, cx);
            assert!(!book.fields.contains_key("row-0"));
            assert!(!book.unpublished_fields.contains("row-0"));
            assert!(!book.has_cell_draft("row-0"));
            assert!(!book.rows.contains(&"row-0".to_owned()));

            // Order B: local Delete reply arrives BEFORE subscription CellChange::Delete for row-1!
            book.finish_delete_cell_reply("row-1", 0, 1, false, snap1, Ok(Reply::Ok), w, cx);
            book.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "test".into(),
                        sequence: 3,
                    },
                    kind: "cell_deleted".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Delete { id: "row-1".into() }),
                    run: None,
                    edit: None,
                },
                w,
                cx,
            );
            assert!(!book.fields.contains_key("row-1"));
            assert!(!book.unpublished_fields.contains("row-1"));
            assert!(!book.has_draft());
            assert!(!book.rows.contains(&"row-1".to_owned()));
        })
        .unwrap();
}

#[gpui_kit::test]
fn same_session_projection_preserves_live_widgets_debounce_and_typed_stdin(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::{CellState, Output, Projection, SessionState, StdinPrompt};

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(2);
        snap.stdin_prompt = Some(StdinPrompt {
            run: "run-stdin".into(),
            prompt: "Name: ".into(),
            password: false,
            sequence: 7,
        });
        book.receive(snap, w, cx);
        book
    });
    cx.run_until_parked();

    let make_projection =
        |session_id: &str, seq: u64, include_row1: bool, stdin_prompt: Option<StdinPrompt>| {
            let mut cells = vec![CellState {
                id: "row-0".into(),
                kind: CellKind::Code,
                source: "w0".into(),
                revision: 1,
                result_revision: Some(1),
                result_actor: None,
                previous_session: false,
                exec_count: None,
                exec_ms: None,
                collapsed: false,
                output_collapsed: false,
                sql_connection: None,
                sql_into: None,
                cell_view: None,
                outputs: OutputRange {
                    owner: OutputOwner::Cell {
                        id: "row-0".into(),
                        generation: 1,
                    },
                    count: 1,
                },
            }];
            if include_row1 {
                cells.push(CellState {
                    id: "row-1".into(),
                    kind: CellKind::Code,
                    source: "w1".into(),
                    revision: 1,
                    result_revision: Some(1),
                    result_actor: None,
                    previous_session: false,
                    exec_count: None,
                    exec_ms: None,
                    collapsed: false,
                    output_collapsed: false,
                    sql_connection: None,
                    sql_into: None,
                    cell_view: None,
                    outputs: OutputRange {
                        owner: OutputOwner::Cell {
                            id: "row-1".into(),
                            generation: 1,
                        },
                        count: 1,
                    },
                });
            }
            Projection {
                cursor: Cursor {
                    session: session_id.into(),
                    sequence: seq,
                },
                state: SessionState {
                    path: None,
                    python: PathBuf::from("python3"),
                    lifetime: Lifetime::Editor,
                    revision: 1,
                    saved_revision: 1,
                    drafts: Vec::new(),
                    editor_count: 1,
                    active: None,
                    pending: Vec::new(),
                    pause: None,
                    unknown_runs: Vec::new(),
                    recovery_available: false,
                    recovered_drafts: Vec::new(),
                    backend: Default::default(),
                    kernel_pid: None,
                    kernel_rss_bytes: None,
                    python_version: None,
                    vars_generation: 0,
                    stdin_prompt,
                    drive: None,
                    draft_generation: 0,
                    kernel_generation: 0,
                    drive_sync_in_flight: false,
                    drive_sync_operation_id: None,
                    last_drive_pull_outcome: None,
                },
                cells,
                runs: Vec::new(),
            }
        };

    window
        .update(cx, |book, w, cx| {
            let widget_out = |id: &str, val: &str| {
                let mut data = std::collections::BTreeMap::new();
                data.insert(
                    "application/vnd.turbobook.widget+json".to_owned(),
                    serde_json::json!({
                        "widget_id": id,
                        "kind": "input",
                        "label": id,
                        "value": val
                    })
                    .to_string(),
                );
                PresentedOutput::prepare(Output {
                    kind: "display_data".into(),
                    data,
                    ..Default::default()
                })
            };

            // Register w_keep on row-0 and w_obsolete on row-1 via complete_output.
            prove_cell_run_in_current_kernel(book, "row-0", "run-keep");
            prove_cell_run_in_current_kernel(book, "row-1", "run-obsolete");
            let owner0 = OutputOwner::Cell {
                id: "row-0".into(),
                generation: 1,
            };
            let tok0 = Arc::new(());
            book.outputs.insert(
                owner0.clone(),
                LoadedOutput {
                    pending: Some(tok0.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &owner0,
                &tok0,
                Ok(vec![widget_out("w_keep", "init")]),
                w,
                cx,
            );

            let owner1 = OutputOwner::Cell {
                id: "row-1".into(),
                generation: 1,
            };
            let tok1 = Arc::new(());
            book.outputs.insert(
                owner1.clone(),
                LoadedOutput {
                    pending: Some(tok1.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &owner1,
                &tok1,
                Ok(vec![widget_out("w_obsolete", "old")]),
                w,
                cx,
            );

            // Render input widget w_keep and mutate its live value + pending 80ms debounce update.
            let colors = crate::appearance::Colors::from(cx);
            let spec_keep = crate::widgets::WidgetSpec::Input {
                widget_id: "w_keep".into(),
                label: "Keep".into(),
                value: "init".into(),
            };
            let _ = book.render_widget_output(&spec_keep, colors, w, cx);
            book.widgets
                .set_value("w_keep", serde_json::json!("typed_widget_value"));
            book.widgets.pending_updates_for_test_insert(
                "w_keep".into(),
                serde_json::json!("typed_widget_value"),
                cx,
            );
            book.widgets
                .set_value("w_obsolete", serde_json::json!("gone"));

            // Type text into active stdin_input for (run-stdin, seq 7).
            let stdin_entity = book.ensure_stdin_input("run-stdin", 7, "Name: ", false, w, cx);
            stdin_entity.update(cx, |input, cx| input.set_value("alice", w, cx));

            // 1. Full Projection for SAME session.id: row-0 persists, row-1 is gone, stdin (run-stdin, 7) unchanged!
            let same_proj = make_projection(
                "test",
                2,
                false,
                Some(StdinPrompt {
                    run: "run-stdin".into(),
                    prompt: "Name: ".into(),
                    password: false,
                    sequence: 7,
                }),
            );
            book.project(same_proj, w, cx);

            // w_keep live value + cached control + pending 80ms debounce MUST survive!
            assert_eq!(
                book.widgets.value("w_keep"),
                Some(&serde_json::json!("typed_widget_value"))
            );
            assert!(book.widgets.has_pending_update("w_keep"));
            assert!(book.widgets.has_debounce_task("w_keep"));
            assert!(book.widgets.cached_input_value("w_keep", cx).is_some());
            // Obsolete widget w_obsolete MUST be pruned!
            assert!(!book.widgets.value("w_obsolete").is_some());
            // Typed stdin text MUST survive when (run, sequence) is unchanged!
            let (_, _, preserved_stdin) = book
                .stdin_input
                .as_ref()
                .expect("stdin_input must survive same-session snapshot");
            assert_eq!(preserved_stdin.read(cx).value(), "alice");

            // 2. Full Projection for SAME session.id with DIFFERENT stdin sequence clears stdin_input.
            let next_stdin_proj = make_projection(
                "test",
                3,
                false,
                Some(StdinPrompt {
                    run: "run-stdin".into(),
                    prompt: "Next: ".into(),
                    password: false,
                    sequence: 8,
                }),
            );
            book.project(next_stdin_proj, w, cx);
            assert!(book.stdin_input.is_none());
            assert_eq!(
                book.widgets.value("w_keep"),
                Some(&serde_json::json!("typed_widget_value"))
            );

            // 3. Full Projection for a DIFFERENT session.id resets EVERYTHING!
            let stdin_entity_2 = book.ensure_stdin_input("run-stdin", 8, "Next: ", false, w, cx);
            stdin_entity_2.update(cx, |input, cx| input.set_value("bob", w, cx));
            let new_session_proj = make_projection(
                "different-session",
                1,
                false,
                Some(StdinPrompt {
                    run: "run-stdin".into(),
                    prompt: "Next: ".into(),
                    password: false,
                    sequence: 8,
                }),
            );
            book.project(new_session_proj, w, cx);
            assert_eq!(book.widgets.tracked_widget_count(), 0);
            assert!(!book.widgets.has_pending_update("w_keep"));
            assert!(book.stdin_input.is_none());
        })
        .unwrap();
}

#[gpui_kit::test]
fn overdraw_output_protection_is_symmetric_above_and_below_viewport(cx: &mut TestAppContext) {
    use gpui_kit::base::Root;

    cx.update(gpui_kit::init);
    let book = cx.update(|cx| cx.new(|cx| Notebook::unconnected(None, cx)));
    let window = cx.open_window(gpui_kit::size(px(900.), px(400.)), |w, cx| {
        book.update(cx, |book, cx| {
            book.receive(many_cells(30), w, cx);
            book.enter_now("row-15", false, false, w, cx);
            book.scroll.scroll_to(ListOffset {
                item_ix: 15,
                offset_in_item: px(0.),
            });
        });
        Root::new(book.clone(), w, cx)
    });
    cx.update_window(window.into(), |_, w, cx| {
        w.draw(cx).clear(cx);
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(window.into(), |_, w, cx| {
        book.update(cx, |book, _| {
            let protected = book
                .protected_overdraw_row_range()
                .expect("laid-out list must compute protected overdraw row range");
            // Upper overdraw rows immediately above row-15 MUST be protected even when
            // GPUI ListState::bounds_for_item returns None above the viewport!
            for idx in 12..=14 {
                let id = format!("row-{idx}");
                assert!(
                    book.cell_within_overdraw(&id),
                    "upper overdraw row {id} must be protected (range={protected:?})"
                );
                let owner = OutputOwner::Cell {
                    id: id.clone(),
                    generation: 1,
                };
                book.outputs.insert(owner.clone(), LoadedOutput::default());
                assert!(
                    book.output_owner_pinned(&owner, w),
                    "upper overdraw output {id} must be pinned against eviction"
                );
            }
            // Symmetric lower overdraw rows below the viewport are also protected.
            let lower_end = *protected.end();
            assert!(
                lower_end >= 18,
                "lower overdraw must protect rows below viewport (range={protected:?})"
            );
            assert!(book.cell_within_overdraw(&format!("row-{lower_end}")));

            // Far-away rows above and below the symmetric margin remain evictable.
            assert!(!book.cell_within_overdraw("row-0"));
            assert!(!book.cell_within_overdraw("row-29"));
        });
    })
    .unwrap();
}

#[gpui_kit::test]
fn delayed_delete_reply_preserves_subsequent_typing_in_both_orders(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(many_cells(3), w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book.ensure_field("row-1", w, cx);
        book
    });
    cx.run_until_parked();

    // Capture delete snapshots right when Delete starts for both row-0 and row-1.
    let (snap0, snap1) = window
        .update(cx, |book, w, cx| {
            let snap0 = book.capture_field_snapshot("row-0", cx);
            let snap1 = book.capture_field_snapshot("row-1", cx);
            // User types into BOTH cells AFTER confirming Delete (while Delete RPC is in flight)!
            book.fields["row-0"].input.update(cx, |input, cx| {
                input.set_value("typed_after_delete_0", w, cx);
                cx.emit(InputEvent::Change);
            });
            book.fields["row-1"].input.update(cx, |input, cx| {
                input.set_value("typed_after_delete_1", w, cx);
                cx.emit(InputEvent::Change);
            });
            (snap0, snap1)
        })
        .unwrap();
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            assert_ne!(
                book.fields["row-0"].edit_generation,
                snap0.as_ref().unwrap().edit_generation
            );
            assert_ne!(
                book.fields["row-1"].edit_generation,
                snap1.as_ref().unwrap().edit_generation
            );

            // Order A: subscription CellChange::Delete arrives BEFORE delayed Delete reply Ok!
            book.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "test".into(),
                        sequence: 2,
                    },
                    kind: "cell_deleted".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Delete { id: "row-0".into() }),
                    run: None,
                    edit: None,
                },
                w,
                cx,
            );
            book.finish_delete_cell_reply("row-0", 0, 1, false, snap0, Ok(Reply::Ok), w, cx);
            assert!(
                book.fields.contains_key("row-0"),
                "Order A: delayed Delete reply must NOT erase subsequent typing"
            );
            assert_eq!(
                book.fields["row-0"].input.read(cx).value(),
                "typed_after_delete_0"
            );
            assert!(book.fields["row-0"].conflict.is_some());
            assert!(book.unpublished_fields.contains("row-0"));
            assert!(book.rows.contains(&"row-0".to_owned()));

            // Order B: delayed Delete reply Ok arrives BEFORE subscription CellChange::Delete!
            book.finish_delete_cell_reply("row-1", 1, 1, false, snap1, Ok(Reply::Ok), w, cx);
            book.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "test".into(),
                        sequence: 3,
                    },
                    kind: "cell_deleted".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Delete { id: "row-1".into() }),
                    run: None,
                    edit: None,
                },
                w,
                cx,
            );
            assert!(
                book.fields.contains_key("row-1"),
                "Order B: delayed Delete reply + subscription delete must NOT erase subsequent typing"
            );
            assert_eq!(
                book.fields["row-1"].input.read(cx).value(),
                "typed_after_delete_1"
            );
            assert!(book.fields["row-1"].conflict.is_some());
            assert!(book.unpublished_fields.contains("row-1"));
            assert!(book.rows.contains(&"row-1".to_owned()));
        })
        .unwrap();
}

#[gpui_kit::test]
fn save_and_close_with_two_unpublished_cells_keeps_close_attempt_active(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        cx.set_global(crate::Quitting(false));
    });
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(many_cells(2), w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book.ensure_field("row-1", w, cx);
        book
    });
    cx.run_until_parked();

    // Dirty BOTH cells (row-0 active, row-1 inactive).
    window
        .update(cx, |book, w, cx| {
            book.fields["row-0"].input.update(cx, |input, cx| {
                input.set_value("edited_0", w, cx);
                cx.emit(InputEvent::Change);
            });
            book.fields["row-1"].input.update(cx, |input, cx| {
                input.set_value("edited_1", w, cx);
                cx.emit(InputEvent::Change);
            });
        })
        .unwrap();
    cx.run_until_parked();

    let attempt = window
        .update(cx, |book, w, cx| {
            assert!(book.has_cell_draft("row-0"));
            assert!(book.has_cell_draft("row-1"));
            let attempt = book.begin_close_attempt();

            // Publish acknowledgement clears row-0 while row-1 is STILL unpublished!
            let accepted_0 = AcceptedCell {
                cursor: Cursor {
                    session: "test".into(),
                    sequence: 2,
                },
                id: "row-0".into(),
                revision: 2,
                source: "edited_0".into(),
            };
            assert!(book.reconcile_publish_reply("row-0", "edited_0".into(), accepted_0, w, cx));
            assert!(!book.has_cell_draft("row-0"));
            assert!(book.has_cell_draft("row-1"));
            assert!(
                book.is_close_attempt_active(attempt),
                "clearing published cell 1 while cell 2 remains dirty must NOT cancel Save-and-Close"
            );

            // Publish acknowledgement clears row-1 next -> close attempt STILL active!
            let accepted_1 = AcceptedCell {
                cursor: Cursor {
                    session: "test".into(),
                    sequence: 3,
                },
                id: "row-1".into(),
                revision: 2,
                source: "edited_1".into(),
            };
            assert!(book.reconcile_publish_reply("row-1", "edited_1".into(), accepted_1, w, cx));
            assert!(!book.has_draft());
            assert!(book.is_close_attempt_active(attempt));

            // Actual new user edit STILL cancels the active Save-and-Close attempt!
            book.fields["row-0"].input.update(cx, |input, cx| {
                input.set_value("typed_after_save_close", w, cx);
                cx.emit(InputEvent::Change);
            });
            attempt
        })
        .unwrap();
    cx.run_until_parked();

    window
        .update(cx, |book, _, _| {
            assert!(
                !book.is_close_attempt_active(attempt),
                "new user edit during Save-and-Close must still cancel close attempt"
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn delete_and_undo_reconciles_retained_conflict_and_keeps_via_edit_not_add(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::CellState;

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(many_cells(2), w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            book.fields["row-0"].input.update(cx, |input, cx| {
                input.set_value("my_local_draft", w, cx);
                cx.emit(InputEvent::Change);
            });
        })
        .unwrap();
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            // 1. Another editor deletes row-0 -> retained as deleted-cell conflict (`revision == None`).
            book.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "test".into(),
                        sequence: 2,
                    },
                    kind: "cell_deleted".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Delete { id: "row-0".into() }),
                    run: None,
                    edit: None,
                },
                w,
                cx,
            );
            assert!(book.cell("row-0").is_none());
            assert_eq!(
                book.fields["row-0"]
                    .conflict
                    .as_ref()
                    .and_then(|c| c.revision),
                None
            );

            // 2. Another editor undoes deletion -> CellChange::Upsert restores row-0 at revision 2.
            book.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "test".into(),
                        sequence: 3,
                    },
                    kind: "cell_restored".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Upsert {
                        index: 0,
                        cell: CellState {
                            id: "row-0".into(),
                            kind: CellKind::Code,
                            source: "row_0 = 0".into(),
                            revision: 2,
                            result_revision: None,
                            result_actor: None,
                            previous_session: false,
                            exec_count: None,
                            exec_ms: None,
                            collapsed: false,
                            output_collapsed: false,
                            sql_connection: None,
                            sql_into: None,
                            cell_view: None,
                            outputs: OutputRange {
                                owner: OutputOwner::Cell {
                                    id: "row-0".into(),
                                    generation: 1,
                                },
                                count: 0,
                            },
                        },
                    }),
                    run: None,
                    edit: None,
                },
                w,
                cx,
            );

            // Conflict MUST be reconciled with restored cell's live revision & source!
            let conflict = book.fields["row-0"]
                .conflict
                .as_ref()
                .expect("conflict remains visible for user choice");
            assert_eq!(conflict.revision, Some(2));
            assert_eq!(conflict.published.as_deref(), Some("row_0 = 0"));

            // "Keep my edits" MUST submit CellSubmission::Edit (updating row-0 at rev 2),
            // NEVER CellSubmission::Add (which would create a duplicate cell)!
            book.test_connected_override = true;
            book.test_submitted_cells.clear();
            book.resolve_draft("row-0", true, w, cx);
            assert_eq!(
                book.test_submitted_cells,
                vec![CellSubmission::Edit {
                    cell: "row-0".into(),
                    revision: 2,
                    source: "my_local_draft".into(),
                    run: None,
                }]
            );

            // "Use latest" adopts the restored cell instead of discarding/deleting the field!
            book.resolve_draft("row-0", false, w, cx);
            assert!(book.fields.contains_key("row-0"));
            assert_eq!(book.fields["row-0"].input.read(cx).value(), "row_0 = 0");
            assert_eq!(book.fields["row-0"].revision, Some(2));
            assert!(book.fields["row-0"].conflict.is_none());
        })
        .unwrap();
}

#[gpui_kit::test]
fn activity_expired_run_fallback_is_pinned_under_cache_pressure(cx: &mut TestAppContext) {
    use gpui_kit::base::Root;
    use turbobook::protocol::{Actor, Outcome, Output, RunState};

    cx.update(gpui_kit::init);
    let book = cx.update(|cx| cx.new(|cx| Notebook::unconnected(None, cx)));
    let window = cx.open_window(gpui_kit::size(px(900.), px(400.)), |w, cx| {
        book.update(cx, |book, cx| {
            let mut snap = many_cells(30);
            snap.cells[0].result_revision = Some(1);
            snap.cells[0].result_actor = Some(Actor {
                id: "actor-1".into(),
                kind: ActorKind::Mac,
            });
            book.receive(snap, w, cx);
            let cell0_owner = OutputOwner::Cell {
                id: "row-0".into(),
                generation: 1,
            };
            book.cell_outputs.insert(
                "row-0".into(),
                OutputRange {
                    owner: cell0_owner,
                    count: 1,
                },
            );
            book.upsert_run(
                RunState {
                    id: "run-0".into(),
                    cell: Some("row-0".into()),
                    revision: Some(1),
                    source: "row_0 = 0".into(),
                    actor: Actor {
                        id: "actor-1".into(),
                        kind: ActorKind::Mac,
                    },
                    started: true,
                    outcome: Some(Outcome::Succeeded),
                    outputs: OutputRange {
                        owner: OutputOwner::Run { id: "run-0".into() },
                        count: 1,
                    },
                    duration_ms: Some(12),
                    kernel_generation: None,
                },
                false,
            );
            // Scroll far away so row-0 is outside overdraw!
            book.enter_now("row-25", false, false, w, cx);
            book.scroll.scroll_to(ListOffset {
                item_ix: 25,
                offset_in_item: px(0.),
            });
        });
        Root::new(book.clone(), w, cx)
    });
    cx.update_window(window.into(), |_, w, cx| {
        w.draw(cx).clear(cx);
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(window.into(), |_, w, cx| {
        book.update(cx, |book, cx| {
            assert!(!book.cell_within_overdraw("row-0"));
            book.expired_run_outputs.insert("run-0".into());
            book.shell.selected_run = Some("run-0".into());
            book.force_output_eviction = true;

            // Put an unpinned offscreen cell output in cache pushing total > 128 MiB!
            let victim_owner = OutputOwner::Cell {
                id: "row-2".into(),
                generation: 1,
            };
            let victim_bytes = MAX_CACHED_OUTPUT_BYTES;
            book.outputs.insert(
                victim_owner.clone(),
                LoadedOutput {
                    estimated_bytes: victim_bytes,
                    ..Default::default()
                },
            );
            book.output_lru.push_back(victim_owner.clone());
            book.cached_output_bytes = victim_bytes;

            // Hydrate and complete row-0's retained cell fallback under >128 MiB pressure.
            let fallback_owner = OutputOwner::Cell {
                id: "row-0".into(),
                generation: 1,
            };
            let tok = Arc::new(());
            book.outputs.insert(
                fallback_owner.clone(),
                LoadedOutput {
                    pending: Some(tok.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &fallback_owner,
                &tok,
                Ok(vec![PresentedOutput::prepare(Output {
                    kind: "execute_result".into(),
                    text: Some("fallback output".into()),
                    ..Default::default()
                })]),
                w,
                cx,
            );

            // Fallback MUST stay pinned and cached (while victim_owner is evicted), preventing
            // an infinite eviction/reload loop in Activity!
            assert!(book.output_owner_pinned(&fallback_owner, w));
            assert!(
                book.outputs.contains_key(&fallback_owner),
                "displayed Activity fallback output must NOT be evicted under cache pressure"
            );
            assert!(
                !book.outputs.contains_key(&victim_owner),
                "unpinned offscreen output should be evicted instead"
            );

            // Even if fallback alone exceeds 128 MiB while displayed in Activity, it stays pinned.
            book.outputs
                .get_mut(&fallback_owner)
                .unwrap()
                .estimated_bytes = MAX_CACHED_OUTPUT_BYTES + 1024;
            book.cached_output_bytes = MAX_CACHED_OUTPUT_BYTES + 1024;
            book.prune_output_cache(w);
            assert!(book.outputs.contains_key(&fallback_owner));

            // Deselecting run-0 in Activity unpins the fallback so it can be evicted cleanly.
            book.shell.selected_run = None;
            assert!(!book.output_owner_pinned(&fallback_owner, w));
            book.prune_output_cache(w);
            assert!(!book.outputs.contains_key(&fallback_owner));
        });
    })
    .unwrap();
}

#[gpui_kit::test]
fn widget_pending_update_survives_generation_bump_and_disconnect_reconnect(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::{CellState, Output, Projection, SessionState};

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(many_cells(2), w, cx);
        book
    });
    cx.run_until_parked();

    let make_proj = |session_id: &str, seq: u64, row0_gen: u64| Projection {
        cursor: Cursor {
            session: session_id.into(),
            sequence: seq,
        },
        state: SessionState {
            path: None,
            python: PathBuf::from("python3"),
            lifetime: Lifetime::Editor,
            revision: 1,
            saved_revision: 1,
            drafts: Vec::new(),
            editor_count: 1,
            active: None,
            pending: Vec::new(),
            pause: None,
            unknown_runs: Vec::new(),
            recovery_available: false,
            recovered_drafts: Vec::new(),
            backend: Default::default(),
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            stdin_prompt: None,
            drive: None,
            draft_generation: 0,
            kernel_generation: 0,
            drive_sync_in_flight: false,
            drive_sync_operation_id: None,
            last_drive_pull_outcome: None,
        },
        cells: vec![CellState {
            id: "row-0".into(),
            kind: CellKind::Code,
            source: "w0".into(),
            revision: 1,
            result_revision: Some(1),
            result_actor: None,
            previous_session: false,
            exec_count: None,
            exec_ms: None,
            collapsed: false,
            output_collapsed: false,
            sql_connection: None,
            sql_into: None,
            cell_view: None,
            outputs: OutputRange {
                owner: OutputOwner::Cell {
                    id: "row-0".into(),
                    generation: row0_gen,
                },
                count: 1,
            },
        }],
        runs: vec![completed_cell_run_state("run-undo", "row-0", 1, Some(0))],
    };

    window
        .update(cx, |book, w, cx| {
            prove_cell_run_in_current_kernel(book, "row-0", "run-undo");
            let mut data = std::collections::BTreeMap::new();
            data.insert(
                "application/vnd.turbobook.widget+json".to_owned(),
                serde_json::json!({
                    "widget_id": "w_undo",
                    "kind": "input",
                    "label": "Filter",
                    "value": "init"
                })
                .to_string(),
            );
            let widget_out = PresentedOutput::prepare(Output {
                kind: "display_data".into(),
                data,
                ..Default::default()
            });

            // Register w_undo on row-0 generation 1.
            let owner_gen1 = OutputOwner::Cell {
                id: "row-0".into(),
                generation: 1,
            };
            let tok = Arc::new(());
            book.outputs.insert(
                owner_gen1.clone(),
                LoadedOutput {
                    pending: Some(tok.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(&owner_gen1, &tok, Ok(vec![widget_out]), w, cx);

            // Schedule an 80 ms debounced widget update while connected!
            book.widgets.test_connected_sink = Some(Vec::new());
            book.schedule_widget_update("w_undo".into(), serde_json::json!("v2"), w, cx);
            assert!(book.widgets.has_pending_update("w_undo"));
            assert!(book.widgets.has_debounce_task("w_undo"));

            // 1. P2 #6: Same-session structural undo projection bumps row-0 generation 1 -> 2!
            // Surviving widget w_undo and its pending 80 ms update MUST survive!
            book.project(make_proj("test", 2, 2), w, cx);
            assert!(
                book.widgets.has_pending_update("w_undo"),
                "pending 80 ms widget update must survive same-session generation bump"
            );
            assert!(book.widgets.has_debounce_task("w_undo"));
            assert_eq!(book.widgets.value("w_undo"), Some(&serde_json::json!("v2")));

            // 2. P2 #7: Disconnect BEFORE the 80 ms debounce timer fires!
            book.widgets.test_connected_sink = None;
            book.disconnect_session();
        })
        .unwrap();

    // Advance test clock past 80 ms so the debounce timer fires WHILE disconnected!
    cx.background_executor
        .advance_clock(Duration::from_millis(120));
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            // Debounce timer fired while disconnected -> debounce task ended, yet pending
            // value MUST still be retained (NOT dropped)!
            assert!(!book.widgets.has_debounce_task("w_undo"));
            assert_eq!(
                book.widgets.pending_value("w_undo"),
                Some(&serde_json::json!("v2")),
                "80 ms debounce firing while disconnected must retain pending widget value"
            );

            // Reconnect to the SAME session -> projection bumps row-0 generation (2 -> 3), so
            // reconnect retry waits until generation 3 hydrates and confirms `w_undo` still exists!
            book.widgets.test_connected_sink = Some(Vec::new());
            book.project(make_proj("test", 3, 3), w, cx);
            assert!(
                book.widgets.has_pending_update("w_undo"),
                "reconnect must defer retry until changed cell output generation finishes hydrating"
            );
            let owner_gen3 = OutputOwner::Cell {
                id: "row-0".into(),
                generation: 3,
            };
            let tok3 = Arc::new(());
            let mut data3 = std::collections::BTreeMap::new();
            data3.insert(
                "application/vnd.turbobook.widget+json".to_owned(),
                serde_json::json!({
                    "widget_id": "w_undo",
                    "kind": "input",
                    "label": "Filter",
                    "value": "init"
                })
                .to_string(),
            );
            book.outputs.insert(
                owner_gen3.clone(),
                LoadedOutput {
                    pending: Some(tok3.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &owner_gen3,
                &tok3,
                Ok(vec![PresentedOutput::prepare(Output {
                    kind: "display_data".into(),
                    data: data3,
                    ..Default::default()
                })]),
                w,
                cx,
            );
            assert!(!book.widgets.has_pending_update("w_undo"));
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_undo".to_owned(), serde_json::json!("v2"))][..]),
                "reconnecting to same session must flush retained widget update once output hydrates"
            );

            // Also verify StreamFrame::Resumed defers until replay settles, then flushes on same-session resume!
            book.widgets.test_connected_sink = None;
            book.schedule_widget_update("w_undo".into(), serde_json::json!("v3"), w, cx);
            assert_eq!(
                book.widgets.pending_value("w_undo"),
                Some(&serde_json::json!("v3"))
            );
            book.widgets.test_connected_sink = Some(Vec::new());
            book.stream_frame(
                Ok(ReceivedFrame::reconnected(StreamFrame::Resumed(Cursor {
                    session: "test".into(),
                    sequence: 4,
                }))),
                w,
                cx,
            );
            assert!(
                book.widgets.has_pending_update("w_undo"),
                "StreamFrame::Resumed must defer retry until confirmed snapshot sequence arrives"
            );
        })
        .unwrap();

    // Advancing the clock without a confirmed Snapshot sequence MUST NOT declare replay done!
    cx.background_executor
        .advance_clock(Duration::from_millis(60));
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            assert!(
                book.widgets.has_pending_update("w_undo"),
                "idle timer must NOT falsely settle resumed replay before Snapshot sequence confirms"
            );
            let snap_at_3 = book.state.clone().unwrap();
            book.finish_resumed_snapshot_reply(
                "test",
                snap_at_3,
                0,
                DriveSyncServerState::from_in_flight(false),
                w,
                cx,
            );
            assert!(!book.widgets.has_pending_update("w_undo"));
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_undo".to_owned(), serde_json::json!("v3"))][..])
            );

            // Different session MUST clear pending updates instead of leaking them across sessions.
            book.widgets.test_connected_sink = None;
            book.schedule_widget_update("w_undo".into(), serde_json::json!("v4"), w, cx);
            book.widgets.test_connected_sink = Some(Vec::new());
            book.project(make_proj("brand-new-session", 1, 1), w, cx);
            assert!(!book.widgets.has_pending_update("w_undo"));
            assert!(
                book.widgets
                    .test_connected_sink
                    .as_deref()
                    .unwrap()
                    .is_empty()
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn sql_into_commit_skips_unchanged_and_uses_captured_revision_on_change(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = state(3, "SELECT 1");
        snap.cells[0].kind = CellKind::Sql;
        snap.cells[0].revision = 3;
        snap.cells[0].sql_connection = Some("local".into());
        snap.cells[0].sql_into = Some("df1".into());
        book.receive(snap, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            // 1. Start editing SQL result variable at revision 3 ("df1").
            book.start_edit_sql_into("cell", Some("df1"), w, cx);
            assert_eq!(
                book.sql_into_edit.as_ref().and_then(|e| e.captured_revision),
                Some(3)
            );
            assert_eq!(
                book.sql_into_edit
                    .as_ref()
                    .and_then(|e| e.initial_value.as_deref()),
                Some("df1")
            );

            // Concurrent edit arrives from another editor changing sql_into to "df2" at revision 4!
            book.state.as_mut().unwrap().cells[0].revision = 4;
            book.state.as_mut().unwrap().cells[0].sql_into = Some("df2".into());

            // User blurs without changing the input -> MUST skip SetSqlMeta so "df2" is NOT overwritten!
            assert_eq!(
                book.plan_commit_sql_into("cell", cx),
                None,
                "unchanged SQL result-variable input must skip SetSqlMeta even after concurrent edit"
            );

            // 2. Start editing again at revision 4 ("df2"), concurrent edit bumps to revision 5,
            // and user modifies input to "df3" -> MUST send captured revision 4 (NOT 5)!
            book.start_edit_sql_into("cell", Some("df2"), w, cx);
            book.state.as_mut().unwrap().cells[0].revision = 5;
            book.state.as_mut().unwrap().cells[0].sql_into = Some("df_concurrent".into());
            let input = book.sql_into_edit.as_ref().unwrap().input.clone();
            input.update(cx, |state, cx| state.set_value("df3", w, cx));
            assert_eq!(
                book.plan_commit_sql_into("cell", cx),
                Some(Request::SetSqlMeta {
                    id: "cell".into(),
                    connection: Some("local".into()),
                    into: Some("df3".into()),
                    expected_revision: Some(4),
                }),
                "modified SQL result-variable input must send captured_revision=Some(4)"
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn delayed_delete_reply_preserves_uncommitted_ime_composition_and_replacement_editor(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(many_cells(4), w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book.ensure_field("row-1", w, cx);
        book.ensure_field("row-2", w, cx);
        book.ensure_field("row-3", w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            let snap0 = book.capture_field_snapshot("row-0", cx);
            let snap1 = book.capture_field_snapshot("row-1", cx);
            let snap2 = book.capture_field_snapshot("row-2", cx);
            let snap3 = book.capture_field_snapshot("row-3", cx);
            let gen0 = snap0.as_ref().unwrap().edit_generation;
            let gen1 = snap1.as_ref().unwrap().edit_generation;
            let gen2 = snap2.as_ref().unwrap().edit_generation;

            // 1. Real GPUI IME composition (`replace_and_mark_text_in_range`) mutates buffer
            // WITHOUT emitting `InputEvent::Change`, so `edit_generation` stays unchanged!
            book.fields["row-0"].input.update(cx, |input, cx| {
                input.replace_and_mark_text_in_range(None, "あ", None, w, cx);
            });
            book.fields["row-1"].input.update(cx, |input, cx| {
                input.replace_and_mark_text_in_range(None, "い", None, w, cx);
            });
            // 2. Direct silent buffer mutation without `InputEvent::Change` (e.g. `set_value`).
            book.fields["row-2"].input.update(cx, |input, cx| {
                input.set_value("silent_mutation_without_change_event", w, cx);
            });
            assert_eq!(book.fields["row-0"].edit_generation, gen0);
            assert_eq!(book.fields["row-1"].edit_generation, gen1);
            assert_eq!(book.fields["row-2"].edit_generation, gen2);
            assert!(composing(&book.fields["row-0"].input.clone(), w, cx));
            assert!(composing(&book.fields["row-1"].input.clone(), w, cx));

            // Order A: subscription CellChange::Delete arrives BEFORE delayed Delete reply Ok!
            book.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "test".into(),
                        sequence: 2,
                    },
                    kind: "cell_deleted".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Delete { id: "row-0".into() }),
                    run: None,
                    edit: None,
                },
                w,
                cx,
            );
            book.finish_delete_cell_reply("row-0", 0, 1, false, snap0, Ok(Reply::Ok), w, cx);
            assert!(
                book.fields.contains_key("row-0"),
                "Order A: uncommitted IME text must NOT be discarded by delayed Delete reply"
            );
            assert!(book.fields["row-0"].input.read(cx).value().contains('あ'));
            assert!(book.fields["row-0"].conflict.is_some());
            assert!(book.unpublished_fields.contains("row-0"));

            // Order B: delayed Delete reply Ok arrives BEFORE subscription CellChange::Delete!
            book.finish_delete_cell_reply("row-1", 1, 1, false, snap1, Ok(Reply::Ok), w, cx);
            book.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "test".into(),
                        sequence: 3,
                    },
                    kind: "cell_deleted".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Delete { id: "row-1".into() }),
                    run: None,
                    edit: None,
                },
                w,
                cx,
            );
            assert!(
                book.fields.contains_key("row-1"),
                "Order B: uncommitted IME text must NOT be discarded by delayed Delete reply"
            );
            assert!(book.fields["row-1"].input.read(cx).value().contains('い'));
            assert!(book.fields["row-1"].conflict.is_some());
            assert!(book.unpublished_fields.contains("row-1"));

            // Silent buffer mutation without `InputEvent::Change` is also retained!
            book.finish_delete_cell_reply("row-2", 2, 1, false, snap2, Ok(Reply::Ok), w, cx);
            assert!(book.fields.contains_key("row-2"));
            assert_eq!(
                book.fields["row-2"].input.read(cx).value(),
                "silent_mutation_without_change_event"
            );
            assert!(book.fields["row-2"].conflict.is_some());

            // 3. Replacement editor entity (e.g. cell replaced/recreated) must NOT be wiped by
            // stale delete reply targeting the old editor entity!
            let old_entity_id = snap3.as_ref().unwrap().editor_entity_id;
            book.fields.remove("row-3");
            book.state.as_mut().unwrap().cells[1].revision = 5;
            book.ensure_field("row-3", w, cx);
            let new_entity_id = book.fields["row-3"].input.entity_id();
            assert_ne!(new_entity_id, old_entity_id);
            book.finish_delete_cell_reply("row-3", 3, 1, false, snap3, Ok(Reply::Ok), w, cx);
            assert!(
                book.fields.contains_key("row-3"),
                "stale Delete reply must NOT wipe a replacement editor entity"
            );
            assert_eq!(book.fields["row-3"].input.entity_id(), new_entity_id);
            assert!(book.fields["row-3"].conflict.is_none());
        })
        .unwrap();
}

#[gpui_kit::test]
fn programmatic_merged_source_replacement_does_not_cancel_save_and_close(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        cx.set_global(crate::Quitting(false));
    });
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(many_cells(3), w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book.ensure_field("row-1", w, cx);
        book.ensure_field("row-2", w, cx);
        book
    });
    cx.run_until_parked();

    // Dirty BOTH row-0 (active) and row-1 (inactive); keep row-2 clean.
    window
        .update(cx, |book, w, cx| {
            book.fields["row-0"].input.update(cx, |input, cx| {
                input.set_value("edited_active = 1", w, cx);
                cx.emit(InputEvent::Change);
            });
            book.fields["row-1"].input.update(cx, |input, cx| {
                input.set_value("line_a = 1\nmy_line_b = 2", w, cx);
                cx.emit(InputEvent::Change);
            });
        })
        .unwrap();
    cx.run_until_parked();

    let attempt = window
        .update(cx, |book, w, cx| {
            assert_eq!(book.active, "row-0");
            assert!(book.has_cell_draft("row-0"));
            assert!(book.has_cell_draft("row-1"));
            let attempt = book.begin_close_attempt();

            // Another editor edited a different line in inactive row-1 -> Save and Close merges
            // cleanly, so `reconcile_publish_reply` replaces row-1's buffer via `replace_all`
            // (which emits GPUI `InputEvent::Change` asynchronously when effects flush!).
            let merged_row_1 = "line_a = 999_from_other_editor\nmy_line_b = 2";
            let accepted_1 = AcceptedCell {
                cursor: Cursor {
                    session: "test".into(),
                    sequence: 2,
                },
                id: "row-1".into(),
                revision: 3,
                source: merged_row_1.into(),
            };
            assert!(book.reconcile_publish_reply(
                "row-1",
                "line_a = 1\nmy_line_b = 2".into(),
                accepted_1,
                w,
                cx,
            ));

            // Remote sync update on unrelated clean inactive cell row-2 also uses programmatic replace!
            let mut updated_row_2 = book.cell("row-2").unwrap().clone();
            updated_row_2.revision = 2;
            updated_row_2.source = "remote_edit_on_row_2 = 42".into();
            book.sync_field(&updated_row_2, w, cx);
            attempt
        })
        .unwrap();

    // Flush GPUI's queued `InputEvent::Change` effects from `replace_all`!
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            assert_eq!(
                book.fields["row-1"].input.read(cx).value(),
                "line_a = 999_from_other_editor\nmy_line_b = 2"
            );
            assert_eq!(
                book.fields["row-2"].input.read(cx).value(),
                "remote_edit_on_row_2 = 42"
            );
            assert!(
                book.is_close_attempt_active(attempt),
                "programmatic merged/sync source replacement must NEVER cancel Save and Close"
            );

            // Actual intervening user typing in inactive row-1 STILL cancels Save and Close!
            book.fields["row-1"].input.update(cx, |input, cx| {
                input.set_value("user_typed_after_merge", w, cx);
                cx.emit(InputEvent::Change);
            });
        })
        .unwrap();
    cx.run_until_parked();

    window
        .update(cx, |book, _, _| {
            assert!(
                !book.is_close_attempt_active(attempt),
                "actual user typing after merge must still cancel Save and Close"
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn ssh_reconnection_retains_and_retries_failed_widget_update_on_resume(cx: &mut TestAppContext) {
    use turbobook::protocol::{ErrorCause, SessionRefusal};

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(many_cells(1), w, cx);
        book
    });
    cx.run_until_parked();

    // 1. Timer fires while SSH is dropping/reconnecting (connection STILL appears present):
    // RPC fails with transport error -> retained until `StreamFrame::Resumed` retries it!
    window
        .update(cx, |book, w, cx| {
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets
                .test_next_dispatch_errors
                .push_back(anyhow::Error::new(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "ssh channel closed during automatic reconnect",
                )));
            book.schedule_widget_update("w_ssh".into(), serde_json::json!("v2"), w, cx);
            assert!(book.widgets.has_pending_update("w_ssh"));
        })
        .unwrap();

    cx.background_executor
        .advance_clock(Duration::from_millis(120));
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            // Timer fired and RPC failed with BrokenPipe -> sink got nothing, yet pending value is RETAINED!
            assert!(
                book.widgets
                    .test_connected_sink
                    .as_deref()
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(
                book.widgets.pending_value("w_ssh"),
                Some(&serde_json::json!("v2")),
                "transport failure during automatic SSH reconnect must retain latest pending widget value"
            );
            assert!(!book.widgets.has_in_flight_update("w_ssh"));

            // Automatic SSH reconnect completes and emits `StreamFrame::Resumed` -> defers
            // until confirmed `Reply::Snapshot` sequence arrives!
            book.stream_frame(
                Ok(ReceivedFrame::reconnected(StreamFrame::Resumed(Cursor {
                    session: "test".into(),
                    sequence: 2,
                }))),
                w,
                cx,
            );
            assert!(book.widgets.has_pending_update("w_ssh"));
        })
        .unwrap();

    cx.background_executor
        .advance_clock(Duration::from_millis(60));
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            assert!(
                book.widgets.has_pending_update("w_ssh"),
                "idle timer must NOT falsely settle resumed replay before Snapshot sequence confirms"
            );
            let snap = book.state.clone().unwrap();
            book.finish_resumed_snapshot_reply(
                "test",
                snap,
                0,
                DriveSyncServerState::from_in_flight(false),
                w,
                cx,
            );
            assert!(!book.widgets.has_pending_update("w_ssh"));
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_ssh".to_owned(), serde_json::json!("v2"))][..]),
                "StreamFrame::Resumed must automatically retry retained widget update after Snapshot confirms"
            );

            // 2. Out-of-order race: `StreamFrame::Resumed` arrives BEFORE the failing RPC callback!
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets.test_defer_dispatch_errors = true;
            book.widgets
                .test_next_dispatch_errors
                .push_back(anyhow::Error::new(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "stale ssh socket reset",
                )));
            book.send_widget_update("w_race".into(), serde_json::json!("v3"), w, cx);
            assert!(book.widgets.has_in_flight_update("w_race"));

            // Resumed fires while the stale RPC is still in flight.
            book.stream_frame(
                Ok(ReceivedFrame::reconnected(StreamFrame::Resumed(Cursor {
                    session: "test".into(),
                    sequence: 3,
                }))),
                w,
                cx,
            );
            assert!(
                book.widgets
                    .test_connected_sink
                    .as_deref()
                    .unwrap()
                    .is_empty()
            );

            // Now the stale RPC fails during resumed replay -> requeued until Snapshot confirms!
            book.widgets.test_defer_dispatch_errors = false;
            book.deliver_deferred_widget_errors(w, cx);
        })
        .unwrap();

    cx.background_executor
        .advance_clock(Duration::from_millis(60));
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            assert!(book.widgets.has_pending_update("w_race"));
            let snap = book.state.clone().unwrap();
            book.finish_resumed_snapshot_reply(
                "test",
                snap,
                0,
                DriveSyncServerState::from_in_flight(false),
                w,
                cx,
            );
            assert!(!book.widgets.has_pending_update("w_race"));
            assert!(!book.widgets.has_in_flight_update("w_race"));
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_race".to_owned(), serde_json::json!("v3"))][..])
            );

            // 3. Newer `seq` supersedes a failing older `seq` -> older failure must NOT overwrite newer value!
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets.test_defer_dispatch_errors = true;
            book.widgets
                .test_next_dispatch_errors
                .push_back(anyhow::Error::new(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "old seq failed",
                )));
            book.send_widget_update("w_seq".into(), serde_json::json!("old"), w, cx);
            book.widgets.test_defer_dispatch_errors = false;
            book.send_widget_update("w_seq".into(), serde_json::json!("new"), w, cx);
            book.deliver_deferred_widget_errors(w, cx);
            assert!(!book.widgets.has_pending_update("w_seq"));
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_seq".to_owned(), serde_json::json!("new"))][..])
            );

            // 4. Non-transport server refusal must NOT be requeued.
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets
                .test_next_dispatch_errors
                .push_back(anyhow::Error::new(SessionRefusal {
                    code: "not_found".into(),
                    message: "widget gone".into(),
                    cause: Some(ErrorCause::NotFound),
                }));
            book.send_widget_update("w_refused".into(), serde_json::json!("x"), w, cx);
            assert!(!book.widgets.has_pending_update("w_refused"));
            assert!(book.message.is_some());

            // 5. Full `disconnect_session()` while an RPC is in flight requeues it into `pending_updates`.
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets.test_defer_dispatch_errors = true;
            book.widgets
                .test_next_dispatch_errors
                .push_back(anyhow::Error::new(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "eof",
                )));
            book.send_widget_update("w_disc".into(), serde_json::json!("v5"), w, cx);
            assert!(book.widgets.has_in_flight_update("w_disc"));
            book.disconnect_session();
            assert!(!book.widgets.has_in_flight_update("w_disc"));
            assert_eq!(
                book.widgets.pending_value("w_disc"),
                Some(&serde_json::json!("v5"))
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn sql_connection_menu_reads_live_sql_into_and_revision_at_click_time(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = state(3, "SELECT 1");
        snap.cells[0].kind = CellKind::Sql;
        snap.cells[0].revision = 3;
        snap.cells[0].sql_connection = Some("local".into());
        snap.cells[0].sql_into = Some("df1".into());
        book.receive(snap, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, _, _| {
            // While the SQL connection dropdown menu is open (originally rendered at rev 3 with
            // `sql_into = "df1"`), another editor changes `sql_into` to `"df2"` at revision 4!
            book.state.as_mut().unwrap().cells[0].revision = 4;
            book.state.as_mut().unwrap().cells[0].sql_into = Some("df2".into());

            // Clicking `@warehouse` MUST read current `(cell.sql_into, cell.revision)` together
            // at click time — preserving `"df2"` while changing ONLY the connection!
            assert_eq!(
                book.plan_set_sql_connection("cell", "warehouse".into()),
                Some(Request::SetSqlMeta {
                    id: "cell".into(),
                    connection: Some("warehouse".into()),
                    into: Some("df2".into()),
                    expected_revision: Some(4),
                }),
                "SQL connection menu must preserve concurrent sql_into='df2' instead of overwriting with stale 'df1'"
            );

            // If cell is converted away from SQL or removed while menu is open, click is a no-op.
            book.state.as_mut().unwrap().cells[0].kind = CellKind::Code;
            assert_eq!(
                book.plan_set_sql_connection("cell", "warehouse".into()),
                None
            );
            assert_eq!(
                book.plan_set_sql_connection("missing-cell", "warehouse".into()),
                None
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn save_and_close_cancels_when_any_editor_has_uncommitted_ime_composition(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        cx.set_global(crate::Quitting(false));
    });
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(Some(PathBuf::from("/tmp/ime-save.tb")), cx);
        let mut snap = many_cells(2);
        snap.path = Some(PathBuf::from("/tmp/ime-save.tb"));
        // Unsaved result (dirty notebook) with clean source editors.
        snap.saved_revision = 0;
        book.receive(snap, w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book.ensure_field("row-1", w, cx);
        book
    });
    cx.run_until_parked();

    // 1. Save reply arrives while inactive editor holds uncommitted IME composition
    // (`replace_and_mark_text_in_range` emits NO `InputEvent::Change`, so `has_draft()` is false).
    window
        .update(cx, |book, w, cx| {
            cx.global_mut::<crate::Quitting>().0 = true;
            let attempt_id = book.begin_close_attempt();
            book.fields["row-1"].input.update(cx, |input, cx| {
                input.replace_and_mark_text_in_range(None, "漢字", None, w, cx);
            });
            assert!(
                !book.has_draft(),
                "IME marked text without InputEvent::Change leaves has_draft() false"
            );
            assert!(composing(&book.fields["row-1"].input.clone(), w, cx));

            book.saved(
                Ok(Reply::Saved {
                    path: PathBuf::from("/tmp/ime-save.tb"),
                    revision: 1,
                    drafts: Vec::new(),
                }),
                Some(attempt_id),
                w,
                cx,
            );
            assert!(
                !book.is_close_after_draft_for_test(),
                "save reply must cancel pending close when any editor has uncommitted IME composition"
            );
            assert!(!cx.global::<crate::Quitting>().0);
            assert!(book.fields["row-1"].input.read(cx).value().contains("漢字"));
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1, "tab window must remain open");

    // 2. Final draft acknowledgement (`finish_draft_reply` -> `finish_close_after_save`) arrives
    // while active editor has active IME composition -> must cancel close and keep tab open!
    window
        .update(cx, |book, w, cx| {
            // Reset row-1 back to clean published text first so only row-0 has IME composition.
            let orig_1 = book.cell("row-1").unwrap().source.clone();
            book.fields["row-1"].input.update(cx, |input, cx| {
                input.replace_all(orig_1, w, cx);
            });
        })
        .unwrap();
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            cx.global_mut::<crate::Quitting>().0 = true;
            let _attempt_id = book.arm_close_after_draft_for_test();
            book.sending_draft = true;
            book.draft_saved = Some(LocalDraft {
                cell: Some("row-0".into()),
                base_revision: Some(1),
                base: Arc::from("x = 0"),
                source: Rope::from("old"),
            });
            // User starts IME composition in row-0 while Draft(None) ack is in flight!
            book.fields["row-0"].input.update(cx, |input, cx| {
                input.replace_and_mark_text_in_range(None, "候補", None, w, cx);
            });
            assert!(!book.has_draft());
            assert!(composing(&book.fields["row-0"].input.clone(), w, cx));

            book.finish_draft_reply(None, Ok(Reply::Ok), w, cx);
            assert!(
                !book.is_close_after_draft_for_test(),
                "final draft acknowledgement must cancel close when IME composition is active"
            );
            assert!(!cx.global::<crate::Quitting>().0);
            assert!(book.fields["row-0"].input.read(cx).value().contains("候補"));
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1, "tab window must remain open");
}

#[gpui_kit::test]
fn pending_destructive_drive_pull_blocks_publish_on_navigation_and_draft_send(
    cx: &mut TestAppContext,
) {
    use turbobook::drive::{DriveSyncMeta, DriveSyncOutcome, DriveSyncState};

    cx.update(gpui_kit::init);
    let path = PathBuf::from("/tmp/pull-nav.tb");
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(Some(path.clone()), cx);
        let mut snap = many_cells(2);
        snap.id = "sess-nav".into();
        snap.path = Some(path.clone());
        snap.cells[0].source = "x = 0".into();
        snap.cells[1].source = "y = 0".into();
        book.receive(snap, w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book.ensure_field("row-1", w, cx);
        book
    });
    cx.run_until_parked();

    // User edits row-0 before confirming destructive Drive pull.
    window
        .update(cx, |book, w, cx| {
            book.fields["row-0"].input.update(cx, |input, cx| {
                input.set_value("discard_me = 1", w, cx);
                cx.emit(InputEvent::Change);
            });
        })
        .unwrap();
    cx.run_until_parked();

    let (pull_id, pre_pull) = window
        .update(cx, |book, w, cx| {
            book.test_connected_override = true;
            book.test_submitted_cells.clear();
            book.test_sent_drafts.clear();

            let (pull_id, pre_pull) = book
                .begin_pending_destructive_drive_pull(cx)
                .expect("start destructive pull");
            assert!(book.has_pending_destructive_pull());

            // Navigating from row-0 -> row-1 during the in-flight destructive pull MUST NOT
            // auto-publish row-0's confirmed-for-discard draft or send a Draft RPC!
            book.enter("row-1", true, w, cx);
            assert_eq!(book.active, "row-1");
            assert!(
                book.test_submitted_cells.is_empty(),
                "navigation during in-flight destructive Drive pull must NOT publish discarded draft"
            );
            assert!(
                book.test_sent_drafts.is_empty(),
                "navigation during in-flight destructive Drive pull must NOT send Draft RPC"
            );

            // Navigating back to row-0 and triggering note_draft/send_draft also suppresses it.
            book.enter("row-0", true, w, cx);
            assert_eq!(book.active, "row-0");
            book.note_draft(w, cx);
            book.send_draft(w, cx);
            assert!(book.test_submitted_cells.is_empty());
            assert!(book.test_sent_drafts.is_empty());
            (pull_id, pre_pull)
        })
        .unwrap();

    // Advancing the draft timer while pull is in flight must still emit zero Draft RPCs.
    cx.background_executor
        .advance_clock(Duration::from_millis(250));
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            assert!(book.test_submitted_cells.is_empty());
            assert!(book.test_sent_drafts.is_empty());

            // Output-only pull completes (source stays "x = 0", only outputs changed on server).
            let op_id = book
                .drive_sync
                .active_destructive_pull()
                .as_ref()
                .unwrap()
                .operation_id
                .clone();
            book.drive_sync
                .set_last_observed_pull_outcome(Some((op_id, true, true)));
            let outcome = DriveSyncOutcome {
                action: "pulled".into(),
                conflict: false,
                local_path: path.clone(),
                drive: DriveSyncMeta {
                    file_id: "f-nav".into(),
                    name: "pull-nav.ipynb".into(),
                    web_view_link: None,
                    last_synced_at: None,
                    remote_modified_time: None,
                    head_revision_id: None,
                    state: DriveSyncState::Synced,
                    message: None,
                },
                remote: None,
            };
            book.finish_drive_sync_reply(
                crate::drive_ui::DriveSyncReplyContext {
                    pull: true,
                    discard_local: true,
                    expected_session_id: Some("sess-nav"),
                    sync_id: Some(pull_id),
                    operation_id: None,
                    pre_pull_drafts: &pre_pull,
                },
                Ok(Reply::DriveSynced(outcome)),
                w,
                cx,
            );
            assert!(book.drive_sync.active_destructive_pull().is_none());
            assert_eq!(book.fields["row-0"].input.read(cx).value(), "x = 0");
            assert!(
                book.test_submitted_cells.is_empty(),
                "discarded draft must never have been published"
            );
            assert!(!book.has_draft());
        })
        .unwrap();
}

#[gpui_kit::test]
fn destructive_drive_pull_aba_edit_preserves_draft_on_normal_and_committed_with_error(
    cx: &mut TestAppContext,
) {
    use turbobook::drive::{DriveSyncMeta, DriveSyncOutcome, DriveSyncState};

    cx.update(gpui_kit::init);
    let path = PathBuf::from("/tmp/pull-aba.tb");
    let make_outcome = |state: DriveSyncState| DriveSyncOutcome {
        action: "pulled".into(),
        conflict: false,
        local_path: path.clone(),
        drive: DriveSyncMeta {
            file_id: "f-aba".into(),
            name: "pull-aba.ipynb".into(),
            web_view_link: None,
            last_synced_at: None,
            remote_modified_time: None,
            head_revision_id: None,
            state,
            message: None,
        },
        remote: None,
    };

    for use_committed_with_error in [false, true] {
        let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            book.test_connected_override = true;
            let mut snap = many_cells(3);
            snap.id = "sess-aba".into();
            snap.path = Some(path.clone());
            snap.cells[0].source = "x = 0".into();
            snap.cells[1].source = "y = 0".into();
            snap.cells[2].source = "z = 0".into();
            book.receive(snap, w, cx);
            book.enter_now("row-0", false, false, w, cx);
            book.ensure_field("row-1", w, cx);
            book.ensure_field("row-2", w, cx);
            book
        });
        cx.run_until_parked();

        // Dirty all three cells before confirming pull.
        window
            .update(cx, |book, w, cx| {
                book.fields["row-0"].input.update(cx, |i, cx| {
                    i.set_value("x = 1", w, cx);
                    cx.emit(InputEvent::Change);
                });
                book.fields["row-1"].input.update(cx, |i, cx| {
                    i.set_value("y = 1", w, cx);
                    cx.emit(InputEvent::Change);
                });
                book.fields["row-2"].input.update(cx, |i, cx| {
                    i.set_value("z = 1", w, cx);
                    cx.emit(InputEvent::Change);
                });
            })
            .unwrap();
        cx.run_until_parked();

        let (pull_id, pre_pull) = window
            .update(cx, |book, w, cx| {
                let (pull_id, pre_pull) = book
                    .begin_pending_destructive_drive_pull(cx)
                    .expect("start destructive pull");
                // Perform ABA edit on row-0 while pull is in flight: "x = 1" -> "x = 2" -> "x = 1"!
                book.fields["row-0"].input.update(cx, |i, cx| {
                    i.set_value("x = 2", w, cx);
                    cx.emit(InputEvent::Change);
                });
                (pull_id, pre_pull)
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                book.fields["row-0"].input.update(cx, |i, cx| {
                    i.set_value("x = 1", w, cx);
                    cx.emit(InputEvent::Change);
                });
                // Leave row-1 untouched; start uncommitted IME composition on row-2!
                book.fields["row-2"].input.update(cx, |i, cx| {
                    i.replace_and_mark_text_in_range(None, "あ", None, w, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                // Verify row-0 text equals pre-pull text ("x = 1"), yet edit_generation advanced!
                assert_eq!(book.fields["row-0"].input.read(cx).value(), "x = 1");
                assert_ne!(
                    book.fields["row-0"].edit_generation,
                    pre_pull["row-0"].edit_generation
                );
                // Because row-0 was re-edited, navigating away now IS allowed to publish it.
                assert!(!book.field_confirmed_for_destructive_pull_discard("row-0", w, cx));
                assert!(book.field_confirmed_for_destructive_pull_discard("row-1", w, cx));
                assert!(!book.field_confirmed_for_destructive_pull_discard("row-2", w, cx));

                // Server reloads pulled sources.
                book.state.as_mut().unwrap().cells[0].revision = 2;
                book.state.as_mut().unwrap().cells[0].source = "remote_x = 99".into();
                book.state.as_mut().unwrap().cells[1].revision = 2;
                book.state.as_mut().unwrap().cells[1].source = "remote_y = 99".into();
                book.state.as_mut().unwrap().cells[2].revision = 2;
                book.state.as_mut().unwrap().cells[2].source = "remote_z = 99".into();

                let op_id = book
                    .drive_sync
                    .active_destructive_pull()
                    .as_ref()
                    .unwrap()
                    .operation_id
                    .clone();
                book.drive_sync
                    .set_last_observed_pull_outcome(Some((op_id, true, true)));
                let reply = if use_committed_with_error {
                    Reply::DriveSyncCommittedWithError {
                        outcome: make_outcome(DriveSyncState::Dirty),
                        message: "manifest write failed".into(),
                    }
                } else {
                    Reply::DriveSynced(make_outcome(DriveSyncState::Synced))
                };
                book.finish_drive_sync_reply(
                    crate::drive_ui::DriveSyncReplyContext {
                        pull: true,
                        discard_local: true,
                        expected_session_id: Some("sess-aba"),
                        sync_id: Some(pull_id),
                        operation_id: None,
                        pre_pull_drafts: &pre_pull,
                    },
                    Ok(reply),
                    w,
                    cx,
                );

                // row-0 (ABA edit x=1 -> x=2 -> x=1) MUST be preserved!
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "x = 1",
                    "ABA edit must be preserved (committed_with_error={use_committed_with_error})"
                );
                // row-1 (untouched during pull) MUST be discarded to pulled source.
                assert_eq!(book.fields["row-1"].input.read(cx).value(), "remote_y = 99");
                // row-2 (active IME composition during pull) MUST be preserved!
                assert!(book.fields["row-2"].input.read(cx).value().contains('あ'));
                assert!(book.drive_sync.active_destructive_pull().is_none());
            })
            .unwrap();
    }
}

#[gpui_kit::test]
fn widget_updates_enforce_strict_one_in_flight_no_out_of_order_overwrite(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(many_cells(1), w, cx);
        book
    });
    cx.run_until_parked();

    // 1. Value 10 is in flight; newer value 20 arrives via debounce AND send AND flush ->
    // MUST stay queued in pending_updates until 10 completes, then dispatch 20 strictly after 10!
    window
        .update(cx, |book, w, cx| {
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets.test_defer_dispatch_ok = true;
            book.send_widget_update("w_order".into(), serde_json::json!(10), w, cx);
            assert_eq!(
                book.widgets.in_flight_value("w_order"),
                Some(&serde_json::json!(10))
            );
            assert_eq!(book.widgets.deferred_reply_count(), 1);

            // Schedule newer value 20 while 10 is still in flight.
            book.schedule_widget_update("w_order".into(), serde_json::json!(20), w, cx);
            assert_eq!(
                book.widgets.pending_value("w_order"),
                Some(&serde_json::json!(20))
            );
        })
        .unwrap();

    // Even after the 80 ms debounce fires, 20 MUST NOT dispatch concurrently with 10!
    cx.background_executor
        .advance_clock(Duration::from_millis(120));
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            assert_eq!(
                book.widgets.deferred_reply_count(),
                1,
                "20 must not dispatch concurrently while 10 is in flight"
            );
            assert_eq!(
                book.widgets.in_flight_value("w_order"),
                Some(&serde_json::json!(10))
            );
            assert_eq!(
                book.widgets.pending_value("w_order"),
                Some(&serde_json::json!(20))
            );

            // Explicit immediate send (20) and resume flush ALSO must respect one-in-flight!
            book.send_widget_update("w_order".into(), serde_json::json!(20), w, cx);
            book.flush_pending_widget_updates(w, cx);
            assert_eq!(book.widgets.deferred_reply_count(), 1);
            assert_eq!(
                book.widgets.in_flight_value("w_order"),
                Some(&serde_json::json!(10))
            );
            assert_eq!(
                book.widgets.pending_value("w_order"),
                Some(&serde_json::json!(20))
            );

            // Complete 10 -> strictly dispatches 20 next (no out-of-order overwrite possible!).
            book.widgets.test_defer_dispatch_ok = false;
            assert!(book.deliver_next_deferred_widget_reply(w, cx));
            assert!(!book.widgets.has_in_flight_update("w_order"));
            assert!(!book.widgets.has_pending_update("w_order"));
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(
                    &[
                        ("w_order".to_owned(), serde_json::json!(10)),
                        ("w_order".to_owned(), serde_json::json!(20)),
                    ][..]
                )
            );
        })
        .unwrap();

    // 2. Delayed retry 10 in flight while 20 and 30 arrive -> coalesces to 30 and dispatches
    // strictly after retry 10 finishes!
    window
        .update(cx, |book, w, cx| {
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets.test_defer_dispatch_errors = false;
            book.widgets.test_defer_dispatch_ok = true;
            book.widgets
                .test_next_dispatch_errors
                .push_back(anyhow::Error::new(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "transient drop",
                )));
            book.send_widget_update("w_retry_ord".into(), serde_json::json!(10), w, cx);
            assert!(book.widgets.has_retry_task("w_retry_ord"));
        })
        .unwrap();

    // Advance 250ms so retry 10 is dispatched and held in flight!
    cx.background_executor
        .advance_clock(Duration::from_millis(260));
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            assert_eq!(
                book.widgets.in_flight_value("w_retry_ord"),
                Some(&serde_json::json!(10))
            );
            assert_eq!(book.widgets.deferred_reply_count(), 1);
            book.send_widget_update("w_retry_ord".into(), serde_json::json!(20), w, cx);
            book.send_widget_update("w_retry_ord".into(), serde_json::json!(30), w, cx);
            assert_eq!(book.widgets.deferred_reply_count(), 1);
            assert_eq!(
                book.widgets.pending_value("w_retry_ord"),
                Some(&serde_json::json!(30))
            );

            book.widgets.test_defer_dispatch_ok = false;
            assert!(book.deliver_next_deferred_widget_reply(w, cx));
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(
                    &[
                        ("w_retry_ord".to_owned(), serde_json::json!(10)),
                        ("w_retry_ord".to_owned(), serde_json::json!(30)),
                    ][..]
                )
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn widget_isolated_connected_transport_error_retries_and_surfaces_error_on_exhaustion(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(many_cells(1), w, cx);
        book
    });
    cx.run_until_parked();

    // 1. Transient isolated transport failure on a connected session recovers via automatic retry!
    window
        .update(cx, |book, w, cx| {
            book.widgets.test_connected_sink = Some(Vec::new());
            for _ in 0..2 {
                book.widgets
                    .test_next_dispatch_errors
                    .push_back(anyhow::Error::new(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "isolated transport glitch",
                    )));
            }
            book.send_widget_update("w_auto".into(), serde_json::json!("ok"), w, cx);
            assert!(book.widgets.has_retry_task("w_auto"));
            assert_eq!(
                book.widgets.pending_value("w_auto"),
                Some(&serde_json::json!("ok"))
            );
            assert!(book.widgets.failed_error("w_auto").is_none());
        })
        .unwrap();

    // Retry 1 (250ms) fails -> schedules retry 2 (500ms).
    cx.background_executor
        .advance_clock(Duration::from_millis(260));
    cx.run_until_parked();
    window
        .update(cx, |book, _, _| {
            assert!(book.widgets.has_retry_task("w_auto"));
            assert!(
                book.widgets
                    .test_connected_sink
                    .as_deref()
                    .unwrap()
                    .is_empty()
            );
        })
        .unwrap();

    // Retry 2 (500ms) succeeds!
    cx.background_executor
        .advance_clock(Duration::from_millis(520));
    cx.run_until_parked();
    window
        .update(cx, |book, _, _| {
            assert!(!book.widgets.has_retry_task("w_auto"));
            assert!(!book.widgets.has_pending_update("w_auto"));
            assert!(book.widgets.failed_error("w_auto").is_none());
            assert!(book.message.is_none());
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_auto".to_owned(), serde_json::json!("ok"))][..])
            );
        })
        .unwrap();

    // 2. Persistent isolated transport failure exhausts bounded attempts (3 total: 1 initial +
    // 2 backoff retries) and surfaces an explicit error + manual Retry capability!
    window
        .update(cx, |book, w, cx| {
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets.test_dispatched_requests.clear();
            for _ in 0..4 {
                book.widgets
                    .test_next_dispatch_errors
                    .push_back(anyhow::Error::new(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "persistent widget pipe failure",
                    )));
            }
            book.send_widget_update("w_exhaust".into(), serde_json::json!(42), w, cx);
            assert!(book.widgets.has_retry_task("w_exhaust"));
            assert_eq!(book.widgets.test_dispatched_requests.len(), 1);
        })
        .unwrap();

    for step_ms in [260_u64, 520] {
        cx.background_executor
            .advance_clock(Duration::from_millis(step_ms));
        cx.run_until_parked();
    }

    window
        .update(cx, |book, w, cx| {
            assert_eq!(
                book.widgets.test_dispatched_requests.len(),
                3,
                "must execute exactly 3 total transmissions (1 initial + 2 retries)"
            );
            assert_eq!(
                book.widgets.test_next_dispatch_errors.len(),
                1,
                "4th error must remain unconsumed after 3-attempt cap"
            );
            book.widgets.test_next_dispatch_errors.clear();
            assert!(
                !book.widgets.has_pending_update("w_exhaust"),
                "exhausted widget update must not remain silently queued forever"
            );
            assert!(!book.widgets.has_retry_task("w_exhaust"));
            assert!(!book.widgets.has_in_flight_update("w_exhaust"));
            assert!(
                book.widgets.failed_error("w_exhaust").is_some(),
                "exhausted widget must expose explicit per-widget error state"
            );
            assert!(
                book.message
                    .as_deref()
                    .is_some_and(|m| m.contains("3 attempts")),
                "exhausted widget must surface explicit error message, got {:?}",
                book.message
            );

            // Manual Retry recovers once transport succeeds again!
            book.retry_failed_widget_update("w_exhaust", w, cx);
            assert!(book.widgets.failed_error("w_exhaust").is_none());
            assert!(book.message.is_none());
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_exhaust".to_owned(), serde_json::json!(42))][..])
            );
        })
        .unwrap();

    // 3. Obsolete retry is cancelled immediately when a newer value arrives OR widget is pruned!
    window
        .update(cx, |book, w, cx| {
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets
                .test_next_dispatch_errors
                .push_back(anyhow::Error::new(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "err1",
                )));
            book.send_widget_update("w_cancel".into(), serde_json::json!("stale"), w, cx);
            assert!(book.widgets.has_retry_task("w_cancel"));
            book.widgets.prune_id("w_cancel");
            assert!(!book.widgets.has_retry_task("w_cancel"));

            book.widgets
                .test_next_dispatch_errors
                .push_back(anyhow::Error::new(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "err2",
                )));
            book.send_widget_update("w_newer".into(), serde_json::json!("old"), w, cx);
            assert!(book.widgets.has_retry_task("w_newer"));
            book.send_widget_update("w_newer".into(), serde_json::json!("fresh"), w, cx);
            assert!(!book.widgets.has_retry_task("w_newer"));
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_newer".to_owned(), serde_json::json!("fresh"))][..])
            );
        })
        .unwrap();

    cx.background_executor.advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    window
        .update(cx, |book, _, _| {
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_newer".to_owned(), serde_json::json!("fresh"))][..]),
                "cancelled/pruned retries must never fire later"
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn late_delete_reply_after_undo_preserves_reconciled_conflict_preview(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(2);
        snap.cells[0].source = "orig = 1".into();
        snap.cells[1].source = "clean = 2".into();
        book.receive(snap, w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book.ensure_field("row-1", w, cx);
        book
    });
    cx.run_until_parked();

    let (snap0, snap1, orig_entity_0) = window
        .update(cx, |book, w, cx| {
            let snap0 = book.capture_field_snapshot("row-0", cx);
            let snap1 = book.capture_field_snapshot("row-1", cx);
            let orig_entity_0 = book.fields["row-0"].input.entity_id();
            // User edits row-0 while Delete RPC (rev 1) is in flight!
            book.fields["row-0"].input.update(cx, |i, cx| {
                i.set_value("my_post_delete_edit = 42", w, cx);
                cx.emit(InputEvent::Change);
            });
            (snap0, snap1, orig_entity_0)
        })
        .unwrap();
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            // 1. Subscription delivers CellChange::Delete for row-0 -> retained as deleted conflict
            // on the SAME editor entity (`orig_entity_0`).
            book.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "test".into(),
                        sequence: 2,
                    },
                    kind: "cell_deleted".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Delete { id: "row-0".into() }),
                    run: None,
                    edit: None,
                },
                w,
                cx,
            );
            assert_eq!(book.fields["row-0"].input.entity_id(), orig_entity_0);
            assert_eq!(
                book.fields["row-0"]
                    .conflict
                    .as_ref()
                    .and_then(|c| c.revision),
                None
            );

            // 2. Undo restores row-0 at revision 2 BEFORE the late Delete reply arrives!
            let mut restored = book.cell("row-1").unwrap().clone();
            restored.id = "row-0".into();
            restored.revision = 2;
            restored.source = "restored_by_undo = 7".into();
            book.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "test".into(),
                        sequence: 3,
                    },
                    kind: "undo".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Upsert {
                        index: 0,
                        cell: turbobook::protocol::CellState {
                            id: restored.id.clone(),
                            kind: restored.kind,
                            source: restored.source.clone(),
                            revision: restored.revision,
                            outputs: OutputRange {
                                owner: OutputOwner::Cell {
                                    id: restored.id.clone(),
                                    generation: 2,
                                },
                                count: 0,
                            },
                            result_revision: None,
                            result_actor: None,
                            previous_session: false,
                            exec_count: None,
                            exec_ms: None,
                            collapsed: false,
                            output_collapsed: false,
                            sql_connection: None,
                            sql_into: None,
                            cell_view: None,
                        },
                    }),
                    run: None,
                    edit: None,
                },
                w,
                cx,
            );
            assert_eq!(book.fields["row-0"].input.entity_id(), orig_entity_0);
            assert_eq!(
                book.fields["row-0"]
                    .conflict
                    .as_ref()
                    .and_then(|c| c.revision),
                Some(2)
            );
            assert_eq!(
                book.fields["row-0"]
                    .conflict
                    .as_ref()
                    .and_then(|c| c.published.as_deref()),
                Some("restored_by_undo = 7")
            );

            // 3. Late Delete reply (deleted_revision = 1) arrives with SAME editor entity!
            // MUST be ignored completely so the reconciled conflict preview is NEVER reset!
            book.finish_delete_cell_reply("row-0", 0, 1, false, snap0, Ok(Reply::Ok), w, cx);
            assert_eq!(book.fields["row-0"].input.entity_id(), orig_entity_0);
            assert_eq!(
                book.fields["row-0"]
                    .conflict
                    .as_ref()
                    .and_then(|c| c.revision),
                Some(2),
                "late Delete reply must not reset reconciled conflict revision to None"
            );
            assert_eq!(
                book.fields["row-0"]
                    .conflict
                    .as_ref()
                    .and_then(|c| c.published.as_deref()),
                Some("restored_by_undo = 7"),
                "late Delete reply must not reset reconciled conflict preview text to None"
            );
            book.test_connected_override = true;
            book.test_submitted_cells.clear();
            book.resolve_draft("row-0", true, w, cx);
            assert_eq!(
                book.test_submitted_cells,
                vec![CellSubmission::Edit {
                    cell: "row-0".into(),
                    revision: 2,
                    source: "my_post_delete_edit = 42".into(),
                    run: None,
                }]
            );

            // 4. Clean cell restored at newer revision 2 also ignores late Delete reply completely.
            book.collapsed_cells.insert("row-1".into());
            book.state.as_mut().unwrap().cells[1].revision = 2;
            book.finish_delete_cell_reply("row-1", 1, 1, false, snap1, Ok(Reply::Ok), w, cx);
            assert!(book.fields.contains_key("row-1"));
            assert!(book.collapsed_cells.contains("row-1"));
        })
        .unwrap();
}

#[gpui_kit::test]
fn destructive_drive_pull_blocked_by_in_flight_publish_replacements_and_draft_send(
    cx: &mut TestAppContext,
) {
    use turbobook::drive::{DriveSyncMeta, DriveSyncOutcome, DriveSyncState};

    cx.update(gpui_kit::init);
    let path = PathBuf::from("/tmp/pull-inflight-edits.tb");
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(Some(path.clone()), cx);
        book.test_connected_override = true;
        let mut snap = many_cells(2);
        snap.id = "sess-repl".into();
        snap.path = Some(path.clone());
        snap.cells[0].source = "foo = 1".into();
        snap.cells[1].source = "foo = 2".into();
        book.receive(snap, w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book.ensure_field("row-1", w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            // Dirty row-0 so pull would be destructive.
            book.fields["row-0"].input.update(cx, |i, cx| {
                i.set_value("bar = 1", w, cx);
                cx.emit(InputEvent::Change);
            });
            book.fields["row-1"].input.update(cx, |i, cx| {
                i.set_value("bar = 2", w, cx);
                cx.emit(InputEvent::Change);
            });
        })
        .unwrap();
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            book.test_submitted_cells.clear();
            book.test_drive_sync_requests.clear();
            let confirm = book.capture_drive_pull_confirm().unwrap();

            // 1. In-flight cell publication blocks destructive pull before prompt AND before dispatch.
            book.publishing = true;
            book.sync_notebook_with_drive(false, true, w, cx);
            assert!(book.drive_sync.pending_pull_confirm().is_none());
            assert!(
                book.message
                    .as_deref()
                    .is_some_and(|m| m.contains("pending cell edits or draft sync")),
                "unexpected message: {:?}",
                book.message
            );
            book.execute_drive_sync(false, true, true, Some(confirm.clone()), w, cx);
            assert!(book.test_drive_sync_requests.is_empty());
            book.publishing = false;

            // 2. Queued Replace All (`pending_replacements`) blocks destructive pull before prompt
            // AND before dispatch.
            book.pending_replacements.push_back(PendingCellReplacement {
                id: "row-1".into(),
                base_text: Arc::from("foo = 2"),
                base_revision: Some(1),
                source: "bar = 2".into(),
                run: false,
            });
            book.sync_notebook_with_drive(false, true, w, cx);
            assert!(book.drive_sync.pending_pull_confirm().is_none());
            assert!(
                book.message
                    .as_deref()
                    .is_some_and(|m| m.contains("pending cell edits or draft sync"))
            );
            book.execute_drive_sync(false, true, true, Some(confirm.clone()), w, cx);
            assert!(book.test_drive_sync_requests.is_empty());

            // 3. Defense-in-depth: if a destructive pull IS active when cell 1's publish completes,
            // `finish_publish_step` -> `drain_pending_replacements` MUST NOT dispatch queued cell 2!
            let (pull_id, pre_pull) = book
                .begin_pending_destructive_drive_pull(cx)
                .expect("start pull guard");
            book.publishing = true;
            book.finish_publish_step(false, |_, _, _| {}, w, cx);
            assert!(
                book.test_submitted_cells.is_empty(),
                "drain_pending_replacements must not submit queued replacements while destructive Drive pull is in flight"
            );
            assert_eq!(book.pending_replacements.len(), 1);

            // When the destructive pull finishes and discards pre-pull drafts, row-1's queued
            // replacement is stripped and NEVER submitted!
            book.state.as_mut().unwrap().cells[0].revision = 2;
            book.state.as_mut().unwrap().cells[0].source = "remote_0 = 10".into();
            book.state.as_mut().unwrap().cells[1].revision = 2;
            book.state.as_mut().unwrap().cells[1].source = "remote_1 = 20".into();
            let op_id = book
                .drive_sync.active_destructive_pull()
                .as_ref()
                .unwrap()
                .operation_id
                .clone();
            book.drive_sync.set_last_observed_pull_outcome(Some((op_id, true, true)));
            let outcome = DriveSyncOutcome {
                action: "pulled".into(),
                conflict: false,
                local_path: path.clone(),
                drive: DriveSyncMeta {
                    file_id: "f-repl".into(),
                    name: "pull.ipynb".into(),
                    web_view_link: None,
                    last_synced_at: None,
                    remote_modified_time: None,
                    head_revision_id: None,
                    state: DriveSyncState::Synced,
                    message: None,
                },
                remote: None,
            };
            book.finish_drive_sync_reply(
    crate::drive_ui::DriveSyncReplyContext {
        pull: true,
        discard_local: true,
        expected_session_id: Some("sess-repl"),
        sync_id: Some(pull_id),
        operation_id: None,
        pre_pull_drafts: &pre_pull,
    },
    Ok(Reply::DriveSynced(outcome)),
    w,
    cx,
);
            assert!(book.drive_sync.active_destructive_pull().is_none());
            assert!(book.pending_replacements.is_empty());
            assert!(book.test_submitted_cells.is_empty());
            assert_eq!(book.fields["row-1"].input.read(cx).value(), "remote_1 = 20");

            // 4. In-flight draft transmission (`sending_draft`) blocks destructive pull before
            // prompt AND before dispatch!
            book.sending_draft = true;
            book.sync_notebook_with_drive(false, true, w, cx);
            assert!(book.drive_sync.pending_pull_confirm().is_none());
            assert!(
                book.message
                    .as_deref()
                    .is_some_and(|m| m.contains("pending cell edits or draft sync"))
            );
            book.execute_drive_sync(false, true, true, Some(confirm.clone()), w, cx);
            assert!(book.test_drive_sync_requests.is_empty());

            // 5. Once `sending_draft` finishes, destructive pull dispatches cleanly!
            book.sending_draft = false;
            book.execute_drive_sync(false, true, true, Some(confirm), w, cx);
            assert_eq!(book.test_drive_sync_requests.len(), 1);
            assert!(book.has_pending_destructive_pull());
        })
        .unwrap();
}

#[gpui_kit::test]
fn widget_client_id_survives_same_session_reconnect_and_resets_on_new_session_or_restart(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::{CellState, Output, Projection, SessionState};

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(1);
        snap.id = "sess-a".into();
        book.receive(snap, w, cx);
        book
    });
    cx.run_until_parked();

    let make_proj = |session_id: &str, seq: u64| Projection {
        cursor: Cursor {
            session: session_id.into(),
            sequence: seq,
        },
        state: SessionState {
            path: None,
            python: PathBuf::from("python3"),
            lifetime: Lifetime::Editor,
            revision: 1,
            saved_revision: 1,
            drafts: Vec::new(),
            editor_count: 1,
            active: None,
            pending: Vec::new(),
            pause: None,
            unknown_runs: Vec::new(),
            recovery_available: false,
            recovered_drafts: Vec::new(),
            backend: Default::default(),
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            stdin_prompt: None,
            drive: None,
            draft_generation: 0,
            kernel_generation: 0,
            drive_sync_in_flight: false,
            drive_sync_operation_id: None,
            last_drive_pull_outcome: None,
        },
        cells: vec![CellState {
            id: "row-0".into(),
            kind: CellKind::Code,
            source: "w".into(),
            revision: 1,
            result_revision: Some(1),
            result_actor: None,
            previous_session: false,
            exec_count: None,
            exec_ms: None,
            collapsed: false,
            output_collapsed: false,
            sql_connection: None,
            sql_into: None,
            cell_view: None,
            outputs: OutputRange {
                owner: OutputOwner::Cell {
                    id: "row-0".into(),
                    generation: 1,
                },
                count: 1,
            },
        }],
        runs: vec![completed_cell_run_state("run-undo", "row-0", 1, Some(0))],
    };

    window
        .update(cx, |book, w, cx| {
            prove_cell_run_in_current_kernel(book, "row-0", "run-undo");
            let mut data = std::collections::BTreeMap::new();
            data.insert(
                "application/vnd.turbobook.widget+json".to_owned(),
                serde_json::json!({
                    "widget_id": "w_slider",
                    "kind": "slider",
                    "label": "N",
                    "value": 0,
                    "min": 0,
                    "max": 100,
                    "step": 1
                })
                .to_string(),
            );
            let owner = OutputOwner::Cell {
                id: "row-0".into(),
                generation: 1,
            };
            let tok = Arc::new(());
            book.outputs.insert(
                owner.clone(),
                LoadedOutput {
                    pending: Some(tok.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &owner,
                &tok,
                Ok(vec![PresentedOutput::prepare(Output {
                    kind: "display_data".into(),
                    data,
                    ..Default::default()
                })]),
                w,
                cx,
            );

            let id_sess_a = book.widget_client_id.clone();
            assert!(!id_sess_a.is_empty());

            // 1. Send slider 10 while connected (deferred in-flight on connection 1).
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets.test_defer_dispatch_ok = true;
            book.send_widget_update("w_slider".into(), serde_json::json!(10), w, cx);
            assert_eq!(book.widgets.test_dispatched_requests.len(), 1);
            let (wid1, val1, cid1, seq1) = book.widgets.test_dispatched_requests[0].clone();
            assert_eq!(wid1, "w_slider");
            assert_eq!(val1, serde_json::json!(10));
            assert_eq!(cid1, id_sess_a);

            // 2. Full disconnect + reconnect to SAME session "sess-a" -> client_id MUST be
            // preserved and subsequent update 20 MUST have strictly higher seq!
            book.widgets.test_connected_sink = None;
            book.disconnect_session();
            assert_eq!(
                book.widget_client_id, id_sess_a,
                "disconnect_session must preserve widget_client_id for same-session reconnect"
            );

            book.widgets.test_defer_dispatch_ok = false;
            book.widgets.test_connected_sink = Some(Vec::new());
            book.send_widget_update("w_slider".into(), serde_json::json!(20), w, cx);
            book.project(make_proj("sess-a", 2), w, cx);
            assert_eq!(book.widget_client_id, id_sess_a);
            let (wid2, val2, cid2, seq2) = book
                .widgets
                .test_dispatched_requests
                .last()
                .cloned()
                .unwrap();
            assert_eq!(wid2, "w_slider");
            assert_eq!(val2, serde_json::json!(20));
            assert_eq!(cid2, id_sess_a);
            assert!(
                seq2 > seq1,
                "widget sequence must stay strictly monotonic across disconnect/reconnect ({seq2} > {seq1})"
            );

            // 3. Kernel restart resets widget_client_id to a fresh UUID while seq stays monotonic!
            book.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-a".into(),
                        sequence: 3,
                    },
                    kind: "kernel_restarted".into(),
                    actor: None,
                    state: None,
                    cell: None,
                    run: None,
                    edit: None,
                },
                w,
                cx,
            );
            let id_after_restart = book.widget_client_id.clone();
            assert_ne!(
                id_after_restart, id_sess_a,
                "kernel restart must allocate a brand-new widget_client_id"
            );
            book.send_widget_update("w_slider".into(), serde_json::json!(30), w, cx);
            let (_, _, cid3, seq3) = book
                .widgets
                .test_dispatched_requests
                .last()
                .cloned()
                .unwrap();
            assert_eq!(cid3, id_after_restart);
            assert!(seq3 > seq2);

            // 4. Brand-new session.id resets widget_client_id to a fresh UUID while seq stays monotonic!
            book.project(make_proj("sess-b", 1), w, cx);
            let id_sess_b = book.widget_client_id.clone();
            assert_ne!(
                id_sess_b, id_after_restart,
                "switching to a brand-new session.id must reset widget_client_id"
            );
            book.send_widget_update("w_slider".into(), serde_json::json!(40), w, cx);
            let (_, _, cid4, seq4) = book
                .widgets
                .test_dispatched_requests
                .last()
                .cloned()
                .unwrap();
            assert_eq!(cid4, id_sess_b);
            assert!(seq4 > seq3);
        })
        .unwrap();
}

#[gpui_kit::test]
fn ordinary_same_session_snapshot_preserves_exhausted_widget_and_in_progress_retry_with_exact_three_attempts(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::{CellState, Output, Projection, SessionState};

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(many_cells(1), w, cx);
        book
    });
    cx.run_until_parked();

    let make_split_proj = |seq: u64, with_second_cell: bool| {
        let mut cells = vec![CellState {
            id: "row-0".into(),
            kind: CellKind::Code,
            source: "w_split".into(),
            revision: 1,
            result_revision: Some(1),
            result_actor: None,
            previous_session: false,
            exec_count: None,
            exec_ms: None,
            collapsed: false,
            output_collapsed: false,
            sql_connection: None,
            sql_into: None,
            cell_view: None,
            outputs: OutputRange {
                owner: OutputOwner::Cell {
                    id: "row-0".into(),
                    generation: 1,
                },
                count: 1,
            },
        }];
        if with_second_cell {
            cells.push(CellState {
                id: "row-1".into(),
                kind: CellKind::Code,
                source: "split_bottom".into(),
                revision: 1,
                result_revision: None,
                result_actor: None,
                previous_session: false,
                exec_count: None,
                exec_ms: None,
                collapsed: false,
                output_collapsed: false,
                sql_connection: None,
                sql_into: None,
                cell_view: None,
                outputs: OutputRange {
                    owner: OutputOwner::Cell {
                        id: "row-1".into(),
                        generation: 1,
                    },
                    count: 0,
                },
            });
        }
        Projection {
            cursor: Cursor {
                session: "test".into(),
                sequence: seq,
            },
            state: SessionState {
                path: None,
                python: PathBuf::from("python3"),
                lifetime: Lifetime::Editor,
                revision: 2,
                saved_revision: 1,
                drafts: Vec::new(),
                editor_count: 1,
                active: None,
                pending: Vec::new(),
                pause: None,
                unknown_runs: Vec::new(),
                recovery_available: false,
                recovered_drafts: Vec::new(),
                backend: Default::default(),
                kernel_pid: None,
                kernel_rss_bytes: None,
                python_version: None,
                vars_generation: 0,
                stdin_prompt: None,
                drive: None,
                draft_generation: 0,
                kernel_generation: 0,
                drive_sync_in_flight: false,
                drive_sync_operation_id: None,
                last_drive_pull_outcome: None,
            },
            cells,
            runs: vec![completed_cell_run_state("run-split", "row-0", 1, Some(0))],
        }
    };

    window
        .update(cx, |book, w, cx| {
            prove_cell_run_in_current_kernel(book, "row-0", "run-split");
            let mut data = std::collections::BTreeMap::new();
            data.insert(
                "application/vnd.turbobook.widget+json".to_owned(),
                serde_json::json!({
                    "widget_id": "w_split",
                    "kind": "checkbox",
                    "label": "Flag",
                    "value": false
                })
                .to_string(),
            );
            let owner = OutputOwner::Cell {
                id: "row-0".into(),
                generation: 1,
            };
            let tok = Arc::new(());
            book.outputs.insert(
                owner.clone(),
                LoadedOutput {
                    pending: Some(tok.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &owner,
                &tok,
                Ok(vec![PresentedOutput::prepare(Output {
                    kind: "display_data".into(),
                    data,
                    ..Default::default()
                })]),
                w,
                cx,
            );

            // Queue 4 errors so any bug attempting a 4th transmission is caught immediately.
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets.test_dispatched_requests.clear();
            for _ in 0..4 {
                book.widgets
                    .test_next_dispatch_errors
                    .push_back(anyhow::Error::new(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "isolated failure",
                    )));
            }

            // Attempt 1 (initial transmission) fails -> schedules backoff retry 1.
            book.send_widget_update("w_split".into(), serde_json::json!(true), w, cx);
            assert_eq!(book.widgets.test_dispatched_requests.len(), 1);
            assert!(book.widgets.has_retry_task("w_split"));
            assert_eq!(book.widgets.pending_attempts("w_split"), Some(1));

            // Ordinary same-session cell-split Projection while connected MUST preserve
            // the in-progress retry task and attempt count without resetting or re-dispatching!
            book.project(make_split_proj(2, true), w, cx);
            assert_eq!(
                book.widgets.test_dispatched_requests.len(),
                1,
                "ordinary cell-split snapshot must not re-dispatch an in-progress backoff retry"
            );
            assert!(book.widgets.has_retry_task("w_split"));
            assert_eq!(book.widgets.pending_attempts("w_split"), Some(1));
        })
        .unwrap();

    // Retry 1 (attempt 2, after 250ms) fails -> schedules retry 2 (500ms).
    cx.background_executor
        .advance_clock(Duration::from_millis(260));
    cx.run_until_parked();
    window
        .update(cx, |book, _, _| {
            assert_eq!(book.widgets.test_dispatched_requests.len(), 2);
            assert!(book.widgets.has_retry_task("w_split"));
            assert_eq!(book.widgets.pending_attempts("w_split"), Some(2));
        })
        .unwrap();

    // Retry 2 (attempt 3, after 500ms) fails -> EXHAUSTED at exactly 3 total transmissions!
    cx.background_executor
        .advance_clock(Duration::from_millis(520));
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            assert_eq!(
                book.widgets.test_dispatched_requests.len(),
                3,
                "must cap at exactly 3 total transmissions (1 initial + 2 retries)"
            );
            assert_eq!(book.widgets.test_next_dispatch_errors.len(), 1);
            assert!(!book.widgets.has_retry_task("w_split"));
            assert!(!book.widgets.has_pending_update("w_split"));
            assert!(book.widgets.failed_error("w_split").is_some());
            assert_eq!(book.widgets.failed_attempts("w_split"), Some(3));

            // Ordinary same-session snapshot (e.g. cell split / undo while connected) MUST
            // preserve the exhausted error + Retry button and NOT restart retries!
            book.project(make_split_proj(3, false), w, cx);
            assert_eq!(
                book.widgets.test_dispatched_requests.len(),
                3,
                "ordinary snapshot must NOT restart exhausted widget retries"
            );
            assert!(
                book.widgets.failed_error("w_split").is_some(),
                "exhausted error + Retry state must survive ordinary same-session snapshot"
            );
            assert_eq!(book.widgets.failed_attempts("w_split"), Some(3));
            assert!(!book.widgets.has_retry_task("w_split"));

            // Actual transport recovery (`StreamFrame::Resumed`) defers for replay, then DOES
            // retry the exhausted widget once replay settles!
            book.widgets.test_next_dispatch_errors.clear();
            book.stream_frame(
                Ok(ReceivedFrame::reconnected(StreamFrame::Resumed(Cursor {
                    session: "test".into(),
                    sequence: 4,
                }))),
                w,
                cx,
            );
            assert_eq!(book.widgets.test_dispatched_requests.len(), 3);
        })
        .unwrap();

    cx.background_executor
        .advance_clock(Duration::from_millis(60));
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            assert_eq!(
                book.widgets.test_dispatched_requests.len(),
                3,
                "50ms idle timer was removed; replay must wait for confirmed Snapshot sequence"
            );
            let snap = book.state.clone().unwrap();
            book.finish_resumed_snapshot_reply(
                "test",
                snap,
                0,
                DriveSyncServerState::from_in_flight(false),
                w,
                cx,
            );
            assert_eq!(book.widgets.test_dispatched_requests.len(), 4);
            assert!(book.widgets.failed_error("w_split").is_none());
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_split".to_owned(), serde_json::json!(true))][..])
            );

            // Actual transport recovery after `disconnect_session()` + reconnect `Projection`
            // ALSO retries an exhausted widget!
            book.widgets.test_connected_sink = Some(Vec::new());
            for _ in 0..3 {
                book.widgets
                    .test_next_dispatch_errors
                    .push_back(anyhow::Error::new(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "fail before disconnect",
                    )));
            }
            book.send_widget_update("w_split".into(), serde_json::json!(false), w, cx);
        })
        .unwrap();

    for step_ms in [260_u64, 520] {
        cx.background_executor
            .advance_clock(Duration::from_millis(step_ms));
        cx.run_until_parked();
    }
    window
        .update(cx, |book, w, cx| {
            assert!(book.widgets.failed_error("w_split").is_some());
            book.widgets.test_connected_sink = None;
            book.disconnect_session();
            book.widgets.test_connected_sink = Some(Vec::new());
            book.project(make_split_proj(5, false), w, cx);
            assert!(
                book.widgets.failed_error("w_split").is_none(),
                "same-session reconnect after disconnect_session must retry exhausted widget"
            );
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_split".to_owned(), serde_json::json!(false))][..])
            );
        })
        .unwrap();
}

fn test_projection_session_state(
    revision: u64,
    saved_revision: u64,
) -> turbobook::protocol::SessionState {
    turbobook::protocol::SessionState {
        path: None,
        python: PathBuf::from("python3"),
        lifetime: Lifetime::Editor,
        revision,
        saved_revision,
        drafts: Vec::new(),
        editor_count: 1,
        active: None,
        pending: Vec::new(),
        pause: None,
        unknown_runs: Vec::new(),
        recovery_available: false,
        recovered_drafts: Vec::new(),
        backend: Default::default(),
        kernel_pid: None,
        kernel_rss_bytes: None,
        python_version: None,
        vars_generation: 0,
        stdin_prompt: None,
        drive: None,
        draft_generation: 0,
        kernel_generation: 0,
        drive_sync_in_flight: false,
        drive_sync_operation_id: None,
        last_drive_pull_outcome: None,
    }
}

#[gpui_kit::test]
fn destructive_drive_pull_blocks_run_and_subsequent_typing_drafts_until_completion(
    cx: &mut TestAppContext,
) {
    use turbobook::drive::{DriveSyncMeta, DriveSyncOutcome, DriveSyncState};

    cx.update(gpui_kit::init);
    let path = PathBuf::from("/tmp/pull-run-typing.tb");
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(Some(path.clone()), cx);
        book.test_connected_override = true;
        let mut snap = many_cells(2);
        snap.id = "sess-pull-run".into();
        snap.path = Some(path.clone());
        snap.cells[0].source = "x = 1".into();
        snap.cells[1].source = "y = 1".into();
        book.receive(snap, w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book.ensure_field("row-1", w, cx);
        book
    });
    cx.run_until_parked();

    // Edit both cells before confirming "Discard Edits and Pull", and wait for initial draft sync.
    window
        .update(cx, |book, w, cx| {
            book.fields["row-0"].input.update(cx, |i, cx| {
                i.set_value("discard_unchanged = 1", w, cx);
                cx.emit(InputEvent::Change);
            });
            book.fields["row-1"].input.update(cx, |i, cx| {
                i.set_value("edited_again = 1", w, cx);
                cx.emit(InputEvent::Change);
            });
        })
        .unwrap();
    cx.background_executor
        .advance_clock(Duration::from_millis(200));
    cx.run_until_parked();

    let (pull_id, pre_pull) = window
        .update(cx, |book, w, cx| {
            book.test_submitted_cells.clear();
            book.test_sent_drafts.clear();

            let (pull_id, pre_pull) = book
                .begin_pending_destructive_drive_pull(cx)
                .expect("start destructive pull");
            assert!(book.has_pending_destructive_pull());

            // 1. Clicking Run on the active unchanged confirmed-discard draft MUST NOT publish
            //    or submit any cell, and Run All/Above/Below + keyboard Run must also be blocked!
            book.run_cell("row-0", w, cx);
            book.run_range(RunScope::All, None, w, cx);
            book.run_range(RunScope::Below, Some("row-0".into()), w, cx);
            book.run_selected(Destination::Stay, w, cx);
            assert!(
                book.test_submitted_cells.is_empty(),
                "Run during active destructive Drive pull must send ZERO cell publications"
            );
            assert!(
                book.test_sent_drafts.is_empty(),
                "Run during active destructive Drive pull must send ZERO draft RPCs"
            );
            assert!(
                book.message
                    .as_deref()
                    .is_some_and(|m| m.contains("Google Drive pull")),
                "unexpected status: {:?}",
                book.message
            );

            // 2. Navigate locally to row-1 and type another character during the delayed pull ->
            //    changes field edit_generation, stays locally in editor, yet MUST NOT transmit
            //    any Draft RPC or publish when navigating or after >160ms debounce!
            book.enter("row-1", true, w, cx);
            assert_eq!(book.active, "row-1");
            assert!(book.test_submitted_cells.is_empty());
            book.fields["row-1"].input.update(cx, |i, cx| {
                i.set_value("edited_again = 123", w, cx);
                cx.emit(InputEvent::Change);
            });
            book.note_draft(w, cx);
            book.run_cell("row-1", w, cx);
            assert!(book.test_submitted_cells.is_empty());
            assert!(book.test_sent_drafts.is_empty());
            (pull_id, pre_pull)
        })
        .unwrap();

    // Advance well past the 160ms draft debounce timer while pull is STILL in flight ->
    // ZERO cell publications and ZERO draft RPCs!
    cx.background_executor
        .advance_clock(Duration::from_millis(300));
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            assert!(
                book.test_submitted_cells.is_empty(),
                "zero cell publications allowed while destructive pull is active"
            );
            assert!(
                book.test_sent_drafts.is_empty(),
                "typing another char + waiting >160ms during destructive pull must send ZERO draft RPCs"
            );
            assert_eq!(
                book.fields["row-1"].input.read(cx).value(),
                "edited_again = 123",
                "subsequent edit must remain locally in the editor"
            );

            // 3. Matching pull completes -> unchanged row-0 is discarded to pulled source,
            //    post-confirm edited row-1 is preserved locally, and draft sync resumes!
            book.state.as_mut().unwrap().cells[0].revision = 2;
            book.state.as_mut().unwrap().cells[0].source = "remote_x = 99".into();
            book.state.as_mut().unwrap().cells[1].revision = 2;
            book.state.as_mut().unwrap().cells[1].source = "remote_y = 99".into();
            let op_id = book
                .drive_sync.active_destructive_pull()
                .as_ref()
                .unwrap()
                .operation_id
                .clone();
            book.drive_sync.set_last_observed_pull_outcome(Some((op_id, true, true)));
            let outcome = DriveSyncOutcome {
                action: "pulled".into(),
                conflict: false,
                local_path: path.clone(),
                drive: DriveSyncMeta {
                    file_id: "f-run-typing".into(),
                    name: "pull-run-typing.ipynb".into(),
                    web_view_link: None,
                    last_synced_at: None,
                    remote_modified_time: None,
                    head_revision_id: None,
                    state: DriveSyncState::Synced,
                    message: None,
                },
                remote: None,
            };
            book.finish_drive_sync_reply(
    crate::drive_ui::DriveSyncReplyContext {
        pull: true,
        discard_local: true,
        expected_session_id: Some("sess-pull-run"),
        sync_id: Some(pull_id),
        operation_id: None,
        pre_pull_drafts: &pre_pull,
    },
    Ok(Reply::DriveSynced(outcome)),
    w,
    cx,
);
            assert!(book.drive_sync.active_destructive_pull().is_none());
            assert_eq!(book.fields["row-0"].input.read(cx).value(), "remote_x = 99");
            assert_eq!(
                book.fields["row-1"].input.read(cx).value(),
                "edited_again = 123"
            );
            assert!(book.test_submitted_cells.is_empty());
        })
        .unwrap();

    // After matching pull completion, the debounce timer resumes and transmits the surviving draft!
    cx.background_executor
        .advance_clock(Duration::from_millis(250));
    cx.run_until_parked();
    window
        .update(cx, |book, _, _| {
            assert_eq!(
                book.test_sent_drafts.len(),
                1,
                "draft transmission must resume after matching pull completes"
            );
            assert_eq!(
                book.test_sent_drafts[0].as_ref().map(|d| d.source.as_str()),
                Some("edited_again = 123")
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn authoritative_kernel_generation_widget_lifecycle_across_rejected_restart_external_restart_and_worker_loss(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::{CellState, Output, Projection};

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(1);
        snap.id = "sess-kgen".into();
        book.receive_with_kernel_generation(snap, 1, w, cx);
        book
    });
    cx.run_until_parked();

    let make_proj = |seq: u64, active: Option<&str>| Projection {
        cursor: Cursor {
            session: "sess-kgen".into(),
            sequence: seq,
        },
        state: {
            let mut st = test_projection_session_state(1, 1);
            st.active = active.map(str::to_owned);
            st
        },
        cells: vec![CellState {
            id: "row-0".into(),
            kind: CellKind::Code,
            source: "w".into(),
            revision: 1,
            result_revision: Some(1),
            result_actor: None,
            previous_session: false,
            exec_count: None,
            exec_ms: None,
            collapsed: false,
            output_collapsed: false,
            sql_connection: None,
            sql_into: None,
            cell_view: None,
            outputs: OutputRange {
                owner: OutputOwner::Cell {
                    id: "row-0".into(),
                    generation: 1,
                },
                count: 1,
            },
        }],
        runs: Vec::new(),
    };

    let register_widget = |book: &mut Notebook, w: &mut Window, cx: &mut Context<Notebook>| {
        let mut data = std::collections::BTreeMap::new();
        data.insert(
            "application/vnd.turbobook.widget+json".to_owned(),
            serde_json::json!({
                "widget_id": "w_kgen",
                "kind": "slider",
                "label": "K",
                "value": 0,
                "min": 0,
                "max": 100,
                "step": 1
            })
            .to_string(),
        );
        let owner = OutputOwner::Cell {
            id: "row-0".into(),
            generation: 1,
        };
        prove_cell_run_in_current_kernel(book, "row-0", "run-kgen");
        let tok = Arc::new(());
        book.outputs.insert(
            owner.clone(),
            LoadedOutput {
                pending: Some(tok.clone()),
                requested: 1,
                ..Default::default()
            },
        );
        book.complete_output(
            &owner,
            &tok,
            Ok(vec![PresentedOutput::prepare(Output {
                kind: "display_data".into(),
                data,
                ..Default::default()
            })]),
            w,
            cx,
        );
    };

    window
        .update(cx, |book, w, cx| {
            register_widget(book, w, cx);
            assert_eq!(book.kernel_generation, Some(1));
            let initial_client_id = book.widget_client_id.clone();

            // Queue a pending widget retry (1 failed attempt -> waiting in pending_updates).
            book.test_connected_override = true;
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets
                .test_next_dispatch_errors
                .push_back(anyhow::Error::new(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "transient error",
                )));
            book.send_widget_update("w_kgen".into(), serde_json::json!(42), w, cx);
            assert!(book.widgets.has_pending_update("w_kgen"));
            assert_eq!(book.widgets.test_dispatched_kernel_generations, vec![Some(1)]);

            // Scenario A: Client initiates Restart Kernel & Restart & Run All (server rejects or
            // hasn't accepted yet) -> MUST NOT prematurely reset widget_client_id or clear widgets!
            book.restart_kernel(None, w, cx);
            assert_eq!(
                book.widget_client_id, initial_client_id,
                "restart_kernel must NOT prematurely reset widget_client_id before server confirmation"
            );
            assert!(
                book.widgets.has_pending_update("w_kgen"),
                "restart_kernel must NOT prematurely clear pending widget updates before server confirmation"
            );
            assert!(book.widgets.has_widget_owner("w_kgen"));

            book.restart_and_run_all(w, cx);
            assert_eq!(
                book.widget_client_id, initial_client_id,
                "restart_and_run_all must NOT prematurely reset widget_client_id before server confirmation"
            );
            assert!(
                book.widgets.has_pending_update("w_kgen"),
                "restart_and_run_all must NOT prematurely clear pending widget updates"
            );

            // Scenario B: Another client restarts the kernel -> arrives as full Projection
            // snapshot with SAME session.id and NEW kernel_generation = 2 -> resets widgets,
            // widget_owners, and widget_client_id ONCE!
            book.apply_projection_with_kernel_generation(make_proj(2, None), 2, false, w, cx);
            let gen2_client_id = book.widget_client_id.clone();
            assert_eq!(book.kernel_generation, Some(2));
            assert_ne!(
                gen2_client_id, initial_client_id,
                "external kernel restart snapshot with new kernel_generation must reset widget_client_id"
            );
            assert!(!book.widgets.has_pending_update("w_kgen"));
            assert!(book.widgets.values_is_empty());
            assert!(!book.widgets.has_any_widget_owners());

            // Subsequent widget update uses the new kernel_generation (2) and new client_id!
            register_widget(book, w, cx);
            book.send_widget_update("w_kgen".into(), serde_json::json!(55), w, cx);
            assert_eq!(
                book.widgets.test_dispatched_kernel_generations.last().copied(),
                Some(Some(2))
            );
            assert_eq!(
                book.widgets.test_dispatched_requests.last().map(|r| r.2.as_str()),
                Some(gen2_client_id.as_str())
            );

            // Duplicate observation of the SAME kernel_generation = 2 (e.g. backend_switched
            // SessionChange arriving after Reply::Snapshot) MUST NOT double-reset widget_client_id!
            book.apply_change_with_kernel_generation(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-kgen".into(),
                        sequence: 3,
                    },
                    kind: "backend_switched".into(),
                    actor: None,
                    state: Some(test_projection_session_state(1, 1)),
                    cell: None,
                    run: None,
                    edit: None,
                },
                Some(2),
                w,
                cx,
            );
            assert_eq!(
                book.widget_client_id, gen2_client_id,
                "same kernel_generation must NOT double-reset widget_client_id"
            );
            assert!(book.widgets.has_widget_owner("w_kgen"));

            // Scenario C: Worker dies during an active run -> arrives as full Projection snapshot
            // with SAME session.id and NEW kernel_generation = 3 -> resets widgets, owners,
            // and widget_client_id ONCE!
            book.apply_projection_with_kernel_generation(
                make_proj(4, Some("run-active")),
                3,
                false,
                w,
                cx,
            );
            let gen3_client_id = book.widget_client_id.clone();
            assert_eq!(book.kernel_generation, Some(3));
            assert_ne!(
                gen3_client_id, gen2_client_id,
                "worker loss snapshot with new kernel_generation must reset widget_client_id"
            );
            assert!(book.widgets.values_is_empty());
            assert!(!book.widgets.has_any_widget_owners());

            // Scenario D: `SwitchBackend` reply arriving via `receive_with_kernel_generation`
            // with new generation = 4 resets widgets/owners/client_id ONCE, and a subsequent
            // `backend_switched` SessionChange with generation = 5 resets ONCE again!
            register_widget(book, w, cx);
            let mut switched_snap = book.state.clone().unwrap();
            switched_snap.event = 5;
            book.receive_with_kernel_generation(switched_snap, 4, w, cx);
            let gen4_client_id = book.widget_client_id.clone();
            assert_eq!(book.kernel_generation, Some(4));
            assert_ne!(gen4_client_id, gen3_client_id);
            assert!(!book.widgets.has_any_widget_owners());

            register_widget(book, w, cx);
            book.apply_change_with_kernel_generation(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-kgen".into(),
                        sequence: 6,
                    },
                    kind: "backend_switched".into(),
                    actor: None,
                    state: Some(test_projection_session_state(1, 1)),
                    cell: None,
                    run: None,
                    edit: None,
                },
                Some(5),
                w,
                cx,
            );
            assert_eq!(book.kernel_generation, Some(5));
            assert_ne!(book.widget_client_id, gen4_client_id);
            assert!(!book.widgets.has_any_widget_owners());
        })
        .unwrap();
}

#[gpui_kit::test]
fn export_ipynb_and_html_marks_uncommitted_edits_with_existing_results_as_stale(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::{Actor, Output};

    cx.update(gpui_kit::init);
    let dir = tempfile::tempdir().unwrap();
    let ipynb_path = dir.path().join("edited.ipynb");
    let html_path = dir.path().join("edited.html");

    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(4);
        let actor = Actor {
            id: "mac-1".into(),
            kind: ActorKind::Mac,
        };
        // Cell 0: ran `print(1)` at rev 2, then user edits editor to `print(2)` without publishing!
        snap.cells[0].source = "print(1)".into();
        snap.cells[0].revision = 2;
        snap.cells[0].result_revision = Some(2);
        snap.cells[0].result_actor = Some(actor.clone());
        snap.cells[0].outputs = vec![Output {
            kind: "stream".into(),
            name: Some("stdout".into()),
            text: Some("1\n".into()),
            ..Default::default()
        }];
        // Cell 1: unmodified clean cell at rev 2 with fresh output (MUST NOT be marked stale!).
        snap.cells[1].source = "print('fresh')".into();
        snap.cells[1].revision = 2;
        snap.cells[1].result_revision = Some(2);
        snap.cells[1].result_actor = Some(actor.clone());
        snap.cells[1].outputs = vec![Output {
            kind: "stream".into(),
            name: Some("stdout".into()),
            text: Some("fresh\n".into()),
            ..Default::default()
        }];
        // Cell 2: u64::MAX revision boundary edited locally without publishing!
        snap.cells[2].source = "print('max1')".into();
        snap.cells[2].revision = u64::MAX;
        snap.cells[2].result_revision = Some(u64::MAX);
        snap.cells[2].result_actor = Some(actor);
        snap.cells[2].outputs = vec![Output {
            kind: "stream".into(),
            name: Some("stdout".into()),
            text: Some("max1\n".into()),
            ..Default::default()
        }];
        // Cell 3: imported cell with outputs and NO `result_actor` / `result_revision`,
        // edited locally without publishing!
        snap.cells[3].source = "print('imported1')".into();
        snap.cells[3].revision = 1;
        snap.cells[3].result_revision = None;
        snap.cells[3].result_actor = None;
        snap.cells[3].outputs = vec![Output {
            kind: "stream".into(),
            name: Some("stdout".into()),
            text: Some("imported1\n".into()),
            ..Default::default()
        }];
        book.receive(snap, w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book.ensure_field("row-1", w, cx);
        book.ensure_field("row-2", w, cx);
        book.ensure_field("row-3", w, cx);
        book
    });
    cx.run_until_parked();

    // Edit row-0, row-2, and row-3 locally without publishing; leave row-1 untouched.
    let (ipynb_spec, html_spec) = window
        .update(cx, |book, w, cx| {
            book.fields["row-0"]
                .input
                .update(cx, |i, cx| i.set_value("print(2)", w, cx));
            book.fields["row-2"]
                .input
                .update(cx, |i, cx| i.set_value("print('max2')", w, cx));
            book.fields["row-3"]
                .input
                .update(cx, |i, cx| i.set_value("print('imported2')", w, cx));
            (
                book.collect_export_spec("Edited", cx),
                book.collect_export_spec("Edited", cx),
            )
        })
        .unwrap();

    // Verify imported cell without `result_actor` records `result_revision = Some(0)` & distinct
    // `source_revision = 2` without fabricating a result_actor!
    assert_eq!(ipynb_spec.cells[3].stored.source_revision(), 2);
    assert_eq!(ipynb_spec.cells[3].stored.result_revision(), Some(0));
    assert!(ipynb_spec.cells[3].stored.result_actor().is_none());

    write_export_file(&ipynb_path, ExportFormat::Ipynb, ipynb_spec).unwrap();
    write_export_file(&html_path, ExportFormat::Html, html_spec).unwrap();

    // 1. Reopen exported .ipynb via `turbobook::storage::read_notebook` (`ipynb::parse_ipynb`)
    //    and verify staleness metadata!
    let (reopened, _) = turbobook::storage::read_notebook(&ipynb_path).unwrap();
    assert_eq!(reopened.cells.len(), 4);

    // Cell 0: newly edited source `print(2)` with old output `1\n`, bumped source_revision=3 != result_revision=2!
    assert_eq!(reopened.cells[0].source, "print(2)");
    assert_eq!(reopened.cells[0].source_revision(), 3);
    assert_eq!(reopened.cells[0].result_revision(), Some(2));
    assert_ne!(
        reopened.cells[0].result_revision(),
        Some(reopened.cells[0].source_revision()),
        "reopened edited cell must detect stale output (result_revision != source_revision)"
    );
    assert_eq!(reopened.cells[0].outputs[0].text.as_deref(), Some("1\n"));

    // Cell 1: unmodified clean cell keeps matching source_revision == result_revision == 2!
    assert_eq!(reopened.cells[1].source, "print('fresh')");
    assert_eq!(reopened.cells[1].source_revision(), 2);
    assert_eq!(reopened.cells[1].result_revision(), Some(2));

    // Cell 2: u64::MAX boundary preserves original result_revision == Some(u64::MAX) untouched
    // and picks a distinct nonzero source_revision (u64::MAX - 1)!
    assert_eq!(reopened.cells[2].source, "print('max2')");
    assert_eq!(reopened.cells[2].source_revision(), u64::MAX - 1);
    assert_eq!(reopened.cells[2].result_revision(), Some(u64::MAX));
    assert_ne!(
        reopened.cells[2].result_revision(),
        Some(reopened.cells[2].source_revision())
    );

    // Cell 3: imported cell without result_actor retains source_revision == 2 and result_revision == Some(0).
    assert_eq!(reopened.cells[3].source, "print('imported2')");
    assert_eq!(reopened.cells[3].source_revision(), 2);
    assert!(reopened.cells[3].result_actor().is_none());
    assert_eq!(reopened.cells[3].result_revision(), Some(0));

    // 2. Verify HTML export renders stale-output warnings ONLY for the 3 edited cells, NOT the fresh cell!
    let html = std::fs::read_to_string(&html_path).unwrap();
    assert!(html.contains("print(2)"));
    assert!(html.contains("print(&#39;fresh&#39;)"));
    assert!(html.contains("print(&#39;max2&#39;)"));
    assert!(html.contains("print(&#39;imported2&#39;)"));
    assert_eq!(
        html.matches("class=\"stale-warning\"").count(),
        3,
        "expected stale-output warning banner for exactly the 3 edited cells (row-0, row-2, row-3), got HTML:\n{html}"
    );
}

#[gpui_kit::test]
fn automatic_reconnect_full_snapshot_retries_surviving_exhausted_widget_once(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::{CellState, Output, Projection};

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(2);
        snap.id = "sess-reconn".into();
        book.receive_with_kernel_generation(snap, 0, w, cx);
        book
    });
    cx.run_until_parked();

    let make_split_proj = |seq: u64, keep_second: bool| {
        let mut cells = vec![CellState {
            id: "row-0".into(),
            kind: CellKind::Code,
            source: "w_survive".into(),
            revision: 2,
            result_revision: Some(1),
            result_actor: None,
            previous_session: false,
            exec_count: None,
            exec_ms: None,
            collapsed: false,
            output_collapsed: false,
            sql_connection: None,
            sql_into: None,
            cell_view: None,
            outputs: OutputRange {
                owner: OutputOwner::Cell {
                    id: "row-0".into(),
                    generation: 2,
                },
                count: 1,
            },
        }];
        if keep_second {
            cells.push(CellState {
                id: "row-1".into(),
                kind: CellKind::Code,
                source: "w_deleted".into(),
                revision: 1,
                result_revision: Some(1),
                result_actor: None,
                previous_session: false,
                exec_count: None,
                exec_ms: None,
                collapsed: false,
                output_collapsed: false,
                sql_connection: None,
                sql_into: None,
                cell_view: None,
                outputs: OutputRange {
                    owner: OutputOwner::Cell {
                        id: "row-1".into(),
                        generation: 1,
                    },
                    count: 1,
                },
            });
        }
        Projection {
            cursor: Cursor {
                session: "sess-reconn".into(),
                sequence: seq,
            },
            state: test_projection_session_state(2, 1),
            cells,
            runs: vec![completed_cell_run_state("run-survive", "row-0", 1, Some(0))],
        }
    };

    window
        .update(cx, |book, w, cx| {
            for (cell_id, widget_id) in [("row-0", "w_survive"), ("row-1", "w_deleted")] {
                prove_cell_run_in_current_kernel(book, cell_id, &format!("run-{widget_id}"));
                let mut data = std::collections::BTreeMap::new();
                data.insert(
                    "application/vnd.turbobook.widget+json".to_owned(),
                    serde_json::json!({
                        "widget_id": widget_id,
                        "kind": "checkbox",
                        "label": widget_id,
                        "value": false
                    })
                    .to_string(),
                );
                let owner = OutputOwner::Cell {
                    id: cell_id.into(),
                    generation: 1,
                };
                let tok = Arc::new(());
                book.outputs.insert(
                    owner.clone(),
                    LoadedOutput {
                        pending: Some(tok.clone()),
                        requested: 1,
                        ..Default::default()
                    },
                );
                book.complete_output(
                    &owner,
                    &tok,
                    Ok(vec![PresentedOutput::prepare(Output {
                        kind: "display_data".into(),
                        data,
                        ..Default::default()
                    })]),
                    w,
                    cx,
                );
            }

            // Exhaust all 3 attempts for both widgets.
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets.test_dispatched_requests.clear();
            for _ in 0..6 {
                book.widgets
                    .test_next_dispatch_errors
                    .push_back(anyhow::Error::new(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "disconnected",
                    )));
            }
            book.send_widget_update("w_survive".into(), serde_json::json!(true), w, cx);
            book.send_widget_update("w_deleted".into(), serde_json::json!(true), w, cx);
        })
        .unwrap();

    for step_ms in [260_u64, 520] {
        cx.background_executor
            .advance_clock(Duration::from_millis(step_ms));
        cx.run_until_parked();
    }

    window
        .update(cx, |book, w, cx| {
            assert_eq!(book.widgets.test_dispatched_requests.len(), 6);
            assert!(book.widgets.failed_error("w_survive").is_some());
            assert!(book.widgets.failed_error("w_deleted").is_some());
            book.widgets.test_next_dispatch_errors.clear();

            // 1. Ordinary mid-stream full snapshot (`reconnected == false`) MUST preserve
            //    exhausted state untouched without retrying!
            book.stream_frame(
                Ok(ReceivedFrame::new(StreamFrame::Projection(Box::new(
                    make_split_proj(2, true),
                )))),
                w,
                cx,
            );
            assert_eq!(
                book.widgets.test_dispatched_requests.len(),
                6,
                "ordinary reconnected==false snapshot must NOT retry exhausted widgets"
            );
            assert!(book.widgets.failed_error("w_survive").is_some());
            assert!(book.widgets.failed_error("w_deleted").is_some());

            // 2. Automatic subscription reconnect delivering a full snapshot (`reconnected == true`)
            //    after another client split/deleted row-1 (same session, same kernel_generation):
            //    MUST prune vanished w_deleted immediately, wait for changed row-0 gen 2 output
            //    to hydrate, and THEN trigger ONE retry pass for verified surviving w_survive!
            book.stream_frame(
                Ok(ReceivedFrame::reconnected(StreamFrame::Projection(
                    Box::new(make_split_proj(3, false)),
                ))),
                w,
                cx,
            );
            assert!(
                !book.widgets.has_widget_owner("w_deleted"),
                "vanished widget must be pruned before reconnect retry"
            );
            assert!(book.widgets.failed_error("w_deleted").is_none());
            assert_eq!(
                book.widgets.test_dispatched_requests.len(),
                6,
                "changed cell output generation must wait for hydration before retrying w_survive"
            );

            // Hydrate row-0 generation 2 confirming `w_survive` still exists -> retries ONCE!
            let owner0_gen2 = OutputOwner::Cell {
                id: "row-0".into(),
                generation: 2,
            };
            let tok_gen2 = Arc::new(());
            let mut data_gen2 = std::collections::BTreeMap::new();
            data_gen2.insert(
                "application/vnd.turbobook.widget+json".to_owned(),
                serde_json::json!({
                    "widget_id": "w_survive",
                    "kind": "checkbox",
                    "label": "w_survive",
                    "value": false
                })
                .to_string(),
            );
            book.outputs.insert(
                owner0_gen2.clone(),
                LoadedOutput {
                    pending: Some(tok_gen2.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &owner0_gen2,
                &tok_gen2,
                Ok(vec![PresentedOutput::prepare(Output {
                    kind: "display_data".into(),
                    data: data_gen2,
                    ..Default::default()
                })]),
                w,
                cx,
            );
            assert!(
                book.widgets.failed_error("w_survive").is_none(),
                "surviving exhausted widget must be retried once output hydration confirms it exists"
            );
            assert_eq!(book.widgets.test_dispatched_requests.len(), 7);
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_survive".to_owned(), serde_json::json!(true))][..])
            );

            // 3. Reconnect delivering a full snapshot with NEW kernel_generation (1) resets
            //    instead of retrying stale pre-restart exhausted widgets!
            book.widgets.test_connected_sink = Some(Vec::new());
            for _ in 0..3 {
                book.widgets
                    .test_next_dispatch_errors
                    .push_back(anyhow::Error::new(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "fail before kernel restart",
                    )));
            }
            book.send_widget_update("w_survive".into(), serde_json::json!(false), w, cx);
        })
        .unwrap();

    for step_ms in [260_u64, 520] {
        cx.background_executor
            .advance_clock(Duration::from_millis(step_ms));
        cx.run_until_parked();
    }

    window
        .update(cx, |book, w, cx| {
            assert!(book.widgets.failed_error("w_survive").is_some());
            book.widgets.test_next_dispatch_errors.clear();
            let before_count = book.widgets.test_dispatched_requests.len();
            book.apply_projection_with_kernel_generation(
                make_split_proj(4, false),
                1,
                true,
                w,
                cx,
            );
            assert_eq!(book.kernel_generation, Some(1));
            assert_eq!(
                book.widgets.test_dispatched_requests.len(),
                before_count,
                "reconnect snapshot with changed kernel_generation must reset instead of retrying stale widgets"
            );
            assert!(book.widgets.failed_error("w_survive").is_none());
            assert!(!book.widgets.has_any_widget_owners());
        })
        .unwrap();
}

#[gpui_kit::test]
fn destructive_drive_pull_blocks_keep_as_cell_and_collapse_controls_and_shortcuts(
    cx: &mut TestAppContext,
) {
    use gpui_kit::{base::Root, test::TestWindowExt as _};
    use turbobook::protocol::Outcome;

    cx.update(gpui_kit::init);
    let path = PathBuf::from("/tmp/pull-keep-collapse.tb");
    let book = cx.update(|cx| {
        cx.new(|cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            book.test_connected_override = true;
            book
        })
    });
    let window = cx.open_window(gpui_kit::size(px(1100.), px(700.)), |w, cx| {
        book.update(cx, |book, cx| {
            let mut snap = many_cells(2);
            snap.id = "sess-keep-collapse".into();
            snap.path = Some(path.clone());
            snap.cells[0].source = "print('hi')".into();
            snap.cells[0].result_revision = Some(1);
            book.cell_outputs.insert(
                "row-0".into(),
                OutputRange {
                    owner: OutputOwner::Cell {
                        id: "row-0".into(),
                        generation: 1,
                    },
                    count: 1,
                },
            );
            book.receive(snap, w, cx);
            let mut scratch_run = scratch("scratch-1");
            scratch_run.started = true;
            scratch_run.outcome = Some(Outcome::Succeeded);
            book.upsert_run(scratch_run, true);
            book.shell.pane_open = true;
            book.shell.tab = crate::appearance::PaneTab::Activity;
            book.shell.selected_run = Some("scratch-1".into());
            book.enter_now("row-0", false, false, w, cx);
            book.focus.focus(w, cx);
        });
        Root::new(book.clone(), w, cx)
    });
    cx.run_until_parked();

    let (pull_id, pre_pull) = cx
        .update_window(window.into(), |_, w, cx| {
            let (pull_id, pre_pull) = book.update(cx, |book, cx| {
                book.test_commands.clear();
                book.begin_pending_destructive_drive_pull(cx)
                    .expect("start destructive pull")
            });
            w.render_frame(cx);

            // 1. Activity -> Keep as Cell button is disabled AND direct dispatch is blocked!
            assert_eq!(
                w.find("keep").disabled(),
                Some(true),
                "Keep as Cell button must be disabled during active destructive Drive pull"
            );
            book.update(cx, |book, cx| {
                book.keep_run_as_cell("scratch-1".into(), w, cx);
                book.command(
                    Request::Keep {
                        id: "scratch-1".into(),
                    },
                    w,
                    cx,
                );
                assert!(
                    book.test_commands.is_empty(),
                    "Keep as Cell must send ZERO Request::Keep during active destructive Drive pull"
                );
                assert!(
                    book.message
                        .as_deref()
                        .is_some_and(|m| m.contains("Google Drive pull"))
                );
            });

            // 2. Rendered cell/output collapse buttons AND direct methods are disabled/blocked!
            w.click(
                (
                    gpui_kit::ElementId::from("toggle-cell-collapse"),
                    gpui_kit::SharedString::from("row-0"),
                ),
                cx,
            );
            w.click(
                (
                    gpui_kit::ElementId::from("toggle-output-collapse"),
                    gpui_kit::SharedString::from("row-0"),
                ),
                cx,
            );
            book.update(cx, |book, cx| {
                assert!(!book.is_cell_collapsed("row-0"));
                assert!(!book.is_output_collapsed("row-0"));
                book.toggle_cell_collapsed("row-0", cx);
                book.set_cell_collapsed("row-0", true, cx);
                book.toggle_output_collapsed("row-0", cx);
                assert!(!book.is_cell_collapsed("row-0"));
                assert!(!book.is_output_collapsed("row-0"));
                assert!(
                    book.test_commands.is_empty(),
                    "cell/output collapse must send ZERO Request::SetCellCollapsed during pull"
                );
            });

            // 3. Keyboard shortcuts (`zc`, `za`, `zo`, `o`) are blocked in command mode!
            book.update(cx, |book, cx| {
                book.focus.focus(w, cx);
                book.select_cell_command_mode("row-0", w, cx);
            });
            w.render_frame(cx);
            for keys in [
                &["z", "c"][..],
                &["z", "a"][..],
                &["z", "o"][..],
                &["o"][..],
            ] {
                for key in keys {
                    w.press(key, cx);
                }
            }
            book.update(cx, |book, _| {
                assert!(!book.is_cell_collapsed("row-0"));
                assert!(!book.is_output_collapsed("row-0"));
                assert!(
                    book.test_commands.is_empty(),
                    "collapse keyboard shortcuts (zc/za/zo/o) must send ZERO mutations during pull"
                );
            });

            (pull_id, pre_pull)
        })
        .unwrap();

    // 4. After pull finishes, Keep as Cell, collapse controls, and shortcuts resume working!
    cx.update_window(window.into(), |_, w, cx| {
        book.update(cx, |book, cx| {
            book.finish_drive_sync_reply(
                crate::drive_ui::DriveSyncReplyContext {
                    pull: true,
                    discard_local: true,
                    expected_session_id: Some("sess-keep-collapse"),
                    sync_id: Some(pull_id),
                    operation_id: None,
                    pre_pull_drafts: &pre_pull,
                },
                Err(turbobook::protocol::SessionRefusal {
                    cause: None,
                    code: "conflict".into(),
                    message: "pull finished".into(),
                }
                .into()),
                w,
                cx,
            );
            assert!(book.drive_sync.active_destructive_pull().is_none());

            book.keep_run_as_cell("scratch-1".into(), w, cx);
            book.toggle_cell_collapsed("row-0", cx);
            book.toggle_output_collapsed("row-0", cx);
            assert!(book.is_cell_collapsed("row-0"));
            assert!(book.is_output_collapsed("row-0"));
            assert_eq!(book.test_commands.len(), 3);
            assert!(matches!(&book.test_commands[0], Request::Keep { id } if id == "scratch-1"));
            assert!(matches!(
                &book.test_commands[1],
                Request::SetCellCollapsed {
                    id,
                    collapsed: Some(true),
                    output_collapsed: None
                } if id == "row-0"
            ));
            assert!(matches!(
                &book.test_commands[2],
                Request::SetCellCollapsed {
                    id,
                    collapsed: None,
                    output_collapsed: Some(true)
                } if id == "row-0"
            ));
        });
    })
    .unwrap();
}

#[gpui_kit::test]
fn older_same_session_projection_rejected_before_mutating_kernel_generation_or_widgets(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::{CellState, Output, Projection};

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(1);
        snap.id = "sess-order".into();
        snap.event = 11;
        snap.kernel_generation = 2;
        book.receive_with_kernel_generation(snap, 2, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            // Register a live gen-2 widget + run + cached output + pending value at event 11, gen 2.
            prove_cell_run_in_current_kernel(book, "row-0", "run-cell-gen2");
            let owner = OutputOwner::Cell {
                id: "row-0".into(),
                generation: 2,
            };
            book.cell_outputs.insert(
                "row-0".into(),
                OutputRange {
                    owner: owner.clone(),
                    count: 1,
                },
            );
            let tok = Arc::new(());
            let mut data = std::collections::BTreeMap::new();
            data.insert(
                "application/vnd.turbobook.widget+json".to_owned(),
                serde_json::json!({
                    "widget_id": "w_gen2",
                    "kind": "checkbox",
                    "label": "Gen2",
                    "value": false
                })
                .to_string(),
            );
            book.outputs.insert(
                owner.clone(),
                LoadedOutput {
                    pending: Some(tok.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &owner,
                &tok,
                Ok(vec![PresentedOutput::prepare(Output {
                    kind: "display_data".into(),
                    data,
                    ..Default::default()
                })]),
                w,
                cx,
            );
            book.upsert_run_with_kernel_generation(scratch("run-gen2"), false, Some(2));
            book.send_widget_update("w_gen2".into(), serde_json::json!(true), w, cx);
            let client_id_before = book.widget_client_id.clone();
            assert_eq!(book.kernel_generation, Some(2));
            assert!(book.widgets.has_widget_owner("w_gen2"));
            assert!(book.widgets.has_pending_update("w_gen2"));
            assert!(book.runs.contains_key("run-gen2"));

            // Deliver queued older full Projection at event 10, gen 1 -> MUST be rejected at the
            // very top BEFORE mutating kernel_generation, widgets, widget_owners, runs, or outputs!
            let stale_proj = Projection {
                cursor: Cursor {
                    session: "sess-order".into(),
                    sequence: 10,
                },
                state: test_projection_session_state(1, 1),
                cells: vec![CellState {
                    id: "row-0".into(),
                    kind: CellKind::Code,
                    source: "old".into(),
                    revision: 1,
                    result_revision: None,
                    result_actor: None,
                    previous_session: false,
                    exec_count: None,
                    exec_ms: None,
                    collapsed: false,
                    output_collapsed: false,
                    sql_connection: None,
                    sql_into: None,
                    cell_view: None,
                    outputs: OutputRange {
                        owner: OutputOwner::Cell {
                            id: "row-0".into(),
                            generation: 1,
                        },
                        count: 0,
                    },
                }],
                runs: Vec::new(),
            };
            book.apply_projection_with_kernel_generation(stale_proj, 1, false, w, cx);

            assert_eq!(book.state.as_ref().unwrap().event, 11);
            assert_eq!(
                book.kernel_generation,
                Some(2),
                "stale older same-session projection must NOT mutate kernel_generation"
            );
            assert_eq!(
                book.widget_client_id, client_id_before,
                "stale older same-session projection must NOT reset widget_client_id"
            );
            assert!(
                book.widgets.has_widget_owner("w_gen2"),
                "stale older same-session projection must NOT clear widget_owners"
            );
            assert!(
                book.widgets.has_pending_update("w_gen2"),
                "stale older same-session projection must NOT clear pending widget updates"
            );
            assert_eq!(book.widgets.value("w_gen2"), Some(&serde_json::json!(true)));
            assert!(book.runs.contains_key("run-gen2"));
            assert!(book.outputs.contains_key(&owner));
        })
        .unwrap();
}

#[gpui_kit::test]
fn pre_restart_widget_renders_statically_and_never_mutates_new_generation_widget(
    cx: &mut TestAppContext,
) {
    use gpui_kit::{base::Root, test::TestWindowExt as _};
    use turbobook::protocol::{Actor, Outcome, Output};

    cx.update(gpui_kit::init);
    let actor = Actor {
        id: "mac-1".into(),
        kind: ActorKind::Mac,
    };
    let checkbox_output = |label: &str| {
        let mut data = std::collections::BTreeMap::new();
        data.insert("text/plain".to_owned(), format!("Checkbox({label}, False)"));
        data.insert(
            "application/vnd.turbobook.widget+json".to_owned(),
            serde_json::json!({
                "widget_id": "w_1",
                "kind": "checkbox",
                "label": label,
                "value": false
            })
            .to_string(),
        );
        Output {
            kind: "display_data".into(),
            text: Some(format!("Checkbox({label}, False)")),
            data,
            ..Default::default()
        }
    };

    let book = cx.update(|cx| cx.new(|cx| Notebook::unconnected(None, cx)));
    let window = cx.open_window(gpui_kit::size(px(940.), px(700.)), |w, cx| {
        book.update(cx, |book, cx| {
            let mut snap = many_cells(2);
            snap.id = "sess-kgen-widgets".into();
            snap.kernel_generation = 0;
            snap.cells[0].source = "a = _tb.checkbox('A')".into();
            snap.cells[0].revision = 1;
            snap.cells[0].result_revision = Some(1);
            snap.cells[0].result_actor = Some(actor.clone());
            snap.cells[1].source = "b = _tb.checkbox('B')".into();
            snap.cells[1].revision = 1;
            book.receive_with_kernel_generation(snap, 0, w, cx);
            book.enter_now("row-0", false, false, w, cx);
        });
        Root::new(book.clone(), w, cx)
    });
    cx.run_until_parked();

    cx.update_window(window.into(), |_, w, cx| {
        // 1. Run `a = _tb.checkbox("A")` in kernel generation 0 -> widget w_1 registered for gen 0.
        book.update(cx, |book, cx| {
            let run_a_owner = OutputOwner::Run { id: "run-a".into() };
            let cell_a_owner = OutputOwner::Cell {
                id: "row-0".into(),
                generation: 1,
            };
            book.upsert_run_with_kernel_generation(
                RunState {
                    id: "run-a".into(),
                    cell: Some("row-0".into()),
                    revision: Some(1),
                    source: "a = _tb.checkbox('A')".into(),
                    actor: actor.clone(),
                    started: true,
                    outcome: Some(Outcome::Succeeded),
                    outputs: OutputRange {
                        owner: run_a_owner.clone(),
                        count: 1,
                    },
                    duration_ms: Some(10),
                    kernel_generation: Some(0),
                },
                false,
                Some(0),
            );
            book.cell_outputs.insert(
                "row-0".into(),
                OutputRange {
                    owner: cell_a_owner.clone(),
                    count: 1,
                },
            );
            assert_eq!(
                book.output_owner_interactive_generation(&run_a_owner),
                Some(Some(0))
            );
            assert_eq!(
                book.output_owner_interactive_generation(&cell_a_owner),
                Some(Some(0))
            );
            for owner in [&run_a_owner, &cell_a_owner] {
                let tok = Arc::new(());
                book.outputs.insert(
                    owner.clone(),
                    LoadedOutput {
                        pending: Some(tok.clone()),
                        requested: 1,
                        ..Default::default()
                    },
                );
                book.complete_output(
                    owner,
                    &tok,
                    Ok(vec![PresentedOutput::prepare(checkbox_output("A"))]),
                    w,
                    cx,
                );
            }
            assert_eq!(book.widgets.widget_generation("w_1"), Some(Some(0)));

            // 2. Restart kernel WITHOUT clearing outputs -> kernel_generation advances 0 -> 1!
            book.apply_change_with_kernel_generation(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-kgen-widgets".into(),
                        sequence: 2,
                    },
                    kind: "kernel_restarted".into(),
                    actor: None,
                    state: None,
                    cell: None,
                    run: None,
                    edit: None,
                },
                Some(1),
                w,
                cx,
            );
            assert_eq!(book.kernel_generation, Some(1));
            assert!(book.widgets.values_is_empty());
            assert!(!book.widgets.has_any_widget_owners());
            assert_eq!(
                book.output_owner_interactive_generation(&run_a_owner),
                None,
                "pre-restart Run output from gen 0 must NOT be interactive at gen 1"
            );
            assert_eq!(
                book.output_owner_interactive_generation(&cell_a_owner),
                None,
                "pre-restart Cell output from gen 0 must NOT be interactive at gen 1"
            );

            // Re-hydrating Cell A after restart MUST downgrade statically and NOT register in WidgetHost!
            let tok_re = Arc::new(());
            book.outputs.insert(
                cell_a_owner.clone(),
                LoadedOutput {
                    pending: Some(tok_re.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &cell_a_owner,
                &tok_re,
                Ok(vec![PresentedOutput::prepare(checkbox_output("A"))]),
                w,
                cx,
            );
            assert!(
                !book.widgets.has_widget_owner("w_1"),
                "re-hydrating pre-restart widget output must NEVER register it in widget_owners"
            );
            assert!(book.widgets.widget_generation("w_1").is_none());

            // 3. Run `b = _tb.checkbox("B")` in kernel generation 1 (reusing widget_id "w_1"!)
            book.state.as_mut().unwrap().cells[1].result_revision = Some(1);
            book.state.as_mut().unwrap().cells[1].result_actor = Some(actor.clone());
            let run_b_owner = OutputOwner::Run { id: "run-b".into() };
            let cell_b_owner = OutputOwner::Cell {
                id: "row-1".into(),
                generation: 1,
            };
            book.upsert_run_with_kernel_generation(
                RunState {
                    id: "run-b".into(),
                    cell: Some("row-1".into()),
                    revision: Some(1),
                    source: "b = _tb.checkbox('B')".into(),
                    actor: actor.clone(),
                    started: true,
                    outcome: Some(Outcome::Succeeded),
                    outputs: OutputRange {
                        owner: run_b_owner.clone(),
                        count: 1,
                    },
                    duration_ms: Some(10),
                    kernel_generation: Some(1),
                },
                false,
                Some(1),
            );
            book.cell_outputs.insert(
                "row-1".into(),
                OutputRange {
                    owner: cell_b_owner.clone(),
                    count: 1,
                },
            );
            assert_eq!(
                book.output_owner_interactive_generation(&run_b_owner),
                Some(Some(1))
            );
            let tok_b = Arc::new(());
            book.outputs.insert(
                run_b_owner.clone(),
                LoadedOutput {
                    pending: Some(tok_b.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &run_b_owner,
                &tok_b,
                Ok(vec![PresentedOutput::prepare(checkbox_output("B"))]),
                w,
                cx,
            );
            assert_eq!(book.widgets.widget_generation("w_1"), Some(Some(1)));
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets.test_dispatched_requests.clear();
            book.widgets.test_dispatched_kernel_generations.clear();
        });

        // 4. Render BOTH Cell A and Cell B -> ONLY B is an interactive Checkbox; A is static!
        w.render_frame(cx);
        let cb_id = (
            gpui_kit::ElementId::from("widget-checkbox"),
            gpui_kit::SharedString::from("w_1"),
        );
        let cb = w.find(cb_id.clone());
        assert_eq!(cb.role(), Some(gpui_kit::Role::CheckBox));
        assert_eq!(
            cb.label(),
            Some("B"),
            "retained pre-restart checkbox A must render statically so only current-gen checkbox B is interactive"
        );

        // 5. Triggering an update bound to pre-restart generation 0 MUST produce ZERO updates for B!
        book.update(cx, |book, cx| {
            book.send_widget_update_for_generation(
                "w_1".into(),
                serde_json::json!(true),
                Some(0),
                w,
                cx,
            );
            book.schedule_widget_update_for_generation(
                "w_1".into(),
                serde_json::json!(true),
                Some(0),
                w,
                cx,
            );
            assert!(
                book.widgets.test_dispatched_requests.is_empty(),
                "pre-restart gen-0 widget trigger must dispatch ZERO updates for gen-1 widget B"
            );
            assert!(!book.widgets.value("w_1").is_some());

            // Clicking/triggering current-gen B sends producing generation Some(1)!
            book.send_widget_update_for_generation(
                "w_1".into(),
                serde_json::json!(true),
                Some(1),
                w,
                cx,
            );
            assert_eq!(book.widgets.test_dispatched_requests.len(), 1);
            assert_eq!(
                book.widgets.test_dispatched_kernel_generations,
                vec![Some(1)]
            );
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_1".to_owned(), serde_json::json!(true))][..])
            );

            // 6. previous_session == true cell output is ALWAYS static (non-interactive)!
            book.state.as_mut().unwrap().cells[1].previous_session = true;
            assert_eq!(
                book.output_owner_interactive_generation(&OutputOwner::Cell {
                    id: "row-1".into(),
                    generation: 1
                }),
                None
            );
            assert!(matches!(
                PresentedOutput::prepare_saved(checkbox_output("A")),
                PresentedOutput::Text(_)
            ));
        });
    })
    .unwrap();
}

#[gpui_kit::test]
fn sql_into_editor_preserves_input_and_blocks_start_during_destructive_drive_pull(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let path = PathBuf::from("/tmp/sql-into-pull.tb");
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(Some(path.clone()), cx);
        book.test_connected_override = true;
        let mut snap = many_cells(1);
        snap.id = "sess-sql-pull".into();
        snap.path = Some(path.clone());
        snap.cells[0].kind = CellKind::Sql;
        snap.cells[0].source = "SELECT 1".into();
        snap.cells[0].revision = 2;
        book.receive(snap, w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            // Open `→ var` inline editor and type "my_df".
            book.start_edit_sql_into("row-0", None, w, cx);
            let edit_input = book.sql_into_edit.as_ref().unwrap().input.clone();
            edit_input.update(cx, |input, cx| input.set_value("my_df", w, cx));

            // Destructive Drive pull starts while the `→ var` editor is active.
            let (pull_id, pre_pull) = book
                .begin_pending_destructive_drive_pull(cx)
                .expect("start destructive pull");
            book.test_commands.clear();

            // Pressing Enter / Blur (`commit_sql_into` & `plan_commit_sql_into`) during pull
            // MUST preserve the active editor and typed value AND send ZERO SetSqlMeta RPCs!
            assert!(book.plan_commit_sql_into("row-0", cx).is_none());
            book.commit_sql_into("row-0", w, cx);
            assert!(
                book.sql_into_edit.is_some(),
                "commit_sql_into during destructive Drive pull must NOT consume or drop the active editor"
            );
            assert_eq!(
                book.sql_into_edit
                    .as_ref()
                    .unwrap()
                    .input
                    .read(cx)
                    .value()
                    .as_ref(),
                "my_df",
                "user's typed SQL target variable must remain preserved during Drive pull"
            );
            assert!(
                book.test_commands.is_empty(),
                "zero SetSqlMeta requests may be dispatched during destructive Drive pull"
            );
            assert!(
                book.message
                    .as_deref()
                    .is_some_and(|m| m.contains("Google Drive pull"))
            );

            // Starting a new `→ var` edit while pull is active is also blocked!
            book.cancel_sql_into(cx);
            assert!(book.sql_into_edit.is_none());
            book.start_edit_sql_into("row-0", None, w, cx);
            assert!(
                book.sql_into_edit.is_none(),
                "start_edit_sql_into must be blocked while destructive Drive pull is active"
            );

            // Once pull completes, editing and committing `→ var` succeeds cleanly!
            book.finish_drive_sync_reply(
    crate::drive_ui::DriveSyncReplyContext {
        pull: true,
        discard_local: true,
        expected_session_id: Some("sess-sql-pull"),
        sync_id: Some(pull_id),
        operation_id: None,
        pre_pull_drafts: &pre_pull,
    },
    Err(turbobook::protocol::SessionRefusal {
                    cause: None,
                    code: "conflict".into(),
                    message: "pull finished".into(),
                }
                .into()),
    w,
    cx,
);
            book.start_edit_sql_into("row-0", None, w, cx);
            let input2 = book.sql_into_edit.as_ref().unwrap().input.clone();
            input2.update(cx, |input, cx| input.set_value("my_df", w, cx));
            book.commit_sql_into("row-0", w, cx);
            assert!(book.sql_into_edit.is_none());
            assert_eq!(book.test_commands.len(), 1);
            assert!(matches!(
                &book.test_commands[0],
                Request::SetSqlMeta {
                    id,
                    into: Some(var),
                    ..
                } if id == "row-0" && var == "my_df"
            ));
        })
        .unwrap();
}

#[gpui_kit::test]
fn reconnect_full_snapshot_does_not_retry_widget_replaced_with_plain_text(cx: &mut TestAppContext) {
    use turbobook::protocol::{CellState, Output, Projection};

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(2);
        snap.id = "sess-plain".into();
        book.receive_with_kernel_generation(snap, 0, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            // Register w_replaced on row-0 (gen 1) and w_unchanged on row-1 (gen 1).
            for (cell_id, widget_id) in [("row-0", "w_replaced"), ("row-1", "w_unchanged")] {
                prove_cell_run_in_current_kernel(book, cell_id, &format!("run-{widget_id}"));
                let mut data = std::collections::BTreeMap::new();
                data.insert(
                    "application/vnd.turbobook.widget+json".to_owned(),
                    serde_json::json!({
                        "widget_id": widget_id,
                        "kind": "checkbox",
                        "label": widget_id,
                        "value": false
                    })
                    .to_string(),
                );
                let owner = OutputOwner::Cell {
                    id: cell_id.into(),
                    generation: 1,
                };
                let tok = Arc::new(());
                book.outputs.insert(
                    owner.clone(),
                    LoadedOutput {
                        pending: Some(tok.clone()),
                        requested: 1,
                        ..Default::default()
                    },
                );
                book.complete_output(
                    &owner,
                    &tok,
                    Ok(vec![PresentedOutput::prepare(Output {
                        kind: "display_data".into(),
                        data,
                        ..Default::default()
                    })]),
                    w,
                    cx,
                );
            }

            // Exhaust both widgets with transport failures, then disconnect.
            book.widgets.test_connected_sink = Some(Vec::new());
            for _ in 0..6 {
                book.widgets
                    .test_next_dispatch_errors
                    .push_back(anyhow::Error::new(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "disconnected",
                    )));
            }
            book.send_widget_update("w_replaced".into(), serde_json::json!(true), w, cx);
            book.send_widget_update("w_unchanged".into(), serde_json::json!(true), w, cx);
        })
        .unwrap();

    for step_ms in [260_u64, 520] {
        cx.background_executor
            .advance_clock(Duration::from_millis(step_ms));
        cx.run_until_parked();
    }

    window
        .update(cx, |book, w, cx| {
            assert!(book.widgets.failed_error("w_replaced").is_some());
            assert!(book.widgets.failed_error("w_unchanged").is_some());
            book.widgets.test_next_dispatch_errors.clear();
            book.widgets.test_dispatched_requests.clear();
            book.widgets.test_connected_sink = Some(Vec::new());

            // Another client replaced row-0's widget output with plain text (generation 1 -> 2,
            // count 1) while leaving row-1 untouched (generation 1, count 1)!
            let proj = Projection {
                cursor: Cursor {
                    session: "sess-plain".into(),
                    sequence: 3,
                },
                state: test_projection_session_state(2, 1),
                cells: vec![
                    CellState {
                        id: "row-0".into(),
                        kind: CellKind::Code,
                        source: "print('plain text')".into(),
                        revision: 2,
                        result_revision: Some(2),
                        result_actor: None,
                        previous_session: false,
                        exec_count: None,
                        exec_ms: None,
                        collapsed: false,
                        output_collapsed: false,
                        sql_connection: None,
                        sql_into: None,
                        cell_view: None,
                        outputs: OutputRange {
                            owner: OutputOwner::Cell {
                                id: "row-0".into(),
                                generation: 2,
                            },
                            count: 1,
                        },
                    },
                    CellState {
                        id: "row-1".into(),
                        kind: CellKind::Code,
                        source: "w_unchanged".into(),
                        revision: 1,
                        result_revision: Some(1),
                        result_actor: None,
                        previous_session: false,
                        exec_count: None,
                        exec_ms: None,
                        collapsed: false,
                        output_collapsed: false,
                        sql_connection: None,
                        sql_into: None,
                        cell_view: None,
                        outputs: OutputRange {
                            owner: OutputOwner::Cell {
                                id: "row-1".into(),
                                generation: 1,
                            },
                            count: 1,
                        },
                    },
                ],
                runs: Vec::new(),
            };
            book.stream_frame(
                Ok(ReceivedFrame::reconnected(StreamFrame::Projection(
                    Box::new(proj),
                ))),
                w,
                cx,
            );

            // Unchanged row-1 retries immediately once; changed row-0 MUST NOT retry yet!
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_unchanged".to_owned(), serde_json::json!(true))][..]),
                "only unchanged widget may retry before changed row-0 finishes hydrating"
            );
            assert_eq!(book.widgets.test_dispatched_requests.len(), 1);

            // Hydrate row-0 gen 2 with plain text -> w_replaced MUST be pruned with ZERO retries!
            let owner0_gen2 = OutputOwner::Cell {
                id: "row-0".into(),
                generation: 2,
            };
            let tok = Arc::new(());
            book.outputs.insert(
                owner0_gen2.clone(),
                LoadedOutput {
                    pending: Some(tok.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &owner0_gen2,
                &tok,
                Ok(vec![PresentedOutput::prepare(Output {
                    kind: "stream".into(),
                    name: Some("stdout".into()),
                    text: Some("plain text\n".into()),
                    ..Default::default()
                })]),
                w,
                cx,
            );

            assert!(
                !book.widgets.has_widget_owner("w_replaced"),
                "widget replaced by plain text must be pruned after hydration"
            );
            assert!(book.widgets.failed_error("w_replaced").is_none());
            assert!(!book.widgets.has_pending_update("w_replaced"));
            assert_eq!(
                book.widgets.test_dispatched_requests.len(),
                1,
                "widget replaced by plain text must NEVER be retried on reconnect"
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn resumed_stream_defers_widget_retry_until_missed_changes_and_prunes_replaced_widget(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::{CellState, Output};

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(2);
        snap.id = "sess-resumed".into();
        snap.event = 5;
        book.receive_with_kernel_generation(snap, 0, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            // Register w_replaced on row-0 (gen 1) and w_survive on row-1 (gen 1).
            for (cell_id, widget_id) in [("row-0", "w_replaced"), ("row-1", "w_survive")] {
                prove_cell_run_in_current_kernel(book, cell_id, &format!("run-{widget_id}"));
                let owner = OutputOwner::Cell {
                    id: cell_id.into(),
                    generation: 1,
                };
                book.cell_outputs.insert(
                    cell_id.into(),
                    OutputRange {
                        owner: owner.clone(),
                        count: 1,
                    },
                );
                let mut data = std::collections::BTreeMap::new();
                data.insert(
                    "application/vnd.turbobook.widget+json".to_owned(),
                    serde_json::json!({
                        "widget_id": widget_id,
                        "kind": "checkbox",
                        "label": widget_id,
                        "value": false
                    })
                    .to_string(),
                );
                let tok = Arc::new(());
                book.outputs.insert(
                    owner.clone(),
                    LoadedOutput {
                        pending: Some(tok.clone()),
                        requested: 1,
                        ..Default::default()
                    },
                );
                book.complete_output(
                    &owner,
                    &tok,
                    Ok(vec![PresentedOutput::prepare(Output {
                        kind: "display_data".into(),
                        data,
                        ..Default::default()
                    })]),
                    w,
                    cx,
                );
            }

            // Disconnect with pending updates for both widgets.
            book.widgets.test_connected_sink = None;
            book.send_widget_update("w_replaced".into(), serde_json::json!(true), w, cx);
            book.send_widget_update("w_survive".into(), serde_json::json!(true), w, cx);
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets.test_dispatched_requests.clear();

            // 1. StreamFrame::Resumed arrives BEFORE missed changes -> MUST NOT retry yet!
            book.stream_frame(
                Ok(ReceivedFrame::reconnected(StreamFrame::Resumed(Cursor {
                    session: "sess-resumed".into(),
                    sequence: 5,
                }))),
                w,
                cx,
            );
            assert!(
                book.widgets.test_dispatched_requests.is_empty(),
                "StreamFrame::Resumed must NOT retry widgets before missed replay changes arrive"
            );

            // 2. Missed SessionChange (seq 6) arrives replacing row-0 output with generation 2!
            book.stream_frame(
                Ok(ReceivedFrame::new(StreamFrame::Change(Box::new(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-resumed".into(),
                            sequence: 6,
                        },
                        kind: "run_completed".into(),
                        actor: None,
                        state: None,
                        cell: Some(CellChange::Upsert {
                            index: 0,
                            cell: CellState {
                                id: "row-0".into(),
                                kind: CellKind::Code,
                                source: "print('plain')".into(),
                                revision: 2,
                                result_revision: Some(2),
                                result_actor: None,
                                previous_session: false,
                                exec_count: None,
                                exec_ms: None,
                                collapsed: false,
                                output_collapsed: false,
                                sql_connection: None,
                                sql_into: None,
                                cell_view: None,
                                outputs: OutputRange {
                                    owner: OutputOwner::Cell {
                                        id: "row-0".into(),
                                        generation: 2,
                                    },
                                    count: 1,
                                },
                            },
                        }),
                        run: None,
                        edit: None,
                    },
                )))),
                w,
                cx,
            );
            assert!(book.widgets.test_dispatched_requests.is_empty());
        })
        .unwrap();

    // 3. Advancing the clock WITHOUT a confirmed Snapshot sequence MUST NOT settle replay!
    cx.background_executor
        .advance_clock(Duration::from_millis(60));
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            assert!(
                book.widgets.test_dispatched_requests.is_empty(),
                "50ms idle timer fallback was removed; replay must NOT settle without confirmed Snapshot sequence"
            );
            // Confirm Snapshot sequence 6 -> unchanged `w_survive` retries ONCE, while `w_replaced` waits for gen-2 hydration!
            let snap_at_6 = book.state.clone().unwrap();
            book.finish_resumed_snapshot_reply(
                "sess-resumed",
                snap_at_6,
                0,
                DriveSyncServerState::from_in_flight(false),
                w,
                cx,
            );
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_survive".to_owned(), serde_json::json!(true))][..]),
                "unchanged widget must retry once after confirmed Snapshot settles resumed replay"
            );
            assert_eq!(book.widgets.test_dispatched_requests.len(), 1);

            // 4. Hydrate row-0 gen 2 with plain text -> w_replaced is pruned with ZERO retries!
            let owner0_gen2 = OutputOwner::Cell {
                id: "row-0".into(),
                generation: 2,
            };
            let tok = Arc::new(());
            book.outputs.insert(
                owner0_gen2.clone(),
                LoadedOutput {
                    pending: Some(tok.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &owner0_gen2,
                &tok,
                Ok(vec![PresentedOutput::prepare(Output {
                    kind: "stream".into(),
                    name: Some("stdout".into()),
                    text: Some("plain\n".into()),
                    ..Default::default()
                })]),
                w,
                cx,
            );

            assert!(!book.widgets.has_widget_owner("w_replaced"));
            assert!(!book.widgets.has_pending_update("w_replaced"));
            assert_eq!(
                book.widgets.test_dispatched_requests.len(),
                1,
                "replaced widget must NEVER be retried after resumed replay + plain-text hydration"
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn resumed_snapshot_with_disconnected_pull_does_not_skip_missed_changes_or_flush_replaced_widget(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::{CellState, Output};

    cx.update(gpui_kit::init);
    let path = PathBuf::from("/tmp/resumed-pull-widget.tb");
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(Some(path.clone()), cx);
        book.test_connected_override = true;
        let mut snap = many_cells(2);
        snap.id = "sess-resumed-pull".into();
        snap.path = Some(path.clone());
        snap.event = 10;
        book.receive_with_kernel_generation(snap, 0, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            // Register w_replaced on row-0 (gen 1) and w_survive on row-1 (gen 1).
            for (cell_id, widget_id) in [("row-0", "w_replaced"), ("row-1", "w_survive")] {
                prove_cell_run_in_current_kernel(book, cell_id, &format!("run-{widget_id}"));
                let owner = OutputOwner::Cell {
                    id: cell_id.into(),
                    generation: 1,
                };
                book.cell_outputs.insert(
                    cell_id.into(),
                    OutputRange {
                        owner: owner.clone(),
                        count: 1,
                    },
                );
                let mut data = std::collections::BTreeMap::new();
                data.insert(
                    "application/vnd.turbobook.widget+json".to_owned(),
                    serde_json::json!({
                        "widget_id": widget_id,
                        "kind": "checkbox",
                        "label": widget_id,
                        "value": false
                    })
                    .to_string(),
                );
                let tok = Arc::new(());
                book.outputs.insert(
                    owner.clone(),
                    LoadedOutput {
                        pending: Some(tok.clone()),
                        requested: 1,
                        ..Default::default()
                    },
                );
                book.complete_output(
                    &owner,
                    &tok,
                    Ok(vec![PresentedOutput::prepare(Output {
                        kind: "display_data".into(),
                        data,
                        ..Default::default()
                    })]),
                    w,
                    cx,
                );
            }

            // Start destructive Drive pull + pending widget updates, then disconnect at event 10.
            let _ = book
                .begin_pending_destructive_drive_pull(cx)
                .expect("start destructive pull");
            book.widgets.test_connected_sink = None;
            book.send_widget_update("w_replaced".into(), serde_json::json!(true), w, cx);
            book.send_widget_update("w_survive".into(), serde_json::json!(true), w, cx);
            book.disconnect_session();
            assert!(
                book.drive_sync.active_destructive_pull()
                    .as_ref()
                    .is_some_and(|p| p.is_awaiting_status())
            );
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets.test_dispatched_requests.clear();

            // 1. StreamFrame::Resumed arrives at event 10, followed immediately by Request::Snapshot
            //    reply reporting `snap.event = 12` and `drive_sync_in_flight = false` BEFORE
            //    replayed Changes 11 (widget replaced with plain text) & 12 (drive_sync_failed)!
            book.stream_frame(
                Ok(ReceivedFrame::reconnected(StreamFrame::Resumed(Cursor {
                    session: "sess-resumed-pull".into(),
                    sequence: 10,
                }))),
                w,
                cx,
            );
            let mut snap_at_12 = book.state.clone().unwrap();
            snap_at_12.event = 12;
            book.finish_resumed_snapshot_reply(
                "sess-resumed-pull",
                snap_at_12,
                0,
                DriveSyncServerState::from_in_flight(false),
                w,
                cx,
            );

            // MUST NOT jump `state.event` ahead of 10, MUST NOT flush widgets yet, and MUST keep
            // `pending_destructive_pull` deferred until replayed Changes reach seq 12!
            assert_eq!(
                book.state.as_ref().unwrap().event,
                10,
                "resumed Snapshot reply with snap.event > current_event must NOT jump state.event ahead of queued Change frames"
            );
            assert!(
                book.has_pending_destructive_pull(),
                "disconnected pull reconciliation must wait until stream catches up to snap.event"
            );
            assert!(
                book.widgets.test_dispatched_requests.is_empty(),
                "must NOT flush stale widgets before replayed Change frames arrive"
            );

            // 2. Replayed Change seq 11 arrives replacing row-0 output (gen 1 -> gen 2, state: None):
            //    MUST NOT be dropped!
            let applied_11 = book.apply_change_with_kernel_generation(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-resumed-pull".into(),
                        sequence: 11,
                    },
                    kind: "run_completed".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Upsert {
                        index: 0,
                        cell: CellState {
                            id: "row-0".into(),
                            kind: CellKind::Code,
                            source: "print('plain')".into(),
                            revision: 2,
                            result_revision: Some(2),
                            result_actor: None,
                            previous_session: false,
                            exec_count: None,
                            exec_ms: None,
                            collapsed: false,
                            output_collapsed: false,
                            sql_connection: None,
                            sql_into: None,
                            cell_view: None,
                            outputs: OutputRange {
                                owner: OutputOwner::Cell {
                                    id: "row-0".into(),
                                    generation: 2,
                                },
                                count: 1,
                            },
                        },
                    }),
                    run: None,
                    edit: None,
                },
                None,
                w,
                cx,
            );
            assert!(applied_11, "replayed Change seq 11 must NOT be dropped");
            assert_eq!(book.state.as_ref().unwrap().event, 11);
            assert_eq!(
                book.cell_outputs["row-0"].owner,
                OutputOwner::Cell {
                    id: "row-0".into(),
                    generation: 2
                }
            );
            assert!(book.has_pending_destructive_pull());
            assert!(book.widgets.test_dispatched_requests.is_empty());

            // 3. Replayed Change seq 12 arrives (`drive_sync_failed`, even with `state: None`):
            //    stream catches up to `snap_event = 12` -> reconciles `pending_destructive_pull`,
            //    flushes ONLY unchanged `w_survive`, and keeps `w_replaced` waiting for gen-2 hydration!
            book.apply_change_with_kernel_generation(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-resumed-pull".into(),
                        sequence: 12,
                    },
                    kind: "drive_sync_failed".into(),
                    actor: None,
                    state: None,
                    cell: None,
                    run: None,
                    edit: None,
                },
                None,
                w,
                cx,
            );
            assert_eq!(book.state.as_ref().unwrap().event, 12);
            assert!(
                book.drive_sync.active_destructive_pull().is_none(),
                "pending_destructive_pull must reconcile once resumed stream reaches snap.event"
            );
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_survive".to_owned(), serde_json::json!(true))][..]),
                "only unchanged widget may retry once stream reaches snap.event"
            );
            assert_eq!(book.widgets.test_dispatched_requests.len(), 1);

            // Hydrate row-0 gen 2 with plain text -> `w_replaced` is pruned with ZERO retries!
            let owner0_gen2 = OutputOwner::Cell {
                id: "row-0".into(),
                generation: 2,
            };
            let tok = Arc::new(());
            book.outputs.insert(
                owner0_gen2.clone(),
                LoadedOutput {
                    pending: Some(tok.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &owner0_gen2,
                &tok,
                Ok(vec![PresentedOutput::prepare(Output {
                    kind: "stream".into(),
                    name: Some("stdout".into()),
                    text: Some("plain\n".into()),
                    ..Default::default()
                })]),
                w,
                cx,
            );
            assert!(!book.widgets.has_widget_owner("w_replaced"));
            assert_eq!(book.widgets.test_dispatched_requests.len(), 1);

            // 4. When `snap_event == current_event` (zero missed events, e.g. dropped DriveSync),
            //    `pending_destructive_pull` reconciles IMMEDIATELY!
            let _ = book
                .begin_pending_destructive_drive_pull(cx)
                .expect("start second destructive pull");
            book.disconnect_session();
            assert!(book.has_pending_destructive_pull());
            book.stream_frame(
                Ok(ReceivedFrame::reconnected(StreamFrame::Resumed(Cursor {
                    session: "sess-resumed-pull".into(),
                    sequence: 12,
                }))),
                w,
                cx,
            );
            let snap_same_12 = book.state.clone().unwrap();
            book.finish_resumed_snapshot_reply(
                "sess-resumed-pull",
                snap_same_12,
                0,
                DriveSyncServerState::from_in_flight(false),
                w,
                cx,
            );
            assert!(
                book.drive_sync.active_destructive_pull().is_none(),
                "disconnected pull must reconcile immediately when snap_event == current_event"
            );

            // 5. Even with NO widget work, `snap_event > current_event` defers pull reconciliation
            //    without jumping `state.event` and reconciles once seq 13 lands!
            let _ = book
                .begin_pending_destructive_drive_pull(cx)
                .expect("start third destructive pull");
            book.disconnect_session();
            book.stream_frame(
                Ok(ReceivedFrame::reconnected(StreamFrame::Resumed(Cursor {
                    session: "sess-resumed-pull".into(),
                    sequence: 12,
                }))),
                w,
                cx,
            );
            let mut snap_at_13 = book.state.clone().unwrap();
            snap_at_13.event = 13;
            book.finish_resumed_snapshot_reply(
                "sess-resumed-pull",
                snap_at_13,
                0,
                DriveSyncServerState::from_in_flight(false),
                w,
                cx,
            );
            assert_eq!(book.state.as_ref().unwrap().event, 12);
            assert!(book.has_pending_destructive_pull());
            book.apply_change_with_kernel_generation(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-resumed-pull".into(),
                        sequence: 13,
                    },
                    kind: "drive_sync_failed".into(),
                    actor: None,
                    state: None,
                    cell: None,
                    run: None,
                    edit: None,
                },
                None,
                w,
                cx,
            );
            assert_eq!(book.state.as_ref().unwrap().event, 13);
            assert!(
                book.drive_sync.active_destructive_pull().is_none(),
                "deferred disconnected pull with no widget work must reconcile once seq 13 arrives"
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn resumed_snapshot_checks_sequence_before_kernel_change_and_ignores_older_drive_state(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::{CellState, Projection};

    cx.update(gpui_kit::init);
    let path = PathBuf::from("/tmp/snap-seq-order.tb");
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(Some(path.clone()), cx);
        let mut snap = many_cells(2);
        snap.id = "sess-seq".into();
        snap.path = Some(path.clone());
        snap.event = 10;
        snap.kernel_generation = 0;
        book.receive_with_kernel_generation(snap, 0, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            // Repro A: Resume at event 10 (kernel_gen 0) with a disconnected destructive pull ->
            // kernel restarts at Projection 11 (kernel_gen 1, pull still in flight) & Run 12
            // (state: None) queued -> Snapshot at event 12 (kernel_gen 1, pull finished) arrives FIRST!
            let _ = book
                .begin_pending_destructive_drive_pull(cx)
                .expect("start pull");
            book.disconnect_session();
            book.stream_frame(
                Ok(ReceivedFrame::reconnected(StreamFrame::Resumed(Cursor {
                    session: "sess-seq".into(),
                    sequence: 10,
                }))),
                w,
                cx,
            );
            let mut snap_at_12 = book.state.clone().unwrap();
            snap_at_12.event = 12;
            snap_at_12.kernel_generation = 1;
            book.finish_resumed_snapshot_reply(
                "sess-seq",
                snap_at_12,
                1,
                DriveSyncServerState::from_in_flight(false),
                w,
                cx,
            );

            // MUST NOT jump `state.event` ahead of 10 even though `kernel_changed` is true!
            assert_eq!(
                book.state.as_ref().unwrap().event,
                10,
                "snapshot with snap.event > current_event must NOT jump state.event even when kernel_changed"
            );
            assert_eq!(book.kernel_generation, Some(0));
            assert!(book.has_pending_destructive_pull());

            // Queued Projection 11 (kernel_gen 1, pull still in flight) arrives -> MUST be accepted
            // (NOT dropped) AND must preserve deferred pull catchup for event 12!
            let mut state_11 = test_projection_session_state(2, 1);
            state_11.path = Some(path.clone());
            state_11.kernel_generation = 1;
            state_11.drive_sync_in_flight = true;
            let proj_11 = Projection {
                cursor: Cursor {
                    session: "sess-seq".into(),
                    sequence: 11,
                },
                state: state_11,
                cells: vec![CellState {
                    id: "row-0".into(),
                    kind: CellKind::Code,
                    source: "x = 11".into(),
                    revision: 2,
                    result_revision: None,
                    result_actor: None,
                    previous_session: false,
                    exec_count: None,
                    exec_ms: None,
                    collapsed: false,
                    output_collapsed: false,
                    sql_connection: None,
                    sql_into: None,
                    cell_view: None,
                    outputs: OutputRange {
                        owner: OutputOwner::Cell {
                            id: "row-0".into(),
                            generation: 1,
                        },
                        count: 0,
                    },
                }],
                runs: Vec::new(),
            };
            book.apply_projection_with_kernel_generation(proj_11, 1, false, w, cx);
            assert_eq!(book.state.as_ref().unwrap().event, 11);
            assert_eq!(book.kernel_generation, Some(1));
            assert_eq!(book.state.as_ref().unwrap().cells[0].source, "x = 11");
            assert!(
                book.has_pending_destructive_pull(),
                "pull still in flight at event 11 must wait for event 12 catchup"
            );

            // Queued Change 12 (Run 12, state: None) arrives -> MUST be accepted (NOT dropped)
            // AND reconciles the deferred pull catchup from event 12!
            let run_12 = completed_cell_run_state("run-12", "row-0", 2, Some(1));
            let applied_12 = book.apply_change_with_kernel_generation(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-seq".into(),
                        sequence: 12,
                    },
                    kind: "run_completed".into(),
                    actor: None,
                    state: None,
                    cell: None,
                    run: Some(RunChange::Upsert { run: run_12 }),
                    edit: None,
                },
                None,
                w,
                cx,
            );
            assert!(applied_12, "queued run at event 12 must NOT be dropped");
            assert_eq!(book.state.as_ref().unwrap().event, 12);
            assert!(book.runs.contains_key("run-12"));
            assert!(
                book.drive_sync.active_destructive_pull().is_none(),
                "deferred pull catchup must survive kernel_changed at event 11 and reconcile at event 12"
            );

            // Repro B: Delayed reconnect Snapshot at event 11 with `drive_sync_in_flight: true`
            // and stale `kernel_generation: 0` arrives AFTER event 12 completed with
            // `drive_sync_in_flight: false` and `kernel_generation: 1`!
            assert!(!book.drive_sync.server_in_flight());
            let mut delayed_snap_11 = book.state.clone().unwrap();
            delayed_snap_11.event = 11;
            delayed_snap_11.kernel_generation = 0;
            delayed_snap_11.drive_sync_in_flight = true;
            book.finish_resumed_snapshot_reply(
                "sess-seq",
                delayed_snap_11,
                0,
                DriveSyncServerState::from_in_flight(true),
                w,
                cx,
            );
            assert!(
                !book.drive_sync.server_in_flight(),
                "older same-session snapshot (event 11 < 12) must NOT overwrite drive_sync_in_flight back to true"
            );
            assert_eq!(
                book.kernel_generation,
                Some(1),
                "older same-session snapshot must NOT overwrite kernel_generation"
            );
            assert_eq!(book.state.as_ref().unwrap().event, 12);
        })
        .unwrap();
}

#[gpui_kit::test]
fn live_run_widget_stays_interactive_while_cell_has_previous_session_and_unproven_cell_stays_static(
    cx: &mut TestAppContext,
) {
    use gpui_kit::{base::Root, test::TestWindowExt as _};
    use turbobook::protocol::{Actor, Outcome, Output, StdinPrompt};

    cx.update(gpui_kit::init);
    let actor = Actor {
        id: "mac-live".into(),
        kind: ActorKind::Mac,
    };
    let checkbox_output = |widget_id: &str, label: &str| {
        let mut data = std::collections::BTreeMap::new();
        data.insert("text/plain".to_owned(), format!("Checkbox({label}, False)"));
        data.insert(
            "application/vnd.turbobook.widget+json".to_owned(),
            serde_json::json!({
                "widget_id": widget_id,
                "kind": "checkbox",
                "label": label,
                "value": false
            })
            .to_string(),
        );
        Output {
            kind: "display_data".into(),
            text: Some(format!("Checkbox({label}, False)")),
            data,
            ..Default::default()
        }
    };

    let book = cx.update(|cx| cx.new(|cx| Notebook::unconnected(None, cx)));
    let window = cx.open_window(gpui_kit::size(px(940.), px(700.)), |w, cx| {
        book.update(cx, |book, cx| {
            let mut snap = many_cells(2);
            snap.id = "sess-prev-live".into();
            snap.kernel_generation = 2;
            // Cell 0 reopened with saved output from previous session!
            snap.cells[0].source = "cb = _tb.checkbox('Live')\ninput('wait:')".into();
            snap.cells[0].revision = 1;
            snap.cells[0].previous_session = true;
            // Cell 1 has non-previous_session output whose producing run is missing (unproven)!
            snap.cells[1].source = "old = _tb.checkbox('Unproven')".into();
            snap.cells[1].revision = 1;
            snap.cells[1].result_revision = Some(1);
            snap.cells[1].previous_session = false;
            book.receive_with_kernel_generation(snap, 2, w, cx);
            book.enter_now("row-0", false, false, w, cx);
        });
        Root::new(book.clone(), w, cx)
    });
    cx.run_until_parked();

    cx.update_window(window.into(), |_, w, cx| {
        book.update(cx, |book, cx| {
            // 1. Seams P2 #1: OutputOwner::Cell with unknown producing kernel (no matching run
            //    and no proven loaded kernel_generation) MUST remain static even when
            //    `previous_session == false`!
            let unproven_cell_owner = OutputOwner::Cell {
                id: "row-1".into(),
                generation: 1,
            };
            book.cell_outputs.insert(
                "row-1".into(),
                OutputRange {
                    owner: unproven_cell_owner.clone(),
                    count: 1,
                },
            );
            assert_eq!(
                book.output_owner_interactive_generation(&unproven_cell_owner),
                None,
                "cell output with unproven producing kernel must NOT be interactive"
            );
            let tok_unproven = Arc::new(());
            book.outputs.insert(
                unproven_cell_owner.clone(),
                LoadedOutput {
                    pending: Some(tok_unproven.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &unproven_cell_owner,
                &tok_unproven,
                Ok(vec![PresentedOutput::prepare(checkbox_output(
                    "w_unproven",
                    "Unproven",
                ))]),
                w,
                cx,
            );
            assert!(
                !book.widgets.has_widget_owner("w_unproven"),
                "unproven cell widget must be downgraded statically and never registered"
            );

            // 2. Desktop P2-3: Run cell 0 in current kernel generation 2 emitting
            //    `_tb.checkbox("Live")` BEFORE execution finishes (waiting on `input()`), while
            //    `cell.previous_session` is STILL `true`!
            let live_run_owner = OutputOwner::Run {
                id: "run-live-1".into(),
            };
            book.state.as_mut().unwrap().active = Some("run-live-1".into());
            book.state.as_mut().unwrap().stdin_prompt = Some(StdinPrompt {
                run: "run-live-1".into(),
                prompt: "wait:".into(),
                password: false,
                sequence: 1,
            });
            book.upsert_run_with_kernel_generation(
                RunState {
                    id: "run-live-1".into(),
                    cell: Some("row-0".into()),
                    revision: Some(1),
                    source: "cb = _tb.checkbox('Live')\ninput('wait:')".into(),
                    actor: actor.clone(),
                    started: true,
                    outcome: None,
                    outputs: OutputRange {
                        owner: live_run_owner.clone(),
                        count: 1,
                    },
                    duration_ms: None,
                    kernel_generation: Some(2),
                },
                false,
                Some(2),
            );
            assert!(book.cell("row-0").unwrap().previous_session);
            assert_eq!(
                book.output_owner_interactive_generation(&live_run_owner),
                Some(Some(2)),
                "live current-gen OutputOwner::Run must be interactive even while cell.previous_session == true"
            );
            // Cell's old OutputOwner::Cell (previous_session == true) MUST stay static!
            assert_eq!(
                book.output_owner_interactive_generation(&OutputOwner::Cell {
                    id: "row-0".into(),
                    generation: 1,
                }),
                None
            );

            let tok_live = Arc::new(());
            book.outputs.insert(
                live_run_owner.clone(),
                LoadedOutput {
                    pending: Some(tok_live.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &live_run_owner,
                &tok_live,
                Ok(vec![PresentedOutput::prepare(checkbox_output(
                    "w_live_run",
                    "Live",
                ))]),
                w,
                cx,
            );
            assert!(
                book.widgets.has_widget_owner("w_live_run"),
                "live widget emitted before run finishes must be registered interactively"
            );
            assert_eq!(book.widgets.widget_generation("w_live_run"), Some(Some(2)));
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets.test_dispatched_kernel_generations.clear();
        });

        // Render while run is STILL waiting on stdin prompt -> checkbox MUST be interactive!
        w.render_frame(cx);
        let live_cb = w.find((
            gpui_kit::ElementId::from("widget-checkbox"),
            gpui_kit::SharedString::from("w_live_run"),
        ));
        assert_eq!(live_cb.role(), Some(gpui_kit::Role::CheckBox));
        assert_eq!(live_cb.label(), Some("Live"));

        // Interaction during waiting prompt dispatches with kernel_generation Some(2)!
        book.update(cx, |book, cx| {
            book.send_widget_update_for_generation(
                "w_live_run".into(),
                serde_json::json!(true),
                Some(2),
                w,
                cx,
            );
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_live_run".to_owned(), serde_json::json!(true))][..])
            );
            assert_eq!(book.widgets.test_dispatched_kernel_generations, vec![Some(2)]);

            // 3. After run completes (`outcome: Succeeded`, `cell.previous_session = false`):
            //    BOTH `OutputOwner::Run` and `OutputOwner::Cell` are interactive in gen 2!
            let cell_owner = OutputOwner::Cell {
                id: "row-0".into(),
                generation: 2,
            };
            book.state.as_mut().unwrap().active = None;
            book.state.as_mut().unwrap().stdin_prompt = None;
            book.state.as_mut().unwrap().cells[0].previous_session = false;
            book.state.as_mut().unwrap().cells[0].result_revision = Some(1);
            book.state.as_mut().unwrap().cells[0].result_actor = Some(actor.clone());
            book.upsert_run_with_kernel_generation(
                RunState {
                    id: "run-live-1".into(),
                    cell: Some("row-0".into()),
                    revision: Some(1),
                    source: "cb = _tb.checkbox('Live')\ninput('wait:')".into(),
                    actor: actor.clone(),
                    started: true,
                    outcome: Some(Outcome::Succeeded),
                    outputs: OutputRange {
                        owner: OutputOwner::Run {
                            id: "run-live-1".into(),
                        },
                        count: 1,
                    },
                    duration_ms: Some(120),
                    kernel_generation: Some(2),
                },
                false,
                Some(2),
            );
            assert_eq!(
                book.output_owner_interactive_generation(&OutputOwner::Run {
                    id: "run-live-1".into()
                }),
                Some(Some(2))
            );
            assert_eq!(
                book.output_owner_interactive_generation(&cell_owner),
                Some(Some(2))
            );
        });
    })
    .unwrap();
}

#[gpui_kit::test]
fn widget_dispatch_guards_against_debounce_and_retry_timers_during_replay_and_unverified_outputs(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::Output;

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(2);
        snap.id = "sess-timers".into();
        snap.event = 5;
        book.receive_with_kernel_generation(snap, 0, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            for (cell_id, widget_id) in [("row-0", "w_debounce"), ("row-1", "w_retry")] {
                prove_cell_run_in_current_kernel(book, cell_id, &format!("run-{widget_id}"));
                let owner = OutputOwner::Cell {
                    id: cell_id.into(),
                    generation: 1,
                };
                book.cell_outputs.insert(
                    cell_id.into(),
                    OutputRange {
                        owner: owner.clone(),
                        count: 1,
                    },
                );
                let mut data = std::collections::BTreeMap::new();
                data.insert(
                    "application/vnd.turbobook.widget+json".to_owned(),
                    serde_json::json!({
                        "widget_id": widget_id,
                        "kind": "input",
                        "label": widget_id,
                        "value": "init"
                    })
                    .to_string(),
                );
                let tok = Arc::new(());
                book.outputs.insert(
                    owner.clone(),
                    LoadedOutput {
                        pending: Some(tok.clone()),
                        requested: 1,
                        ..Default::default()
                    },
                );
                book.complete_output(
                    &owner,
                    &tok,
                    Ok(vec![PresentedOutput::prepare(Output {
                        kind: "display_data".into(),
                        data,
                        ..Default::default()
                    })]),
                    w,
                    cx,
                );
            }

            // Arm an 80ms debounce timer on `w_debounce` AND a 250ms retry timer on `w_retry`!
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets
                .test_next_dispatch_errors
                .push_back(anyhow::Error::new(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "transient",
                )));
            book.send_widget_update("w_retry".into(), serde_json::json!("retried"), w, cx);
            assert!(book.widgets.has_retry_task("w_retry"));
            book.schedule_widget_update("w_debounce".into(), serde_json::json!("typed"), w, cx);
            assert!(book.widgets.has_debounce_task("w_debounce"));
            book.widgets.test_dispatched_requests.clear();
            book.widgets.test_connected_sink = Some(Vec::new());

            // Enter resumed replay (Snapshot still outstanding — target_sequence == None).
            book.stream_frame(
                Ok(ReceivedFrame::reconnected(StreamFrame::Resumed(Cursor {
                    session: "sess-timers".into(),
                    sequence: 5,
                }))),
                w,
                cx,
            );
            assert!(book.is_resumed_widget_replay_pending());
        })
        .unwrap();

    // Advance past 50ms, 80ms debounce, AND 250ms retry while Snapshot is STILL outstanding!
    cx.background_executor
        .advance_clock(Duration::from_millis(320));
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            assert!(
                book.is_resumed_widget_replay_pending(),
                "replay must stay pending without a confirmed Snapshot sequence or Projection"
            );
            assert!(
                book.widgets.test_dispatched_requests.is_empty(),
                "neither 80ms debounce nor 250ms retry timer may dispatch while replay is pending"
            );
            assert_eq!(
                book.widgets.pending_value("w_debounce"),
                Some(&serde_json::json!("typed"))
            );
            assert_eq!(
                book.widgets.pending_value("w_retry"),
                Some(&serde_json::json!("retried"))
            );

            // Mark row-0 as awaiting output verification, then confirm Snapshot at seq 5 ->
            // ONLY verified `w_retry` flushes; `w_debounce` stays blocked even if triggered directly!
            let owner0 = OutputOwner::Cell {
                id: "row-0".into(),
                generation: 1,
            };
            book.widgets.mark_owner_pending_hydration(owner0.clone());
            let snap_5 = book.state.clone().unwrap();
            book.finish_resumed_snapshot_reply(
                "sess-timers",
                snap_5,
                0,
                DriveSyncServerState::from_in_flight(false),
                w,
                cx,
            );
            assert!(!book.is_resumed_widget_replay_pending());
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_retry".to_owned(), serde_json::json!("retried"))][..]),
                "verified widget must flush once Snapshot confirms replay"
            );
            assert!(book.widgets.has_pending_update("w_debounce"));

            // Direct send while row-0 is still unverified MUST remain queued (ZERO dispatches)!
            book.send_widget_update("w_debounce".into(), serde_json::json!("typed2"), w, cx);
            assert_eq!(book.widgets.test_dispatched_requests.len(), 1);
            assert_eq!(
                book.widgets.pending_value("w_debounce"),
                Some(&serde_json::json!("typed2"))
            );

            // Hydrate row-0 confirming `w_debounce` exists -> flushes latest queued value ONCE!
            let tok = Arc::new(());
            let mut data = std::collections::BTreeMap::new();
            data.insert(
                "application/vnd.turbobook.widget+json".to_owned(),
                serde_json::json!({
                    "widget_id": "w_debounce",
                    "kind": "input",
                    "label": "w_debounce",
                    "value": "init"
                })
                .to_string(),
            );
            book.outputs.insert(
                owner0.clone(),
                LoadedOutput {
                    pending: Some(tok.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &owner0,
                &tok,
                Ok(vec![PresentedOutput::prepare(Output {
                    kind: "display_data".into(),
                    data,
                    ..Default::default()
                })]),
                w,
                cx,
            );
            assert_eq!(book.widgets.test_dispatched_requests.len(), 2);
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(
                    &[
                        ("w_retry".to_owned(), serde_json::json!("retried")),
                        ("w_debounce".to_owned(), serde_json::json!("typed2")),
                    ][..]
                )
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn cell_delete_prunes_run_widget_owners_and_projection_keeps_only_latest_completed_producing_run(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::{Actor, CellState, Outcome, Output, Projection};

    cx.update(gpui_kit::init);
    let actor = Actor {
        id: "mac-a".into(),
        kind: ActorKind::Mac,
    };
    let widget_output = |widget_id: &str| {
        let mut data = std::collections::BTreeMap::new();
        data.insert(
            "application/vnd.turbobook.widget+json".to_owned(),
            serde_json::json!({
                "widget_id": widget_id,
                "kind": "checkbox",
                "label": widget_id,
                "value": false
            })
            .to_string(),
        );
        PresentedOutput::prepare(Output {
            kind: "display_data".into(),
            data,
            ..Default::default()
        })
    };

    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(3);
        snap.id = "sess-run-prune".into();
        snap.event = 5;
        for c in &mut snap.cells {
            c.revision = 1;
            c.result_revision = Some(1);
            c.result_actor = Some(actor.clone());
        }
        book.receive_with_kernel_generation(snap, 0, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            // Case A: Cell `row-0` has widget owned via `OutputOwner::Run { id: "run-del" }`
            // (as rendered by `view.rs:3020`) + pending update -> disconnect -> another editor
            // deletes `row-0` -> resume via incremental `CellChange::Delete`!
            let run_del_owner = OutputOwner::Run {
                id: "run-del".into(),
            };
            book.upsert_run_with_kernel_generation(
                RunState {
                    id: "run-del".into(),
                    cell: Some("row-0".into()),
                    revision: Some(1),
                    source: "cb".into(),
                    actor: actor.clone(),
                    started: true,
                    outcome: Some(Outcome::Succeeded),
                    outputs: OutputRange {
                        owner: run_del_owner.clone(),
                        count: 1,
                    },
                    duration_ms: Some(5),
                    kernel_generation: Some(0),
                },
                false,
                Some(0),
            );
            let tok_del = Arc::new(());
            book.outputs.insert(
                run_del_owner.clone(),
                LoadedOutput {
                    pending: Some(tok_del.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &run_del_owner,
                &tok_del,
                Ok(vec![widget_output("w_del_run")]),
                w,
                cx,
            );
            assert!(book.widgets.has_widget_owner("w_del_run"));

            // Also set up Case B runs: `row-1` ran `run-old` (widget `w_superseded`), plus an
            // active run `run-active` on `row-2` (`w_active`) and an independent scratch run
            // `run-scratch` (`w_scratch`).
            for (run_id, cell, outcome, widget_id) in [
                ("run-old", Some("row-1"), Some(Outcome::Succeeded), "w_superseded"),
                ("run-active", Some("row-2"), None, "w_active"),
                ("run-scratch", None, Some(Outcome::Succeeded), "w_scratch"),
            ] {
                let owner = OutputOwner::Run { id: run_id.into() };
                book.upsert_run_with_kernel_generation(
                    RunState {
                        id: run_id.into(),
                        cell: cell.map(str::to_owned),
                        revision: cell.map(|_| 1),
                        source: "w".into(),
                        actor: actor.clone(),
                        started: true,
                        outcome,
                        outputs: OutputRange {
                            owner: owner.clone(),
                            count: 1,
                        },
                        duration_ms: outcome.map(|_| 5),
                        kernel_generation: Some(0),
                    },
                    false,
                    Some(0),
                );
                let tok = Arc::new(());
                book.outputs.insert(
                    owner.clone(),
                    LoadedOutput {
                        pending: Some(tok.clone()),
                        requested: 1,
                        ..Default::default()
                    },
                );
                book.complete_output(&owner, &tok, Ok(vec![widget_output(widget_id)]), w, cx);
            }

            // Disconnect with pending updates on all 4 run-owned widgets.
            book.widgets.test_connected_sink = None;
            book.send_widget_update("w_del_run".into(), serde_json::json!(true), w, cx);
            book.send_widget_update("w_superseded".into(), serde_json::json!(true), w, cx);
            book.send_widget_update("w_active".into(), serde_json::json!(true), w, cx);
            book.send_widget_update("w_scratch".into(), serde_json::json!(true), w, cx);
            book.disconnect_session();
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets.test_dispatched_requests.clear();

            // Resume via incremental `CellChange::Delete { id: "row-0" }` -> MUST prune
            // `OutputOwner::Run { id: "run-del" }` AND `w_del_run` BEFORE replay finishes!
            book.stream_frame(
                Ok(ReceivedFrame::reconnected(StreamFrame::Resumed(Cursor {
                    session: "sess-run-prune".into(),
                    sequence: 5,
                }))),
                w,
                cx,
            );
            book.apply_change_with_kernel_generation(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-run-prune".into(),
                        sequence: 6,
                    },
                    kind: "cell_deleted".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Delete { id: "row-0".into() }),
                    run: None,
                    edit: None,
                },
                None,
                w,
                cx,
            );
            assert!(
                !book.widgets.has_widget_owner("w_del_run"),
                "CellChange::Delete must prune OutputOwner::Run widget owners belonging to deleted cell"
            );
            assert!(!book.widgets.has_pending_update("w_del_run"));

            // Case B: Complete Projection arrives at seq 7 with TWO completed runs for `row-1`
            // by the SAME actor at the SAME source revision 1 (`run-old` -> `run-new` plain text),
            // while `run-active` (active) and `run-scratch` (scratch) remain live!
            let mut proj_state = test_projection_session_state(2, 1);
            proj_state.active = Some("run-active".into());
            let proj = Projection {
                cursor: Cursor {
                    session: "sess-run-prune".into(),
                    sequence: 7,
                },
                state: proj_state,
                cells: vec![
                    CellState {
                        id: "row-1".into(),
                        kind: CellKind::Code,
                        source: "w".into(),
                        revision: 1,
                        result_revision: Some(1),
                        result_actor: Some(actor.clone()),
                        previous_session: false,
                        exec_count: Some(2),
                        exec_ms: Some(4),
                        collapsed: false,
                        output_collapsed: false,
                        sql_connection: None,
                        sql_into: None,
                        cell_view: None,
                        outputs: OutputRange {
                            owner: OutputOwner::Cell {
                                id: "row-1".into(),
                                generation: 2,
                            },
                            count: 1,
                        },
                    },
                    CellState {
                        id: "row-2".into(),
                        kind: CellKind::Code,
                        source: "w".into(),
                        revision: 1,
                        result_revision: Some(1),
                        result_actor: Some(actor.clone()),
                        previous_session: false,
                        exec_count: Some(1),
                        exec_ms: None,
                        collapsed: false,
                        output_collapsed: false,
                        sql_connection: None,
                        sql_into: None,
                        cell_view: None,
                        outputs: OutputRange {
                            owner: OutputOwner::Cell {
                                id: "row-2".into(),
                                generation: 1,
                            },
                            count: 1,
                        },
                    },
                ],
                runs: vec![
                    RunState {
                        id: "run-old".into(),
                        cell: Some("row-1".into()),
                        revision: Some(1),
                        source: "w".into(),
                        actor: actor.clone(),
                        started: true,
                        outcome: Some(Outcome::Succeeded),
                        outputs: OutputRange {
                            owner: OutputOwner::Run {
                                id: "run-old".into(),
                            },
                            count: 1,
                        },
                        duration_ms: Some(5),
                        kernel_generation: Some(0),
                    },
                    RunState {
                        id: "run-new".into(),
                        cell: Some("row-1".into()),
                        revision: Some(1),
                        source: "w".into(),
                        actor: actor.clone(),
                        started: true,
                        outcome: Some(Outcome::Succeeded),
                        outputs: OutputRange {
                            owner: OutputOwner::Run {
                                id: "run-new".into(),
                            },
                            count: 1,
                        },
                        duration_ms: Some(4),
                        kernel_generation: Some(0),
                    },
                    RunState {
                        id: "run-active".into(),
                        cell: Some("row-2".into()),
                        revision: Some(1),
                        source: "w".into(),
                        actor: actor.clone(),
                        started: true,
                        outcome: None,
                        outputs: OutputRange {
                            owner: OutputOwner::Run {
                                id: "run-active".into(),
                            },
                            count: 2, // Output count grew -> must verify before retrying!
                        },
                        duration_ms: None,
                        kernel_generation: Some(0),
                    },
                    RunState {
                        id: "run-scratch".into(),
                        cell: None,
                        revision: None,
                        source: "w".into(),
                        actor: actor.clone(),
                        started: true,
                        outcome: Some(Outcome::Succeeded),
                        outputs: OutputRange {
                            owner: OutputOwner::Run {
                                id: "run-scratch".into(),
                            },
                            count: 1,
                        },
                        duration_ms: Some(5),
                        kernel_generation: Some(0),
                    },
                ],
            };
            book.stream_frame(
                Ok(ReceivedFrame::reconnected(StreamFrame::Projection(
                    Box::new(proj),
                ))),
                w,
                cx,
            );

            // Superseded `run-old` (and deleted `run-del`) MUST NOT qualify as live -> ZERO retries!
            assert!(
                !book.widgets.has_widget_owner("w_superseded"),
                "older completed run-old must NOT qualify when newer run-new exists at same revision & actor"
            );
            assert!(!book.widgets.has_pending_update("w_superseded"));
            assert!(!book.widgets.has_widget_owner("w_del_run"));

            // Unchanged scratch run `w_scratch` retries immediately; changed active run `w_active`
            // (count 1 -> 2) waits for hydration verification before retrying!
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_scratch".to_owned(), serde_json::json!(true))][..]),
                "only unchanged scratch widget may retry immediately; changed active run must verify first"
            );
            assert!(book.widgets.has_widget_owner("w_active"));
            assert!(book.widgets.has_pending_update("w_active"));

            // Hydrate `run-active` (count 2) confirming `w_active` still exists -> flushes ONCE!
            let active_owner = OutputOwner::Run {
                id: "run-active".into(),
            };
            let tok_active = Arc::new(());
            book.outputs.insert(
                active_owner.clone(),
                LoadedOutput {
                    pending: Some(tok_active.clone()),
                    requested: 2,
                    ..Default::default()
                },
            );
            book.complete_output(
                &active_owner,
                &tok_active,
                Ok(vec![
                    widget_output("w_active"),
                    PresentedOutput::prepare(Output {
                        kind: "stream".into(),
                        name: Some("stdout".into()),
                        text: Some("done\n".into()),
                        ..Default::default()
                    }),
                ]),
                w,
                cx,
            );
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(
                    &[
                        ("w_scratch".to_owned(), serde_json::json!(true)),
                        ("w_active".to_owned(), serde_json::json!(true)),
                    ][..]
                )
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn failed_output_read_keeps_widget_in_unverified_state_when_sibling_output_succeeds(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::{CellState, Output, Projection};

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(2);
        snap.id = "sess-unverified".into();
        book.receive_with_kernel_generation(snap, 0, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            let widget_out = |widget_id: &str| {
                let mut data = std::collections::BTreeMap::new();
                data.insert(
                    "application/vnd.turbobook.widget+json".to_owned(),
                    serde_json::json!({
                        "widget_id": widget_id,
                        "kind": "checkbox",
                        "label": widget_id,
                        "value": false
                    })
                    .to_string(),
                );
                PresentedOutput::prepare(Output {
                    kind: "display_data".into(),
                    data,
                    ..Default::default()
                })
            };

            // Register `w_1` on row-0 (gen 1) and `w_2` on row-1 (gen 1).
            for (cell_id, widget_id) in [("row-0", "w_1"), ("row-1", "w_2")] {
                prove_cell_run_in_current_kernel(book, cell_id, &format!("run-{widget_id}"));
                let owner = OutputOwner::Cell {
                    id: cell_id.into(),
                    generation: 1,
                };
                book.cell_outputs.insert(
                    cell_id.into(),
                    OutputRange {
                        owner: owner.clone(),
                        count: 1,
                    },
                );
                let tok = Arc::new(());
                book.outputs.insert(
                    owner.clone(),
                    LoadedOutput {
                        pending: Some(tok.clone()),
                        requested: 1,
                        ..Default::default()
                    },
                );
                book.complete_output(&owner, &tok, Ok(vec![widget_out(widget_id)]), w, cx);
            }

            // Queue pending updates for both widgets while disconnected.
            book.widgets.test_connected_sink = None;
            book.send_widget_update("w_1".into(), serde_json::json!(true), w, cx);
            book.send_widget_update("w_2".into(), serde_json::json!(true), w, cx);
            book.disconnect_session();
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets.test_dispatched_requests.clear();

            // Reconnect with BOTH cell outputs changed (gen 1 -> gen 2)!
            let proj = Projection {
                cursor: Cursor {
                    session: "sess-unverified".into(),
                    sequence: 2,
                },
                state: test_projection_session_state(2, 1),
                cells: vec![
                    CellState {
                        id: "row-0".into(),
                        kind: CellKind::Code,
                        source: "w1".into(),
                        revision: 1,
                        result_revision: Some(1),
                        result_actor: None,
                        previous_session: false,
                        exec_count: None,
                        exec_ms: None,
                        collapsed: false,
                        output_collapsed: false,
                        sql_connection: None,
                        sql_into: None,
                        cell_view: None,
                        outputs: OutputRange {
                            owner: OutputOwner::Cell {
                                id: "row-0".into(),
                                generation: 2,
                            },
                            count: 1,
                        },
                    },
                    CellState {
                        id: "row-1".into(),
                        kind: CellKind::Code,
                        source: "w2".into(),
                        revision: 1,
                        result_revision: Some(1),
                        result_actor: None,
                        previous_session: false,
                        exec_count: None,
                        exec_ms: None,
                        collapsed: false,
                        output_collapsed: false,
                        sql_connection: None,
                        sql_into: None,
                        cell_view: None,
                        outputs: OutputRange {
                            owner: OutputOwner::Cell {
                                id: "row-1".into(),
                                generation: 2,
                            },
                            count: 1,
                        },
                    },
                ],
                runs: vec![
                    completed_cell_run_state("run-w_1", "row-0", 1, Some(0)),
                    completed_cell_run_state("run-w_2", "row-1", 1, Some(0)),
                ],
            };
            book.stream_frame(
                Ok(ReceivedFrame::reconnected(StreamFrame::Projection(
                    Box::new(proj),
                ))),
                w,
                cx,
            );
            assert!(book.widgets.test_dispatched_requests.is_empty());

            // 1. Output #1 (row-0 gen 2) read FAILS -> MUST stay in explicit
            //    `unverified_widget_owners` and surface a recoverable error!
            let owner0_gen2 = OutputOwner::Cell {
                id: "row-0".into(),
                generation: 2,
            };
            let tok0_fail = Arc::new(());
            book.outputs.insert(
                owner0_gen2.clone(),
                LoadedOutput {
                    pending: Some(tok0_fail.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &owner0_gen2,
                &tok0_fail,
                Err(anyhow::anyhow!("transient output read timeout")),
                w,
                cx,
            );
            assert!(
                book.widgets.is_owner_failed(&owner0_gen2),
                "failed output read must move owner into explicit unverified_widget_owners set"
            );
            assert!(book.is_widget_awaiting_reconnect_verification("w_1"));
            assert!(book.output_owner_has_error(&owner0_gen2));
            assert!(book.message.is_some());

            // 2. Output #2 (row-1 gen 2) read SUCCEEDS -> triggers retry pass that flushes ONLY
            //    verified `w_2`, NEVER releasing unverified `w_1`!
            let owner1_gen2 = OutputOwner::Cell {
                id: "row-1".into(),
                generation: 2,
            };
            let tok1_ok = Arc::new(());
            book.outputs.insert(
                owner1_gen2.clone(),
                LoadedOutput {
                    pending: Some(tok1_ok.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(&owner1_gen2, &tok1_ok, Ok(vec![widget_out("w_2")]), w, cx);
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_2".to_owned(), serde_json::json!(true))][..]),
                "sibling output succeeding must flush ONLY verified w_2 and keep failed w_1 blocked"
            );
            assert!(book.widgets.is_owner_failed(&owner0_gen2));
            assert!(book.widgets.has_pending_update("w_1"));

            // Even triggering another update on `w_1` while unverified keeps it blocked!
            book.send_widget_update("w_1".into(), serde_json::json!(false), w, cx);
            assert_eq!(book.widgets.test_dispatched_requests.len(), 1);

            // 3. Subsequent retry read of Output #1 SUCCEEDS confirming `w_1` still exists ->
            //    clears `unverified_widget_owners` and flushes `w_1` ONCE with latest value!
            book.retry_failed_output(
                OutputRange {
                    owner: owner0_gen2.clone(),
                    count: 1,
                },
                w,
                cx,
            );
            let tok0_ok = Arc::new(());
            book.outputs.insert(
                owner0_gen2.clone(),
                LoadedOutput {
                    pending: Some(tok0_ok.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(&owner0_gen2, &tok0_ok, Ok(vec![widget_out("w_1")]), w, cx);
            assert!(!book.widgets.is_owner_failed(&owner0_gen2));
            assert!(!book.is_widget_awaiting_reconnect_verification("w_1"));
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(
                    &[
                        ("w_2".to_owned(), serde_json::json!(true)),
                        ("w_1".to_owned(), serde_json::json!(false)),
                    ][..]
                )
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn resume_generation_rejects_stale_status_probe_and_mirrors_higher_target_guard_on_kernel_change(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::Output;

    cx.update(gpui_kit::init);
    let path = PathBuf::from("/tmp/resume-gen.tb");
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(Some(path.clone()), cx);
        book.test_connected_override = true;
        let mut snap = many_cells(2);
        snap.id = "sess-resume-gen".into();
        snap.path = Some(path.clone());
        snap.event = 10;
        snap.kernel_generation = 0;
        book.receive_with_kernel_generation(snap, 0, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            let widget_out = |widget_id: &str| {
                let mut data = std::collections::BTreeMap::new();
                data.insert(
                    "application/vnd.turbobook.widget+json".to_owned(),
                    serde_json::json!({
                        "widget_id": widget_id,
                        "kind": "checkbox",
                        "label": widget_id,
                        "value": false
                    })
                    .to_string(),
                );
                PresentedOutput::prepare(Output {
                    kind: "display_data".into(),
                    data,
                    ..Default::default()
                })
            };
            prove_cell_run_in_current_kernel(book, "row-0", "run-w_del");
            let owner0 = OutputOwner::Cell {
                id: "row-0".into(),
                generation: 1,
            };
            book.cell_outputs.insert(
                "row-0".into(),
                OutputRange {
                    owner: owner0.clone(),
                    count: 1,
                },
            );
            let tok = Arc::new(());
            book.outputs.insert(
                owner0.clone(),
                LoadedOutput {
                    pending: Some(tok.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(&owner0, &tok, Ok(vec![widget_out("w_del")]), w, cx);

            // Queue pending widget update while disconnected at event 10.
            book.widgets.test_connected_sink = None;
            book.send_widget_update("w_del".into(), serde_json::json!(true), w, cx);
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets.test_dispatched_requests.clear();
            let conn_gen_before = book.generation;

            // 1. Resume #1 at event 10 -> starts status probe #1 (delayed!).
            book.stream_frame(
                Ok(ReceivedFrame::reconnected(StreamFrame::Resumed(Cursor {
                    session: "sess-resume-gen".into(),
                    sequence: 10,
                }))),
                w,
                cx,
            );
            let gen_1 = book.reconnect.probe_generation();
            assert_eq!(book.generation, conn_gen_before);

            // Event 11 arrives advancing state.event -> 11.
            book.apply_change_with_kernel_generation(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-resume-gen".into(),
                        sequence: 11,
                    },
                    kind: "noop".into(),
                    actor: None,
                    state: None,
                    cell: None,
                    run: None,
                    edit: None,
                },
                None,
                w,
                cx,
            );
            assert_eq!(book.state.as_ref().unwrap().event, 11);

            // 2. Resume #2 arrives (event 12 CellChange::Delete is queued on server!) ->
            //    `resume_generation` advances WITHOUT changing `connection_generation`!
            book.stream_frame(
                Ok(ReceivedFrame::reconnected(StreamFrame::Resumed(Cursor {
                    session: "sess-resume-gen".into(),
                    sequence: 11,
                }))),
                w,
                cx,
            );
            let gen_2 = book.reconnect.probe_generation();
            assert!(gen_2 > gen_1);
            assert_eq!(book.generation, conn_gen_before);

            // 3. Stale status probe #1 (from Resume #1, event 10 <= 11!) arrives BEFORE probe #2 ->
            //    MUST be rejected BEFORE touching replay state or flushing `w_del`!
            book.finish_resumed_status_reply(
                "sess-resume-gen",
                gen_1,
                NotebookStatusProbe {
                    id: "sess-resume-gen".into(),
                    path: Some(path.clone()),
                    path_digest: None,
                    event: 10,
                    kernel_generation: 0,
                    drive_state: DriveSyncServerState::from_in_flight(false),
                },
                w,
                cx,
            );
            assert!(
                book.is_resumed_widget_replay_pending(),
                "stale Resume #1 status reply must NOT complete Resume #2 replay"
            );
            assert!(
                book.widgets.test_dispatched_requests.is_empty(),
                "stale Resume #1 status reply must NOT flush pending widget update before event 12 deletion"
            );

            // 4. Resume #2 status reply arrives confirming event 12 -> stays waiting for event 12!
            book.finish_resumed_status_reply(
                "sess-resume-gen",
                gen_2,
                NotebookStatusProbe {
                    id: "sess-resume-gen".into(),
                    path: Some(path.clone()),
                    path_digest: None,
                    event: 12,
                    kernel_generation: 0,
                    drive_state: DriveSyncServerState::from_in_flight(false),
                },
                w,
                cx,
            );
            assert!(book.is_resumed_widget_replay_pending());
            assert!(book.widgets.test_dispatched_requests.is_empty());

            // Event 12 deletes row-0 -> `w_del` pruned with ZERO dispatches!
            book.apply_change_with_kernel_generation(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-resume-gen".into(),
                        sequence: 12,
                    },
                    kind: "cell_deleted".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Delete { id: "row-0".into() }),
                    run: None,
                    edit: None,
                },
                None,
                w,
                cx,
            );
            assert!(!book.is_resumed_widget_replay_pending());
            assert!(!book.widgets.has_widget_owner("w_del"));
            assert!(book.widgets.test_dispatched_requests.is_empty());

            // 5. `#278` symmetry note: `status_event == current_event && kernel_changed` MUST
            //    mirror `higher_target_armed` and NOT prematurely clear replay/deferred pull!
            let _ = book
                .begin_pending_destructive_drive_pull(cx)
                .expect("start pull");
            book.disconnect_session();
            book.stream_frame(
                Ok(ReceivedFrame::reconnected(StreamFrame::Resumed(Cursor {
                    session: "sess-resume-gen".into(),
                    sequence: 12,
                }))),
                w,
                cx,
            );
            let gen_3 = book.reconnect.probe_generation();
            // Higher-sequence status probe arms target 14 with deferred pull reconciliation.
            book.finish_resumed_status_reply(
                "sess-resume-gen",
                gen_3,
                NotebookStatusProbe {
                    id: "sess-resume-gen".into(),
                    path: Some(path.clone()),
                    path_digest: None,
                    event: 14,
                    kernel_generation: 0,
                    drive_state: DriveSyncServerState::from_in_flight(false),
                },
                w,
                cx,
            );
            assert!(book.is_resumed_widget_replay_pending());
            assert!(book.has_pending_destructive_pull());

            // Now a same-generation reply at `event == current_event (12)` with `kernel_changed`
            // arrives while target 14 is already armed -> MUST NOT clear replay or reconcile pull early!
            book.finish_resumed_status_reply(
                "sess-resume-gen",
                gen_3,
                NotebookStatusProbe {
                    id: "sess-resume-gen".into(),
                    path: Some(path.clone()),
                    path_digest: None,
                    event: 12,
                    kernel_generation: 1,
                    drive_state: DriveSyncServerState::from_in_flight(false),
                },
                w,
                cx,
            );
            assert!(
                book.is_resumed_widget_replay_pending(),
                "status_event == current_event with kernel_changed must respect higher_target_armed"
            );
            assert_eq!(book.kernel_generation, Some(0));
            assert!(book.has_pending_destructive_pull());
        })
        .unwrap();
}

#[gpui_kit::test]
fn resumed_subscription_with_live_widgets_and_zero_pending_updates_blocks_interactions_until_replay_confirms(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::Output;

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.test_connected_override = true;
        let mut snap = many_cells(2);
        snap.id = "sess-live-zero-pending".into();
        snap.event = 5;
        snap.kernel_generation = 0;
        book.receive_with_kernel_generation(snap, 0, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            let make_widget_out = |widget_id: &str, kind: &str, val: serde_json::Value| {
                let mut data = std::collections::BTreeMap::new();
                data.insert(
                    "application/vnd.turbobook.widget+json".to_owned(),
                    serde_json::json!({
                        "widget_id": widget_id,
                        "kind": kind,
                        "label": widget_id,
                        "value": val
                    })
                    .to_string(),
                );
                PresentedOutput::prepare(Output {
                    kind: "display_data".into(),
                    data,
                    ..Default::default()
                })
            };

            for (cell_id, widget_id, kind, val) in [
                ("row-0", "w_cb", "checkbox", serde_json::json!(false)),
                ("row-1", "w_in", "input", serde_json::json!("init")),
            ] {
                prove_cell_run_in_current_kernel(book, cell_id, &format!("run-{widget_id}"));
                let owner = OutputOwner::Cell {
                    id: cell_id.into(),
                    generation: 1,
                };
                book.cell_outputs.insert(
                    cell_id.into(),
                    OutputRange {
                        owner: owner.clone(),
                        count: 1,
                    },
                );
                let tok = Arc::new(());
                book.outputs.insert(
                    owner.clone(),
                    LoadedOutput {
                        pending: Some(tok.clone()),
                        requested: 1,
                        ..Default::default()
                    },
                );
                book.complete_output(&owner, &tok, Ok(vec![make_widget_out(widget_id, kind, val)]), w, cx);
            }

            // Confirm ZERO pending / in-flight / failed updates before resume!
            assert!(!book.widgets.has_reconnect_work());
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets.test_dispatched_requests.clear();

            // Resume with live widgets and ZERO pending updates -> MUST start replay protection!
            book.stream_frame(
                Ok(ReceivedFrame::reconnected(StreamFrame::Resumed(Cursor {
                    session: "sess-live-zero-pending".into(),
                    sequence: 5,
                }))),
                w,
                cx,
            );
            assert!(
                book.is_resumed_widget_replay_pending(),
                "StreamFrame::Resumed must start replay protection whenever live widgets exist, even with 0 pending updates"
            );

            // User clicks checkbox AND edits input while queued event 6 deletion is delayed!
            book.send_widget_update("w_cb".into(), serde_json::json!(true), w, cx);
            book.schedule_widget_update("w_in".into(), serde_json::json!("edited"), w, cx);
            assert!(
                book.widgets.test_dispatched_requests.is_empty(),
                "checkbox click during resumed replay must be queued, not dispatched before deletion"
            );
        })
        .unwrap();

    // Advance past 80ms input debounce timer while replay is still active.
    cx.background_executor
        .advance_clock(Duration::from_millis(120));
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            assert!(
                book.widgets.test_dispatched_requests.is_empty(),
                "debounced input edit during resumed replay must stay queued until status confirms"
            );
            // Status probe confirms server is at event 6.
            let mut snap_6 = book.state.clone().unwrap();
            snap_6.event = 6;
            book.finish_resumed_snapshot_reply(
                "sess-live-zero-pending",
                snap_6,
                0,
                DriveSyncServerState::from_in_flight(false),
                w,
                cx,
            );
            assert!(book.widgets.test_dispatched_requests.is_empty());

            // Event 6 deletes row-0 -> `w_cb` is pruned and NEVER sent; surviving `w_in` flushes ONCE!
            book.apply_change_with_kernel_generation(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-live-zero-pending".into(),
                        sequence: 6,
                    },
                    kind: "cell_deleted".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Delete { id: "row-0".into() }),
                    run: None,
                    edit: None,
                },
                None,
                w,
                cx,
            );
            assert!(!book.is_resumed_widget_replay_pending());
            assert!(!book.widgets.has_widget_owner("w_cb"));
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_in".to_owned(), serde_json::json!("edited"))][..]),
                "only surviving widget interaction may flush after replay confirms"
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn four_consecutive_status_probe_failures_trigger_fresh_subscription_recovery_and_visible_retry(
    cx: &mut TestAppContext,
) {
    use gpui_kit::{base::Root, test::TestWindowExt as _};
    use turbobook::protocol::{CellState, Output, Projection};

    cx.update(gpui_kit::init);
    let mut book_entity: Option<Entity<Notebook>> = None;
    let window = cx.add_window(|w, cx| {
        let book = cx.new(|cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.test_connected_override = true;
            let mut snap = many_cells(1);
            snap.id = "sess-large-status".into();
            snap.event = 5;
            snap.kernel_generation = 0;
            book.receive_with_kernel_generation(snap, 0, w, cx);
            book
        });
        book_entity = Some(book.clone());
        Root::new(book, w, cx)
    });
    let book = book_entity.unwrap();
    cx.run_until_parked();

    let probe_gen = cx
        .update_window(window.into(), |_, w, cx| {
            book.update(cx, |book, cx| {
                prove_cell_run_in_current_kernel(book, "row-0", "run-w_big");
                let owner0 = OutputOwner::Cell {
                    id: "row-0".into(),
                    generation: 1,
                };
                book.cell_outputs.insert(
                    "row-0".into(),
                    OutputRange {
                        owner: owner0.clone(),
                        count: 1,
                    },
                );
                let mut data = std::collections::BTreeMap::new();
                data.insert(
                    "application/vnd.turbobook.widget+json".to_owned(),
                    serde_json::json!({
                        "widget_id": "w_big",
                        "kind": "checkbox",
                        "label": "Big",
                        "value": false
                    })
                    .to_string(),
                );
                let tok = Arc::new(());
                book.outputs.insert(
                    owner0.clone(),
                    LoadedOutput {
                        pending: Some(tok.clone()),
                        requested: 1,
                        ..Default::default()
                    },
                );
                book.complete_output(
                    &owner0,
                    &tok,
                    Ok(vec![PresentedOutput::prepare(Output {
                        kind: "display_data".into(),
                        data,
                        ..Default::default()
                    })]),
                    w,
                    cx,
                );
                book.widgets.test_connected_sink = Some(Vec::new());
                book.widgets.test_dispatched_requests.clear();
                book.test_status_probe_requests.clear();

                // Enter resumed replay -> triggers attempt 0 status probe.
                book.stream_frame(
                    Ok(ReceivedFrame::reconnected(StreamFrame::Resumed(Cursor {
                        session: "sess-large-status".into(),
                        sequence: 5,
                    }))),
                    w,
                    cx,
                );
                book.send_widget_update("w_big".into(), serde_json::json!(true), w, cx);
                assert!(book.is_resumed_widget_replay_pending());
                assert_eq!(book.test_status_probe_requests.len(), 1);
                assert_eq!(book.test_status_probe_requests[0].2, 0);
                book.reconnect.probe_generation()
            })
        })
        .unwrap();

    // Simulate 4 consecutive status probe failures (attempts 0, 1, 2, 3)!
    for (attempt, backoff_ms) in [(0u8, 260u64), (1, 520), (2, 1020)] {
        cx.update_window(window.into(), |_, w, cx| {
            book.update(cx, |book, cx| {
                book.handle_resumed_status_probe_failure(
                    "sess-large-status".into(),
                    probe_gen,
                    attempt,
                    &anyhow::anyhow!("frame exceeds 64 MiB limit"),
                    w,
                    cx,
                );
                assert_eq!(book.test_subscription_recovery_attempts, 0);
            });
        })
        .unwrap();
        cx.background_executor
            .advance_clock(Duration::from_millis(backoff_ms));
        cx.run_until_parked();
    }

    // Verify attempts 0, 1, 2, 3 were all requested, then fail attempt 3 (4th consecutive failure)!
    cx.update_window(window.into(), |_, w, cx| {
        book.update(cx, |book, cx| {
            assert_eq!(book.test_status_probe_requests.len(), 4);
            assert_eq!(book.test_status_probe_requests[3].2, 3);
            book.handle_resumed_status_probe_failure(
                "sess-large-status".into(),
                probe_gen,
                3,
                &anyhow::anyhow!("frame exceeds 64 MiB limit"),
                w,
                cx,
            );
            assert_eq!(
                book.test_subscription_recovery_attempts, 1,
                "4 consecutive status probe failures must trigger automatic fresh-subscription recovery"
            );
            // If fresh-subscription recovery ALSO fails, surface a visible Retry banner!
            let conn_gen = book.generation;
            book.finish_fresh_subscription_recovery(
                "sess-large-status",
                conn_gen,
                probe_gen,
                Err(anyhow::anyhow!("transient subscribe failure")),
                w,
                cx,
            );
            assert!(book.reconnect.recovery_error().is_some());
            assert!(book.widgets.test_dispatched_requests.is_empty());
        });

        w.render_frame(cx);
        let retry_btn = w.find("retry-status-recovery");
        assert_eq!(retry_btn.label(), Some("Retry"));

        // Clicking Retry clears the error, bumps resume_generation, and issues a fresh status probe!
        let gen_before_retry = book.read(cx).reconnect.probe_generation();
        w.click("retry-status-recovery", cx);
        book.update(cx, |book, cx| {
            assert!(book.reconnect.recovery_error().is_none());
            assert!(book.reconnect.probe_generation() > gen_before_retry);
            assert_eq!(book.test_status_probe_requests.len(), 5);
            assert_eq!(book.test_status_probe_requests[4].2, 0);

            // When the fresh subscription's complete `Projection` arrives, replay clears and
            // surviving unchanged `w_big` flushes its queued update!
            let proj = Projection {
                cursor: Cursor {
                    session: "sess-large-status".into(),
                    sequence: 6,
                },
                state: test_projection_session_state(1, 1),
                cells: vec![CellState {
                    id: "row-0".into(),
                    kind: CellKind::Code,
                    source: "cb".into(),
                    revision: 1,
                    result_revision: Some(1),
                    result_actor: None,
                    previous_session: false,
                    exec_count: None,
                    exec_ms: None,
                    collapsed: false,
                    output_collapsed: false,
                    sql_connection: None,
                    sql_into: None,
                    cell_view: None,
                    outputs: OutputRange {
                        owner: OutputOwner::Cell {
                            id: "row-0".into(),
                            generation: 1,
                        },
                        count: 1,
                    },
                }],
                runs: vec![completed_cell_run_state("run-w_big", "row-0", 1, Some(0))],
            };
            book.stream_frame(
                Ok(ReceivedFrame::reconnected(StreamFrame::Projection(
                    Box::new(proj),
                ))),
                w,
                cx,
            );
            assert!(!book.is_resumed_widget_replay_pending());
            assert!(book.reconnect.recovery_error().is_none());
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_big".to_owned(), serde_json::json!(true))][..])
            );
        });
    })
    .unwrap();
}

#[gpui_kit::test]
fn same_session_projection_completing_resumed_replay_flushes_verified_pending_updates(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::{CellState, Output, Projection};

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.test_connected_override = true;
        let mut snap = many_cells(2);
        snap.id = "sess-proj-flush".into();
        snap.event = 10;
        snap.kernel_generation = 0;
        book.receive_with_kernel_generation(snap, 0, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            let make_input_out = |widget_id: &str| {
                let mut data = std::collections::BTreeMap::new();
                data.insert(
                    "application/vnd.turbobook.widget+json".to_owned(),
                    serde_json::json!({
                        "widget_id": widget_id,
                        "kind": "input",
                        "label": widget_id,
                        "value": "init"
                    })
                    .to_string(),
                );
                PresentedOutput::prepare(Output {
                    kind: "display_data".into(),
                    data,
                    ..Default::default()
                })
            };

            for (cell_id, widget_id) in [("row-0", "w_keep"), ("row-1", "w_changed")] {
                prove_cell_run_in_current_kernel(book, cell_id, &format!("run-{widget_id}"));
                let owner = OutputOwner::Cell {
                    id: cell_id.into(),
                    generation: 1,
                };
                book.cell_outputs.insert(
                    cell_id.into(),
                    OutputRange {
                        owner: owner.clone(),
                        count: 1,
                    },
                );
                let tok = Arc::new(());
                book.outputs.insert(
                    owner.clone(),
                    LoadedOutput {
                        pending: Some(tok.clone()),
                        requested: 1,
                        ..Default::default()
                    },
                );
                book.complete_output(&owner, &tok, Ok(vec![make_input_out(widget_id)]), w, cx);
            }
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets.test_dispatched_requests.clear();

            // 1. Auto-reconnect emits `StreamFrame::Resumed` (consuming `reconnected = true`).
            book.stream_frame(
                Ok(ReceivedFrame::reconnected(StreamFrame::Resumed(Cursor {
                    session: "sess-proj-flush".into(),
                    sequence: 10,
                }))),
                w,
                cx,
            );
            assert!(book.is_resumed_widget_replay_pending());

            // 2. User edits both inputs during replay; 80ms debounce expires while replay is active!
            book.schedule_widget_update("w_keep".into(), serde_json::json!("typed_keep"), w, cx);
            book.schedule_widget_update(
                "w_changed".into(),
                serde_json::json!("typed_changed"),
                w,
                cx,
            );
        })
        .unwrap();

    cx.background_executor
        .advance_clock(Duration::from_millis(120));
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            assert!(book.widgets.test_dispatched_requests.is_empty());
            assert!(!book.widgets.has_debounce_task("w_keep"));
            assert!(book.widgets.has_pending_update("w_keep"));

            // 3. Unrelated cell split forces server to send complete `Projection` with
            //    `reconnected == false` (since `Resumed` already consumed the reconnect flag)!
            //    `row-0` is unchanged (gen 1, count 1); `row-1` changed (gen 2, count 1).
            let proj = Projection {
                cursor: Cursor {
                    session: "sess-proj-flush".into(),
                    sequence: 12,
                },
                state: test_projection_session_state(3, 2),
                cells: vec![
                    CellState {
                        id: "row-0".into(),
                        kind: CellKind::Code,
                        source: "cell 0".into(),
                        revision: 1,
                        result_revision: Some(1),
                        result_actor: None,
                        previous_session: false,
                        exec_count: None,
                        exec_ms: None,
                        collapsed: false,
                        output_collapsed: false,
                        sql_connection: None,
                        sql_into: None,
                        cell_view: None,
                        outputs: OutputRange {
                            owner: OutputOwner::Cell {
                                id: "row-0".into(),
                                generation: 1,
                            },
                            count: 1,
                        },
                    },
                    CellState {
                        id: "row-1".into(),
                        kind: CellKind::Code,
                        source: "cell 1 split".into(),
                        revision: 2,
                        result_revision: Some(1),
                        result_actor: None,
                        previous_session: false,
                        exec_count: None,
                        exec_ms: None,
                        collapsed: false,
                        output_collapsed: false,
                        sql_connection: None,
                        sql_into: None,
                        cell_view: None,
                        outputs: OutputRange {
                            owner: OutputOwner::Cell {
                                id: "row-1".into(),
                                generation: 2,
                            },
                            count: 1,
                        },
                    },
                    CellState {
                        id: "row-2".into(),
                        kind: CellKind::Code,
                        source: "split tail".into(),
                        revision: 1,
                        result_revision: None,
                        result_actor: None,
                        previous_session: false,
                        exec_count: None,
                        exec_ms: None,
                        collapsed: false,
                        output_collapsed: false,
                        sql_connection: None,
                        sql_into: None,
                        cell_view: None,
                        outputs: OutputRange {
                            owner: OutputOwner::Cell {
                                id: "row-2".into(),
                                generation: 1,
                            },
                            count: 0,
                        },
                    },
                ],
                runs: vec![
                    completed_cell_run_state("run-w_keep", "row-0", 1, Some(0)),
                    completed_cell_run_state("run-w_changed", "row-1", 1, Some(0)),
                ],
            };
            book.stream_frame(
                Ok(ReceivedFrame::new(StreamFrame::Projection(Box::new(proj)))),
                w,
                cx,
            );
            assert!(!book.is_resumed_widget_replay_pending());
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_keep".to_owned(), serde_json::json!("typed_keep"))][..]),
                "same-session Projection (reconnected=false) completing resumed replay MUST flush unchanged widget w_keep"
            );
            assert!(
                book.widgets.has_pending_update("w_changed"),
                "changed widget owner must stay blocked until output hydration verifies it"
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn multi_owner_widget_exposes_verification_error_and_retry_directly_on_visible_widget(
    cx: &mut TestAppContext,
) {
    use gpui_kit::{base::Root, test::TestWindowExt as _};
    use turbobook::protocol::{Actor, Output};

    cx.update(gpui_kit::init);
    let actor = Actor {
        id: "u1".into(),
        kind: ActorKind::Mac,
    };
    let mut book_entity: Option<Entity<Notebook>> = None;
    let window = cx.add_window(|w, cx| {
        let book = cx.new(|cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.test_connected_override = true;
            let mut snap = many_cells(2);
            snap.id = "sess-multi-owner".into();
            snap.event = 10;
            snap.kernel_generation = 0;
            snap.cells[0].result_revision = Some(1);
            snap.cells[0].result_actor = Some(actor.clone());
            snap.cells[1].result_revision = Some(1);
            snap.cells[1].result_actor = Some(actor.clone());
            book.receive_with_kernel_generation(snap, 0, w, cx);
            book.enter_now("row-0", false, false, w, cx);
            book
        });
        book_entity = Some(book.clone());
        Root::new(book, w, cx)
    });
    let book = book_entity.unwrap();
    cx.run_until_parked();

    let checkbox_out = || {
        let mut data = std::collections::BTreeMap::new();
        data.insert(
            "application/vnd.turbobook.widget+json".to_owned(),
            serde_json::json!({
                "widget_id": "w_multi",
                "kind": "checkbox",
                "label": "Shared Checkbox",
                "value": false
            })
            .to_string(),
        );
        PresentedOutput::prepare(Output {
            kind: "display_data".into(),
            data,
            ..Default::default()
        })
    };

    let owner_cell0 = OutputOwner::Cell {
        id: "row-0".into(),
        generation: 2,
    };
    let owner_cell1 = OutputOwner::Cell {
        id: "row-1".into(),
        generation: 2,
    };
    let owner_live_run = OutputOwner::Run {
        id: "run-live".into(),
    };

    cx.update_window(window.into(), |_, w, cx| {
        book.update(cx, |book, cx| {
            // Register explicit widget ID `"w_multi"` across:
            // 1. Visible live run output `run-live` (SUCCEEDS — rendered in `row-0`!),
            // 2. Hidden previous cell output `row-0` gen 2 (FAILS -> unverified!),
            // 3. Another cell output `row-1` gen 2 (FAILS -> unverified!).
            book.state.as_mut().unwrap().active = Some("run-live".into());
            book.upsert_run_with_kernel_generation(
                RunState {
                    id: "run-live".into(),
                    cell: Some("row-0".into()),
                    revision: Some(1),
                    source: "cb".into(),
                    actor: actor.clone(),
                    started: true,
                    outcome: None,
                    outputs: OutputRange {
                        owner: owner_live_run.clone(),
                        count: 1,
                    },
                    duration_ms: None,
                    kernel_generation: Some(0),
                },
                false,
                Some(0),
            );
            book.cell_outputs.insert(
                "row-0".into(),
                OutputRange {
                    owner: owner_cell0.clone(),
                    count: 1,
                },
            );
            book.cell_outputs.insert(
                "row-1".into(),
                OutputRange {
                    owner: owner_cell1.clone(),
                    count: 1,
                },
            );
            prove_cell_run_in_current_kernel(book, "row-1", "run-row1");

            // Live run output succeeds -> registers `"w_multi"` visibly.
            let tok_live = Arc::new(());
            book.outputs.insert(
                owner_live_run.clone(),
                LoadedOutput {
                    pending: Some(tok_live.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(&owner_live_run, &tok_live, Ok(vec![checkbox_out()]), w, cx);

            // Both hidden cell outputs ALSO own `"w_multi"` and failed verification!
            for hidden_owner in [&owner_cell0, &owner_cell1] {
                book.widgets
                    .record_widget_owner("w_multi".into(), hidden_owner.clone());
                book.widgets
                    .mark_owner_pending_hydration(hidden_owner.clone());
                let tok_fail = Arc::new(());
                book.outputs.insert(
                    hidden_owner.clone(),
                    LoadedOutput {
                        pending: Some(tok_fail.clone()),
                        requested: 1,
                        ..Default::default()
                    },
                );
                book.complete_output(
                    hidden_owner,
                    &tok_fail,
                    Err(anyhow::anyhow!("hidden owner read timeout")),
                    w,
                    cx,
                );
            }
            assert!(book.widgets.is_owner_failed(&owner_cell0));
            assert!(book.widgets.is_owner_failed(&owner_cell1));
            assert!(book.widget_verification_error("w_multi").is_some());

            // User clicks the visible widget -> stays blocked while hidden owners are unverified!
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets.test_dispatched_requests.clear();
            book.send_widget_update("w_multi".into(), serde_json::json!(true), w, cx);
            assert!(book.widgets.test_dispatched_requests.is_empty());
        });

        // Render the visible live-run widget -> verification error + Retry button MUST appear
        // directly on the visible widget control!
        w.render_frame(cx);
        let retry_id = (
            gpui_kit::ElementId::from("widget-verify-retry"),
            gpui_kit::SharedString::from("w_multi"),
        );
        let retry_btn = w.find(retry_id.clone());
        assert_eq!(retry_btn.label(), Some("Retry"));

        // Clicking Retry directly on the visible widget re-fetches ALL unresolved output owners
        // for `"w_multi"` while keeping updates blocked until EVERY owner verifies!
        book.update(cx, |book, _| book.test_retried_output_owners.clear());
        w.click(retry_id, cx);
        book.update(cx, |book, cx| {
            assert_eq!(book.test_retried_output_owners.len(), 2);
            assert!(book.test_retried_output_owners.contains(&owner_cell0));
            assert!(book.test_retried_output_owners.contains(&owner_cell1));
            assert!(book.widgets.test_dispatched_requests.is_empty());

            // Verify owner #1 (1 of 2) -> updates STILL blocked until owner #2 also verifies!
            let tok0 = Arc::new(());
            book.outputs.insert(
                owner_cell0.clone(),
                LoadedOutput {
                    pending: Some(tok0.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(&owner_cell0, &tok0, Ok(vec![checkbox_out()]), w, cx);
            assert!(book.is_widget_awaiting_reconnect_verification("w_multi"));
            assert!(book.widget_verification_error("w_multi").is_some());
            assert!(book.widgets.test_dispatched_requests.is_empty());

            // Verify owner #2 (2 of 2) -> clears verification error & flushes `"w_multi"` ONCE!
            let tok1 = Arc::new(());
            book.outputs.insert(
                owner_cell1.clone(),
                LoadedOutput {
                    pending: Some(tok1.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(&owner_cell1, &tok1, Ok(vec![checkbox_out()]), w, cx);
            assert!(!book.is_widget_awaiting_reconnect_verification("w_multi"));
            assert!(book.widget_verification_error("w_multi").is_none());
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_multi".to_owned(), serde_json::json!(true))][..])
            );
        });
    })
    .unwrap();
}

#[gpui_kit::test]
fn result_inspector_space_matches_cell_current_output_after_clear_and_drive_pull(
    cx: &mut TestAppContext,
) {
    use gpui_kit::{base::Root, test::TestWindowExt as _};
    use turbobook::protocol::{Actor, CellState, Outcome, Output, Projection};

    cx.update(gpui_kit::init);
    let actor = Actor {
        id: "u1".into(),
        kind: ActorKind::Mac,
    };
    let mut book_entity: Option<Entity<Notebook>> = None;
    let window = cx.add_window(|w, cx| {
        let book = cx.new(|cx| {
            let mut book = Notebook::unconnected(None, cx);
            let mut snap = many_cells(2);
            snap.id = "sess-inspector-parity".into();
            snap.event = 1;
            snap.kernel_generation = 0;
            snap.cells[0].revision = 1;
            snap.cells[0].result_revision = Some(1);
            snap.cells[0].result_actor = Some(actor.clone());
            snap.cells[1].revision = 1;
            snap.cells[1].result_revision = Some(1);
            snap.cells[1].result_actor = Some(actor.clone());
            book.receive_with_kernel_generation(snap, 0, w, cx);
            book
        });
        book_entity = Some(book.clone());
        Root::new(book, w, cx)
    });
    let book = book_entity.unwrap();
    cx.run_until_parked();

    let checkbox_out = |widget_id: &str| {
        let mut data = std::collections::BTreeMap::new();
        data.insert(
            "application/vnd.turbobook.widget+json".to_owned(),
            serde_json::json!({
                "widget_id": widget_id,
                "kind": "checkbox",
                "label": widget_id,
                "value": false
            })
            .to_string(),
        );
        PresentedOutput::prepare(Output {
            kind: "display_data".into(),
            data,
            ..Default::default()
        })
    };

    cx.update_window(window.into(), |_, w, cx| {
        book.update(cx, |book, cx| {
            // 1. Run checkbox on row-0 (run-0) and row-1 (run-1).
            for (cell_id, run_id, widget_id) in [
                ("row-0", "run-0", "w_cleared"),
                ("row-1", "run-1", "w_pre_pull"),
            ] {
                let run_owner = OutputOwner::Run { id: run_id.into() };
                let cell_owner = OutputOwner::Cell {
                    id: cell_id.into(),
                    generation: 1,
                };
                book.upsert_run_with_kernel_generation(
                    RunState {
                        id: run_id.into(),
                        cell: Some(cell_id.into()),
                        revision: Some(1),
                        source: "cb".into(),
                        actor: actor.clone(),
                        started: true,
                        outcome: Some(Outcome::Succeeded),
                        outputs: OutputRange {
                            owner: run_owner.clone(),
                            count: 1,
                        },
                        duration_ms: Some(5),
                        kernel_generation: Some(0),
                    },
                    false,
                    Some(0),
                );
                book.cell_outputs.insert(
                    cell_id.into(),
                    OutputRange {
                        owner: cell_owner,
                        count: 1,
                    },
                );
                let tok = Arc::new(());
                book.outputs.insert(
                    run_owner.clone(),
                    LoadedOutput {
                        pending: Some(tok.clone()),
                        requested: 1,
                        ..Default::default()
                    },
                );
                book.complete_output(&run_owner, &tok, Ok(vec![checkbox_out(widget_id)]), w, cx);
                assert_eq!(
                    book.result_range(cell_id),
                    Some(OutputRange {
                        owner: run_owner.clone(),
                        count: 1,
                    })
                );
                assert_eq!(book.result_range(cell_id), book.current_cell_output_range(cell_id));
            }
            assert!(book.widgets.has_widget_owner("w_cleared"));
            assert!(book.widgets.has_widget_owner("w_pre_pull"));

            // 2. Repro A: Clear cell output on row-0 -> `cell.outputs.count = 0`,
            //    `result_revision = None`, `result_actor = None` while historical `run-0` stays in Activity!
            book.apply_change_with_kernel_generation(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-inspector-parity".into(),
                        sequence: 2,
                    },
                    kind: "output_cleared".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Upsert {
                        index: 0,
                        cell: CellState {
                            id: "row-0".into(),
                            kind: CellKind::Code,
                            source: "cb".into(),
                            revision: 1,
                            result_revision: None,
                            result_actor: None,
                            previous_session: false,
                            exec_count: None,
                            exec_ms: None,
                            collapsed: false,
                            output_collapsed: false,
                            sql_connection: None,
                            sql_into: None,
                            cell_view: None,
                            outputs: OutputRange {
                                owner: OutputOwner::Cell {
                                    id: "row-0".into(),
                                    generation: 2,
                                },
                                count: 0,
                            },
                        },
                    }),
                    run: None,
                    edit: None,
                },
                None,
                w,
                cx,
            );
            assert!(!book.widgets.has_widget_owner("w_cleared"));
            assert!(
                book.runs.contains_key("run-0"),
                "historical run must remain accessible in Activity"
            );
            assert_eq!(
                book.current_cell_output_range("row-0"),
                None,
                "cleared cell must have no current output range"
            );
            assert_eq!(
                book.result_range("row-0"),
                None,
                "Space result inspector must match cell and NOT open cleared historical run-0"
            );

            // Press Space on row-0 and render inspector -> MUST NOT restore `w_cleared`!
            book.active = "row-0".into();
            book.inspect(Inspector::Output("row-0".into()), w, cx);
        });
        w.render_frame(cx);
        book.update(cx, |book, cx| {
            assert!(
                !book.widgets.has_widget_owner("w_cleared"),
                "opening Space result inspector after Clear Output must NOT re-register cleared widget"
            );
            assert!(!book.outputs.contains_key(&OutputOwner::Run { id: "run-0".into() }));
            book.dismiss_inspector(w, cx);

            // 3. Repro B: Drive pull replaces row-1 with saved Drive result (`previous_session = true`,
            //    gen 2, count 1) while historical `run-1` remains in Activity!
            let pulled_cell1_range = OutputRange {
                owner: OutputOwner::Cell {
                    id: "row-1".into(),
                    generation: 2,
                },
                count: 1,
            };
            let proj = Projection {
                cursor: Cursor {
                    session: "sess-inspector-parity".into(),
                    sequence: 3,
                },
                state: test_projection_session_state(2, 2),
                cells: vec![
                    CellState {
                        id: "row-0".into(),
                        kind: CellKind::Code,
                        source: "cb".into(),
                        revision: 1,
                        result_revision: None,
                        result_actor: None,
                        previous_session: true,
                        exec_count: None,
                        exec_ms: None,
                        collapsed: false,
                        output_collapsed: false,
                        sql_connection: None,
                        sql_into: None,
                        cell_view: None,
                        outputs: OutputRange {
                            owner: OutputOwner::Cell {
                                id: "row-0".into(),
                                generation: 3,
                            },
                            count: 0,
                        },
                    },
                    CellState {
                        id: "row-1".into(),
                        kind: CellKind::Code,
                        source: "pulled".into(),
                        revision: 2,
                        result_revision: Some(2),
                        result_actor: None,
                        previous_session: true,
                        exec_count: None,
                        exec_ms: None,
                        collapsed: false,
                        output_collapsed: false,
                        sql_connection: None,
                        sql_into: None,
                        cell_view: None,
                        outputs: pulled_cell1_range.clone(),
                    },
                ],
                runs: vec![
                    RunState {
                        id: "run-0".into(),
                        cell: Some("row-0".into()),
                        revision: Some(1),
                        source: "cb".into(),
                        actor: actor.clone(),
                        started: true,
                        outcome: Some(Outcome::Succeeded),
                        outputs: OutputRange {
                            owner: OutputOwner::Run { id: "run-0".into() },
                            count: 1,
                        },
                        duration_ms: Some(5),
                        kernel_generation: Some(0),
                    },
                    RunState {
                        id: "run-1".into(),
                        cell: Some("row-1".into()),
                        revision: Some(1),
                        source: "cb".into(),
                        actor: actor.clone(),
                        started: true,
                        outcome: Some(Outcome::Succeeded),
                        outputs: OutputRange {
                            owner: OutputOwner::Run { id: "run-1".into() },
                            count: 1,
                        },
                        duration_ms: Some(5),
                        kernel_generation: Some(0),
                    },
                ],
            };
            book.stream_frame(
                Ok(ReceivedFrame::new(StreamFrame::Projection(Box::new(proj)))),
                w,
                cx,
            );
            assert!(!book.widgets.has_widget_owner("w_pre_pull"));
            assert_eq!(book.result_range("row-0"), None);
            assert_eq!(
                book.current_cell_output_range("row-1"),
                Some(pulled_cell1_range.clone())
            );
            assert_eq!(
                book.result_range("row-1"),
                Some(pulled_cell1_range),
                "Space result inspector after Drive pull must select pulled saved cell output, NOT historical run-1"
            );

            // Press Space on row-1 and render inspector -> MUST NOT hydrate historical `run-1` or restore `w_pre_pull`!
            book.active = "row-1".into();
            book.inspect(Inspector::Output("row-1".into()), w, cx);
        });
        w.render_frame(cx);
        book.update(cx, |book, cx| {
            assert!(!book.widgets.has_widget_owner("w_pre_pull"));
            assert!(!book.outputs.contains_key(&OutputOwner::Run { id: "run-1".into() }));
            book.dismiss_inspector(w, cx);
        });
    })
    .unwrap();
}

#[gpui_kit::test]
fn fresh_subscription_recovery_checks_both_generations_and_preserves_actor_and_in_flight_replies(
    cx: &mut TestAppContext,
) {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::net::UnixListener;
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use turbobook::protocol::{CellState, Projection, SessionState};

    cx.executor().allow_parking();
    cx.update(gpui_kit::init);

    let dir = tempfile::tempdir().unwrap();
    let session_id = "fedcba9876543210fedcba9876543210";
    let sock_path = dir.path().join(format!("{session_id}.sock"));
    let listener = UnixListener::bind(&sock_path).unwrap();

    let attach_count = Arc::new(AtomicUsize::new(0));
    let draft_actors = Arc::new(Mutex::new(Vec::<String>::new()));
    let drive_actors = Arc::new(Mutex::new(Vec::<String>::new()));

    let attach_count_srv = Arc::clone(&attach_count);
    let draft_actors_srv = Arc::clone(&draft_actors);
    let drive_actors_srv = Arc::clone(&drive_actors);

    let demo_path = dir.path().join("demo.tb");
    let demo_path_srv = demo_path.clone();
    let make_proj = move |path: &Path, seq: u64, source: &str| Projection {
        cursor: Cursor {
            session: session_id.into(),
            sequence: seq,
        },
        state: SessionState {
            path: Some(path.to_path_buf()),
            python: PathBuf::from("python3"),
            lifetime: Lifetime::Editor,
            revision: seq,
            saved_revision: 1,
            drafts: Vec::new(),
            editor_count: 1,
            active: None,
            pending: Vec::new(),
            pause: None,
            unknown_runs: Vec::new(),
            recovery_available: false,
            recovered_drafts: Vec::new(),
            backend: Default::default(),
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            stdin_prompt: None,
            drive: None,
            draft_generation: 1,
            kernel_generation: 0,
            drive_sync_in_flight: false,
            drive_sync_operation_id: None,
            last_drive_pull_outcome: None,
        },
        cells: vec![CellState {
            id: "row-0".into(),
            kind: CellKind::Code,
            source: source.into(),
            revision: seq,
            result_revision: None,
            result_actor: None,
            previous_session: false,
            exec_count: None,
            exec_ms: None,
            collapsed: false,
            output_collapsed: false,
            sql_connection: None,
            sql_into: None,
            cell_view: None,
            outputs: OutputRange {
                owner: OutputOwner::Cell {
                    id: "row-0".into(),
                    generation: 1,
                },
                count: 0,
            },
        }],
        runs: Vec::new(),
    };

    let make_proj_srv = make_proj;
    let server = std::thread::spawn(move || {
        let mut keep_alive = Vec::new();
        let mut sub_calls = 0usize;
        for incoming in listener.incoming() {
            let Ok(stream) = incoming else { break };
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            let env: serde_json::Value = serde_json::from_str(&line).unwrap();
            let actor = env["actor"].as_str().unwrap_or_default().to_owned();
            let req_kind = env["request"]["command"]
                .as_str()
                .or_else(|| env["request"].as_str())
                .unwrap_or_default();
            let mut stream = reader.into_inner();
            match req_kind {
                "attach_as" => {
                    attach_count_srv.fetch_add(1, Ordering::SeqCst);
                    writeln!(stream, "{}", serde_json::to_string(&Reply::Ok).unwrap()).unwrap();
                    stream.flush().unwrap();
                    keep_alive.push(stream);
                }
                "subscribe" => {
                    sub_calls += 1;
                    let proj = match sub_calls {
                        1 => make_proj_srv(&demo_path_srv, 1, "x = 1"),
                        _ => make_proj_srv(&demo_path_srv, 5, "x = 5"),
                    };
                    writeln!(
                        stream,
                        "{}",
                        serde_json::to_string(&StreamFrame::Projection(Box::new(proj))).unwrap()
                    )
                    .unwrap();
                    stream.flush().unwrap();
                    keep_alive.push(stream);
                }
                "draft" => {
                    draft_actors_srv.lock().unwrap().push(actor);
                    writeln!(stream, "{}", serde_json::to_string(&Reply::Ok).unwrap()).unwrap();
                    stream.flush().unwrap();
                }
                "drive_sync" | "at_notebook" => {
                    // Reject if caller actor does not match the original draft owner!
                    let owner = draft_actors_srv
                        .lock()
                        .unwrap()
                        .first()
                        .cloned()
                        .unwrap_or_default();
                    drive_actors_srv.lock().unwrap().push(actor.clone());
                    let reply = if actor == owner {
                        Reply::Ok
                    } else {
                        Reply::Error {
                            code: "conflict".into(),
                            message: "another editor has active drafts".into(),
                            cause: None,
                        }
                    };
                    writeln!(stream, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
                    stream.flush().unwrap();
                }
                "stop" => {
                    let _ = writeln!(stream, "{}", serde_json::to_string(&Reply::Ok).unwrap());
                    let _ = stream.flush();
                    break;
                }
                _ => {
                    let _ = writeln!(stream, "{}", serde_json::to_string(&Reply::Ok).unwrap());
                    let _ = stream.flush();
                }
            }
        }
        drop(keep_alive);
    });

    let client = Client::connect_in(dir.path().to_path_buf(), session_id).unwrap();
    let (conn, initial_frames) = Connection::from_client(client).unwrap();
    let original_actor = conn.actor().to_owned();

    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(Some(dir.path().join("demo.tb")), cx);
        book.connection = Some(conn);
        book.subscribe(initial_frames, w, cx);
        book
    });

    // Wait for initial Projection(seq=1) to land.
    for _ in 0..50 {
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        let ready = window
            .read_with(cx, |book, _| {
                book.state.as_ref().is_some_and(|s| s.event == 1)
            })
            .unwrap();
        if ready {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    window
        .update(cx, |book, w, cx| {
            assert_eq!(book.state.as_ref().unwrap().event, 1);
            assert_eq!(attach_count.load(Ordering::SeqCst), 1);

            // 1. P2-4: Stale `resume_generation` MUST reject BOTH `Err` and `Ok` outcomes!
            let stale_gen = book.generation;
            let stale_probe_gen = book.reconnect.probe_generation();
            book.reconnect.bump_probe_generation();
            book.finish_fresh_subscription_recovery(
                session_id,
                stale_gen,
                stale_probe_gen,
                Err(anyhow::anyhow!("stale recovery error")),
                w,
                cx,
            );
            assert!(
                book.reconnect.recovery_error().is_none(),
                "stale resume_generation must reject Err outcome"
            );
            let (_, dummy_rx) = async_channel::bounded(1);
            book.finish_fresh_subscription_recovery(
                session_id,
                stale_gen,
                stale_probe_gen,
                Ok(crate::connection::FreshSubscription::for_test(
                    ReceivedFrame::reconnected(StreamFrame::Projection(Box::new(make_proj(
                        &demo_path, 99, "stale",
                    )))),
                    dummy_rx,
                )),
                w,
                cx,
            );
            assert_eq!(
                book.state.as_ref().unwrap().event,
                1,
                "stale resume_generation must reject Ok outcome"
            );

            // 2. Start an in-flight Request::Draft AND an in-flight Drive command reply whose
            //    callbacks capture `self.generation` BEFORE fresh subscription recovery completes!
            book.enter_now("row-0", false, false, w, cx);
            book.fields["row-0"].input.update(cx, |i, cx| {
                i.set_value("draft_in_flight = 1", w, cx);
                cx.emit(InputEvent::Change);
            });
            book.note_draft(w, cx);
            book.send_draft(w, cx);
            assert!(book.sending_draft);

            // Also queue an in-flight Drive RPC callback via `request_remote` (like `execute_drive_sync`):
            let (drive_sync_id, _) = book
                .begin_remote_drive_sync("op-inflight-drive".into(), false, cx)
                .expect("start drive sync");
            book.request_remote(
                |_client| Ok(Reply::Ok),
                move |this, result, _, _| {
                    assert!(result.is_ok());
                    this.clear_remote_drive_sync(Some(drive_sync_id));
                },
                w,
                cx,
            );
            assert_eq!(book.drive_sync.active_sync_id(), Some(drive_sync_id));

            let conn_gen_before = book.generation;
            let sub_gen_before = book.reconnect.subscription_generation();

            // 3. Perform real fresh subscription recovery (`open_fresh_subscription` +
            //    `finish_fresh_subscription_recovery`) while Draft & Drive RPCs are STILL in flight!
            let fresh = book
                .connection
                .as_ref()
                .unwrap()
                .open_fresh_subscription()
                .unwrap();
            let gen_now = book.generation;
            let probe_now = book.reconnect.probe_generation();
            book.finish_fresh_subscription_recovery(
                session_id,
                gen_now,
                probe_now,
                Ok(fresh),
                w,
                cx,
            );
            assert_eq!(
                book.generation, conn_gen_before,
                "fresh subscription recovery MUST keep self.generation unchanged so in-flight replies complete"
            );
            assert!(
                book.reconnect.subscription_generation() > sub_gen_before,
                "fresh subscription recovery must advance subscription_generation to ignore retired reader frames"
            );
            assert_eq!(
                book.connection.as_ref().unwrap().actor(),
                original_actor,
                "fresh subscription recovery MUST keep the exact same actor identity"
            );
            assert_eq!(
                attach_count.load(Ordering::SeqCst),
                1,
                "fresh subscription recovery MUST NOT call attach_as again"
            );
            assert_eq!(
                book.state.as_ref().unwrap().event,
                5,
                "first complete Projection from fresh subscription must be applied immediately"
            );
            assert!(book.sending_draft);
            assert_eq!(book.drive_sync.active_sync_id(), Some(drive_sync_id));
        })
        .unwrap();

    // 4. Let the in-flight Draft and Drive replies land AFTER fresh subscription recovery ->
    //    BOTH MUST complete cleanly instead of being silently dropped and stuck busy!
    cx.run_until_parked();

    window
        .update(cx, |book, _, _| {
            assert!(
                !book.sending_draft,
                "in-flight Draft reply arriving after fresh subscription recovery must complete cleanly"
            );
            assert!(book.draft_saved.is_some());
            assert!(
                book.drive_sync.active_sync_id().is_none(),
                "in-flight Drive command reply arriving after fresh subscription recovery must complete cleanly"
            );

            // 5. Subsequent Drive pull uses the EXACT SAME actor ID, matching server draft ownership
            //    with ZERO "another editor has active drafts" conflict!
            let pull_reply = book
                .connection
                .as_ref()
                .unwrap()
                .client()
                .call(Request::DriveSync {
                    force: false,
                    pull: true,
                    discard_local: true,
                    expected_revision: Some(5),
                    expected_draft_generation: Some(1),
                    expected_file_id: None,
                    operation_id: Some("op-after-fresh".into()),
                })
                .unwrap()
                .checked();
            assert!(
                pull_reply.is_ok(),
                "Drive pull after fresh subscription recovery must succeed with original actor identity: {pull_reply:?}"
            );
            assert_eq!(
                drive_actors.lock().unwrap().as_slice(),
                std::slice::from_ref(&original_actor)
            );

            let _ = book
                .connection
                .as_ref()
                .unwrap()
                .client()
                .call(Request::Stop { force: true });
            book.connection.take();
        })
        .unwrap();
    let _ = server.join();
}

#[gpui_kit::test]
fn removing_last_unverified_widget_owner_via_delete_or_clear_flushes_pending_update(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::{Actor, CellState, Output};

    cx.update(gpui_kit::init);
    let actor = Actor {
        id: "u1".into(),
        kind: ActorKind::Mac,
    };
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.test_connected_override = true;
        let mut snap = many_cells(3);
        snap.id = "sess-unverified-flush".into();
        snap.event = 10;
        snap.kernel_generation = 0;
        for cell in &mut snap.cells {
            cell.result_revision = Some(1);
            cell.result_actor = Some(actor.clone());
        }
        book.receive_with_kernel_generation(snap, 0, w, cx);
        book
    });
    cx.run_until_parked();

    let checkbox_out = |widget_id: &str| {
        let mut data = std::collections::BTreeMap::new();
        data.insert(
            "application/vnd.turbobook.widget+json".to_owned(),
            serde_json::json!({
                "widget_id": widget_id,
                "kind": "checkbox",
                "label": widget_id,
                "value": false
            })
            .to_string(),
        );
        PresentedOutput::prepare(Output {
            kind: "display_data".into(),
            data,
            ..Default::default()
        })
    };

    window
        .update(cx, |book, w, cx| {
            let owner0 = OutputOwner::Cell {
                id: "row-0".into(),
                generation: 1,
            };
            let owner1 = OutputOwner::Cell {
                id: "row-1".into(),
                generation: 1,
            };
            let owner2 = OutputOwner::Cell {
                id: "row-2".into(),
                generation: 1,
            };
            for (cid, owner) in [
                ("row-0", &owner0),
                ("row-1", &owner1),
                ("row-2", &owner2),
            ] {
                prove_cell_run_in_current_kernel(book, cid, &format!("run-{cid}"));
                book.cell_outputs.insert(
                    cid.into(),
                    OutputRange {
                        owner: owner.clone(),
                        count: 1,
                    },
                );
            }

            // Visible owner0 verified cleanly; hidden owner1 & owner2 failed verification!
            let tok0 = Arc::new(());
            book.outputs.insert(
                owner0.clone(),
                LoadedOutput {
                    pending: Some(tok0.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(&owner0, &tok0, Ok(vec![checkbox_out("w_multi")]), w, cx);

            for hidden in [&owner1, &owner2] {
                book.widgets
                    .record_widget_owner("w_multi".into(), hidden.clone());
                book.widgets.mark_owner_pending_hydration(hidden.clone());
                let tok = Arc::new(());
                book.outputs.insert(
                    hidden.clone(),
                    LoadedOutput {
                        pending: Some(tok.clone()),
                        requested: 1,
                        ..Default::default()
                    },
                );
                book.complete_output(
                    hidden,
                    &tok,
                    Err(anyhow::anyhow!("hidden verification failed")),
                    w,
                    cx,
                );
            }
            assert!(book.widget_verification_error("w_multi").is_some());

            // User edits visible widget -> queued, NOT dispatched while hidden owners are unverified!
            book.widgets.test_connected_sink = Some(Vec::new());
            book.widgets.test_dispatched_requests.clear();
            book.send_widget_update("w_multi".into(), serde_json::json!(true), w, cx);
            assert!(book.widgets.test_dispatched_requests.is_empty());

            // 1. Another editor deletes row-2 (1 of 2 unverified owners) -> STILL blocked because
            //    row-1 is still unverified!
            book.apply_change_with_kernel_generation(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-unverified-flush".into(),
                        sequence: 11,
                    },
                    kind: "cell_deleted".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Delete { id: "row-2".into() }),
                    run: None,
                    edit: None,
                },
                None,
                w,
                cx,
            );
            assert!(book.widget_verification_error("w_multi").is_some());
            assert!(
                book.widgets.test_dispatched_requests.is_empty(),
                "must stay blocked while row-1 is still unverified"
            );

            // 2. Another editor clears row-1's output (the LAST unverified owner!) ->
            //    verification error disappears AND queued update flushes ONCE!
            book.apply_change_with_kernel_generation(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-unverified-flush".into(),
                        sequence: 12,
                    },
                    kind: "output_cleared".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Upsert {
                        index: 1,
                        cell: CellState {
                            id: "row-1".into(),
                            kind: CellKind::Code,
                            source: "cb".into(),
                            revision: 1,
                            result_revision: None,
                            result_actor: None,
                            previous_session: false,
                            exec_count: None,
                            exec_ms: None,
                            collapsed: false,
                            output_collapsed: false,
                            sql_connection: None,
                            sql_into: None,
                            cell_view: None,
                            outputs: OutputRange {
                                owner: OutputOwner::Cell {
                                    id: "row-1".into(),
                                    generation: 2,
                                },
                                count: 0,
                            },
                        },
                    }),
                    run: None,
                    edit: None,
                },
                None,
                w,
                cx,
            );
            assert!(book.widget_verification_error("w_multi").is_none());
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_multi".to_owned(), serde_json::json!(true))][..]),
                "removing the last unverified owner via ClearOutputs must flush queued widget update ONCE"
            );

            // 3. Also test deleting the last unverified owner directly (via CellChange::Delete)
            //    when replay is complete vs when replay is still pending!
            let owner1_new = OutputOwner::Cell {
                id: "row-1".into(),
                generation: 3,
            };
            book.cell_outputs.insert(
                "row-1".into(),
                OutputRange {
                    owner: owner1_new.clone(),
                    count: 1,
                },
            );
            book.widgets
                .record_widget_owner("w_multi".into(), owner1_new.clone());
            book.widgets.mark_owner_failed(owner1_new);
            book.widgets.test_connected_sink.as_mut().unwrap().clear();
            book.widgets.test_dispatched_requests.clear();

            // Queue update while resumed replay is active -> deleting row-1 must NOT flush until
            // replay completes!
            book.stream_frame(
                Ok(ReceivedFrame::reconnected(StreamFrame::Resumed(Cursor {
                    session: "sess-unverified-flush".into(),
                    sequence: 12,
                }))),
                w,
                cx,
            );
            book.send_widget_update("w_multi".into(), serde_json::json!(false), w, cx);
            book.apply_change_with_kernel_generation(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-unverified-flush".into(),
                        sequence: 13,
                    },
                    kind: "cell_deleted".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Delete { id: "row-1".into() }),
                    run: None,
                    edit: None,
                },
                None,
                w,
                cx,
            );
            assert!(
                book.widgets.test_dispatched_requests.is_empty(),
                "must STILL wait for resumed replay to finish before flushing"
            );

            // Status confirms event 13 -> replay finishes and flushes queued update!
            let mut snap13 = book.state.clone().unwrap();
            snap13.event = 13;
            book.finish_resumed_snapshot_reply(
                "sess-unverified-flush",
                snap13,
                0,
                DriveSyncServerState::from_in_flight(false),
                w,
                cx,
            );
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_multi".to_owned(), serde_json::json!(false))][..])
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn current_run_persistence_error_displayed_when_cell_produced_zero_normal_outputs(
    cx: &mut TestAppContext,
) {
    use gpui_kit::{base::Root, test::TestWindowExt as _};
    use turbobook::protocol::{Actor, CellState, Outcome, Output};

    cx.update(gpui_kit::init);
    let actor = Actor {
        id: "u1".into(),
        kind: ActorKind::Mac,
    };
    let mut book_entity: Option<Entity<Notebook>> = None;
    let window = cx.add_window(|w, cx| {
        let book = cx.new(|cx| {
            let mut book = Notebook::unconnected(None, cx);
            let mut snap = many_cells(2);
            snap.id = "sess-zero-out-err".into();
            snap.event = 1;
            snap.cells[0].source = "x = 1".into();
            snap.cells[0].revision = 1;
            snap.cells[0].result_revision = Some(1);
            snap.cells[0].result_actor = Some(actor.clone());
            snap.cells[0].previous_session = false;
            // Drive-pulled empty cell on row-1 (previous_session = true)
            snap.cells[1].source = "y = 2".into();
            snap.cells[1].revision = 1;
            snap.cells[1].result_revision = Some(1);
            snap.cells[1].result_actor = Some(actor.clone());
            snap.cells[1].previous_session = true;
            book.receive(snap, w, cx);
            book
        });
        book_entity = Some(book.clone());
        Root::new(book, w, cx)
    });
    let book = book_entity.unwrap();
    cx.run_until_parked();

    cx.update_window(window.into(), |_, w, cx| {
        book.update(cx, |book, cx| {
            // 1. Cell row-0 ran `x = 1` producing 0 normal cell outputs (`cell_outputs.count == 0`),
            //    then persistence/history appended an error output to `run.outputs` (count == 1)!
            book.cell_outputs.insert(
                "row-0".into(),
                OutputRange {
                    owner: OutputOwner::Cell {
                        id: "row-0".into(),
                        generation: 1,
                    },
                    count: 0,
                },
            );
            let run_owner = OutputOwner::Run {
                id: "run-persist-err".into(),
            };
            let run_range = OutputRange {
                owner: run_owner.clone(),
                count: 1,
            };
            book.upsert_run(
                RunState {
                    id: "run-persist-err".into(),
                    cell: Some("row-0".into()),
                    revision: Some(1),
                    source: "x = 1".into(),
                    actor: actor.clone(),
                    started: true,
                    outcome: Some(Outcome::Succeeded),
                    outputs: run_range.clone(),
                    duration_ms: Some(3),
                    kernel_generation: Some(0),
                },
                false,
            );
            let tok = Arc::new(());
            book.outputs.insert(
                run_owner.clone(),
                LoadedOutput {
                    pending: Some(tok.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &run_owner,
                &tok,
                Ok(vec![PresentedOutput::prepare(Output {
                    kind: "error".into(),
                    ename: Some("Error".into()),
                    evalue: Some("recovery: disk full".into()),
                    traceback: vec!["recovery: disk full".into()],
                    ..Default::default()
                })]),
                w,
                cx,
            );

            // BOTH cell view (`current_cell_output_range`) AND Space inspector (`result_range`)
            // MUST return the run's persistence error range!
            assert_eq!(
                book.current_cell_output_range("row-0"),
                Some(run_range.clone()),
                "cell view must display current-run persistence/history errors even when cell_outputs.count == 0"
            );
            assert_eq!(
                book.result_range("row-0"),
                Some(run_range),
                "Space inspector must display current-run persistence/history errors even when cell_outputs.count == 0"
            );

            // Contrast A: Drive-pulled empty cell (`previous_session == true`) MUST still return None!
            book.cell_outputs.insert(
                "row-1".into(),
                OutputRange {
                    owner: OutputOwner::Cell {
                        id: "row-1".into(),
                        generation: 1,
                    },
                    count: 0,
                },
            );
            book.upsert_run(
                RunState {
                    id: "run-old-row1".into(),
                    cell: Some("row-1".into()),
                    revision: Some(1),
                    source: "y = 2".into(),
                    actor: actor.clone(),
                    started: true,
                    outcome: Some(Outcome::Succeeded),
                    outputs: OutputRange {
                        owner: OutputOwner::Run {
                            id: "run-old-row1".into(),
                        },
                        count: 1,
                    },
                    duration_ms: Some(3),
                    kernel_generation: Some(0),
                },
                false,
            );
            assert_eq!(book.current_cell_output_range("row-1"), None);
            assert_eq!(book.result_range("row-1"), None);

            // Open Space inspector on row-0 to verify rendered dialog shows the error & Output title!
            book.active = "row-0".into();
            book.inspect(Inspector::Output("row-0".into()), w, cx);
        });
        w.render_frame(cx);
        let cell_err = w
            .within((
                gpui_kit::ElementId::from("cell"),
                gpui_kit::SharedString::from("row-0"),
            ))
            .find("error-summary");
        assert!(
            cell_err
                .label()
                .is_some_and(|l| l.contains("recovery: disk full")),
            "cell view must render current-run persistence error, got {:?}",
            cell_err.label()
        );
        let insp_err = w.within("notebook-inspector").find("error-summary");
        assert!(
            insp_err
                .label()
                .is_some_and(|l| l.contains("recovery: disk full")),
            "Space inspector must render current-run persistence error, got {:?}",
            insp_err.label()
        );

        // Contrast B: Explicit ClearOutputs (`result_revision = None, result_actor = None`)
        // MUST return None for BOTH cell view and Space inspector!
        book.update(cx, |book, cx| {
            book.dismiss_inspector(w, cx);
            book.apply_change_with_kernel_generation(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-zero-out-err".into(),
                        sequence: 2,
                    },
                    kind: "output_cleared".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Upsert {
                        index: 0,
                        cell: CellState {
                            id: "row-0".into(),
                            kind: CellKind::Code,
                            source: "x = 1".into(),
                            revision: 1,
                            result_revision: None,
                            result_actor: None,
                            previous_session: false,
                            exec_count: None,
                            exec_ms: None,
                            collapsed: false,
                            output_collapsed: false,
                            sql_connection: None,
                            sql_into: None,
                            cell_view: None,
                            outputs: OutputRange {
                                owner: OutputOwner::Cell {
                                    id: "row-0".into(),
                                    generation: 2,
                                },
                                count: 0,
                            },
                        },
                    }),
                    run: None,
                    edit: None,
                },
                None,
                w,
                cx,
            );
            assert_eq!(book.current_cell_output_range("row-0"), None);
            assert_eq!(book.result_range("row-0"), None);
        });
    })
    .unwrap();
}

#[gpui_kit::test]
fn fresh_subscription_obsolete_initial_projection_does_not_retire_reader_and_retries_until_caught_up(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::{Actor, CellState, Outcome, Projection, SessionState};

    cx.update(gpui_kit::init);
    let actor = Actor {
        id: "u1".into(),
        kind: ActorKind::Mac,
    };
    let make_projection = |session: &str, seq: u64| Projection {
        cursor: Cursor {
            session: session.into(),
            sequence: seq,
        },
        state: SessionState {
            path: None,
            python: PathBuf::from("python3"),
            lifetime: Lifetime::Editor,
            revision: 1,
            saved_revision: 1,
            drafts: Vec::new(),
            editor_count: 1,
            active: None,
            pending: Vec::new(),
            pause: None,
            unknown_runs: Vec::new(),
            recovery_available: false,
            recovered_drafts: Vec::new(),
            backend: Default::default(),
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            stdin_prompt: None,
            drive: None,
            draft_generation: 0,
            kernel_generation: 0,
            drive_sync_in_flight: false,
            drive_sync_operation_id: None,
            last_drive_pull_outcome: None,
        },
        cells: vec![CellState {
            id: "row-0".into(),
            kind: CellKind::Code,
            source: "w = slider()".into(),
            revision: 1,
            result_revision: Some(1),
            result_actor: Some(actor.clone()),
            previous_session: false,
            exec_count: Some(1),
            exec_ms: Some(2),
            collapsed: false,
            output_collapsed: false,
            sql_connection: None,
            sql_into: None,
            cell_view: None,
            outputs: OutputRange {
                owner: OutputOwner::Cell {
                    id: "row-0".into(),
                    generation: 1,
                },
                count: 1,
            },
        }],
        runs: vec![RunState {
            id: "run-f3".into(),
            cell: Some("row-0".into()),
            revision: Some(1),
            source: "w = slider()".into(),
            actor: actor.clone(),
            started: true,
            outcome: Some(Outcome::Succeeded),
            outputs: OutputRange {
                owner: OutputOwner::Run {
                    id: "run-f3".into(),
                },
                count: 1,
            },
            duration_ms: Some(2),
            kernel_generation: Some(0),
        }],
    };

    let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.test_connected_override = true;
        book.widgets.test_connected_sink = Some(Vec::new());
        book.apply_projection_with_kernel_generation(
            make_projection("sess-f3", 10),
            0,
            false,
            w,
            cx,
        );
        // Register live widget on row-0!
        let cell_owner = OutputOwner::Cell {
            id: "row-0".into(),
            generation: 1,
        };
        let tok = Arc::new(());
        book.outputs.insert(
            cell_owner.clone(),
            LoadedOutput {
                pending: Some(tok.clone()),
                requested: 1,
                ..Default::default()
            },
        );
        let mut data = std::collections::BTreeMap::new();
        data.insert(
            "application/vnd.turbobook.widget+json".into(),
            serde_json::json!({
                "widget_id": "w_f3",
                "kind": "checkbox",
                "label": "enabled",
                "value": false,
            })
            .to_string(),
        );
        book.complete_output(
            &cell_owner,
            &tok,
            Ok(vec![PresentedOutput::prepare(Output {
                kind: "display_data".into(),
                data,
                ..Default::default()
            })]),
            w,
            cx,
        );
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            // 1. Stream resumes at event 10 -> widget replay starts and queues a widget update.
            book.stream_frame(
                Ok(crate::connection::ReceivedFrame::new(StreamFrame::Resumed(
                    Cursor {
                        session: "sess-f3".into(),
                        sequence: 10,
                    },
                ))),
                w,
                cx,
            );
            assert!(book.is_resumed_widget_replay_pending());
            book.send_widget_update("w_f3".into(), serde_json::json!(true), w, cx);
            let probe_gen = book.reconnect.probe_generation();
            let conn_gen = book.generation;

            // Exhaust status probes -> triggers fresh subscription recovery attempt #1!
            book.handle_resumed_status_probe_failure(
                "sess-f3".into(),
                probe_gen,
                3,
                &anyhow::anyhow!("status probe failed"),
                w,
                cx,
            );
            assert_eq!(book.test_subscription_recovery_attempts, 1);

            // 2. BEFORE fresh subscription installs, existing reader advances to event 11!
            book.apply_change_with_kernel_generation(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-f3".into(),
                        sequence: 11,
                    },
                    kind: "noop".into(),
                    actor: None,
                    state: None,
                    cell: None,
                    run: None,
                    edit: None,
                },
                None,
                w,
                cx,
            );
            assert_eq!(book.state.as_ref().unwrap().event, 11);

            // 3. Fresh subscription returns obsolete initial Projection(event=10 < 11)!
            let sub_gen_before = book.reconnect.subscription_generation();
            let (_, rx_obsolete) = async_channel::bounded(1);
            book.finish_fresh_subscription_recovery(
                "sess-f3",
                conn_gen,
                probe_gen,
                Ok(crate::connection::FreshSubscription::for_test(
                    crate::connection::ReceivedFrame::reconnected(StreamFrame::Projection(
                        Box::new(make_projection("sess-f3", 10)),
                    )),
                    rx_obsolete,
                )),
                w,
                cx,
            );

            // Existing reader MUST NOT be retired, replay MUST stay pending, and recovery retries!
            assert_eq!(
                book.reconnect.subscription_generation(),
                sub_gen_before,
                "obsolete fresh Projection(10 < 11) MUST NOT retire existing subscription reader"
            );
            assert!(
                book.is_resumed_widget_replay_pending(),
                "widget replay must remain pending after rejecting obsolete fresh Projection"
            );
            assert_eq!(
                book.test_subscription_recovery_attempts, 2,
                "obsolete fresh Projection must trigger bounded retry"
            );
            assert!(book.reconnect.recovery_error().is_none());

            // 4. Retry succeeds with fresh Projection(event=11 >= 11) -> retires old reader,
            //    completes widget replay, and flushes queued widget update!
            let (_, rx_fresh) = async_channel::bounded(1);
            book.finish_fresh_subscription_recovery(
                "sess-f3",
                conn_gen,
                probe_gen,
                Ok(crate::connection::FreshSubscription::for_test(
                    crate::connection::ReceivedFrame::reconnected(StreamFrame::Projection(
                        Box::new(make_projection("sess-f3", 11)),
                    )),
                    rx_fresh,
                )),
                w,
                cx,
            );
            assert!(
                book.reconnect.subscription_generation() > sub_gen_before,
                "valid fresh Projection(11 >= 11) must install new subscription reader"
            );
            assert!(
                !book.is_resumed_widget_replay_pending(),
                "valid fresh Projection must complete resumed widget replay"
            );
            assert!(book.reconnect.recovery_error().is_none());
            assert_eq!(
                book.widgets.test_connected_sink.as_deref(),
                Some(&[("w_f3".to_owned(), serde_json::json!(true))][..]),
                "queued widget update must flush cleanly once fresh Projection >= 11 is installed"
            );

            // 5. Bounded retry exhaustion: 4 consecutive obsolete projections surface visible
            //    Retry error without retiring the live reader!
            book.stream_frame(
                Ok(crate::connection::ReceivedFrame::new(StreamFrame::Resumed(
                    Cursor {
                        session: "sess-f3".into(),
                        sequence: 11,
                    },
                ))),
                w,
                cx,
            );
            let probe_gen_2 = book.reconnect.probe_generation();
            let conn_gen_2 = book.generation;
            book.handle_resumed_status_probe_failure(
                "sess-f3".into(),
                probe_gen_2,
                3,
                &anyhow::anyhow!("status probe failed"),
                w,
                cx,
            );
            let sub_gen_stable = book.reconnect.subscription_generation();
            let attempts_start = book.test_subscription_recovery_attempts;
            for _ in 0..4 {
                let (_, rx_stale) = async_channel::bounded(1);
                book.finish_fresh_subscription_recovery(
                    "sess-f3",
                    conn_gen_2,
                    probe_gen_2,
                    Ok(crate::connection::FreshSubscription::for_test(
                        crate::connection::ReceivedFrame::reconnected(StreamFrame::Projection(
                            Box::new(make_projection("sess-f3", 10)),
                        )),
                        rx_stale,
                    )),
                    w,
                    cx,
                );
            }
            assert_eq!(book.reconnect.subscription_generation(), sub_gen_stable);
            assert_eq!(book.test_subscription_recovery_attempts, attempts_start + 3);
            assert!(
                book.reconnect
                    .recovery_error()
                    .is_some_and(|msg| msg.contains("obsolete snapshot")),
                "exhausted obsolete fresh-subscription retries must surface visible Retry error"
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn drive_pull_empty_saved_cell_never_reattaches_historical_in_session_run(cx: &mut TestAppContext) {
    use gpui_kit::{base::Root, test::TestWindowExt as _};
    use turbobook::protocol::{Actor, CellState, Outcome, Output, Projection, SessionState};

    cx.update(gpui_kit::init);
    let actor = Actor {
        id: "u1".into(),
        kind: ActorKind::Mac,
    };
    let make_session_state =
        |last_pull: Option<turbobook::protocol::DrivePullCompletion>| SessionState {
            path: None,
            python: PathBuf::from("python3"),
            lifetime: Lifetime::Editor,
            revision: 2,
            saved_revision: 2,
            drafts: Vec::new(),
            editor_count: 1,
            active: None,
            pending: Vec::new(),
            pause: None,
            unknown_runs: Vec::new(),
            recovery_available: false,
            recovered_drafts: Vec::new(),
            backend: Default::default(),
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            stdin_prompt: None,
            drive: None,
            draft_generation: 0,
            kernel_generation: 0,
            drive_sync_in_flight: false,
            drive_sync_operation_id: None,
            last_drive_pull_outcome: last_pull,
        };

    let mut book_entity: Option<Entity<Notebook>> = None;
    let window = cx.add_window(|w, cx| {
        let book = cx.new(|cx| {
            let mut book = Notebook::unconnected(None, cx);
            let mut snap = many_cells(2);
            snap.id = "sess-f5".into();
            snap.event = 1;
            snap.cells[0].source = "if show:\n    print(42)".into();
            snap.cells[0].revision = 1;
            snap.cells[0].result_revision = Some(1);
            snap.cells[0].result_actor = Some(actor.clone());
            snap.cells[0].previous_session = false;
            snap.cells[1].source = "x = 1".into();
            snap.cells[1].revision = 1;
            snap.cells[1].result_revision = Some(1);
            snap.cells[1].result_actor = Some(actor.clone());
            snap.cells[1].previous_session = false;
            book.receive(snap, w, cx);
            book
        });
        book_entity = Some(book.clone());
        Root::new(book, w, cx)
    });
    let book = book_entity.unwrap();
    cx.run_until_parked();

    let run_42_range = OutputRange {
        owner: OutputOwner::Run {
            id: "run-print-42".into(),
        },
        count: 1,
    };
    let run_42_state = RunState {
        id: "run-print-42".into(),
        cell: Some("row-0".into()),
        revision: Some(1),
        source: "if show:\n    print(42)".into(),
        actor: actor.clone(),
        started: true,
        outcome: Some(Outcome::Succeeded),
        outputs: run_42_range.clone(),
        duration_ms: Some(4),
        kernel_generation: Some(0),
    };
    let run_x_err_range = OutputRange {
        owner: OutputOwner::Run {
            id: "run-x-persist-err".into(),
        },
        count: 1,
    };
    let run_x_err_state = RunState {
        id: "run-x-persist-err".into(),
        cell: Some("row-1".into()),
        revision: Some(1),
        source: "x = 1".into(),
        actor: actor.clone(),
        started: true,
        outcome: Some(Outcome::Succeeded),
        outputs: run_x_err_range.clone(),
        duration_ms: Some(2),
        kernel_generation: Some(0),
    };

    cx.update_window(window.into(), |_, w, cx| {
        book.update(cx, |book, cx| {
            // Step 1: In-session run with `show = True` prints `42` under actor `u1` at rev 1,
            // AND `row-1` ran `x = 1` with 0 normal outputs + post-finish recovery error.
            book.cell_outputs.insert(
                "row-0".into(),
                OutputRange {
                    owner: OutputOwner::Cell {
                        id: "row-0".into(),
                        generation: 2,
                    },
                    count: 1,
                },
            );
            book.upsert_run(run_42_state.clone(), false);
            book.cell_outputs.insert(
                "row-1".into(),
                OutputRange {
                    owner: OutputOwner::Cell {
                        id: "row-1".into(),
                        generation: 2,
                    },
                    count: 0,
                },
            );
            book.upsert_run(run_x_err_state.clone(), false);
            assert_eq!(
                book.current_cell_output_range("row-0"),
                Some(run_42_range.clone())
            );
            assert_eq!(book.result_range("row-0"), Some(run_42_range.clone()));
            assert_eq!(
                book.current_cell_output_range("row-1"),
                Some(run_x_err_range.clone())
            );
            assert_eq!(book.result_range("row-1"), Some(run_x_err_range.clone()));

            // Step 2 (Server sets `previous_session: true` on pulled empty cell):
            // Pull saved empty version (`show = False`, 0 outputs, same revision 1 & actor u1)!
            book.apply_projection_with_kernel_generation(
                Projection {
                    cursor: Cursor {
                        session: "sess-f5".into(),
                        sequence: 2,
                    },
                    state: make_session_state(Some(turbobook::protocol::DrivePullCompletion {
                        operation_id: "op-pull-empty-1".into(),
                        committed: true,
                        discard_drafts: true,
                    })),
                    cells: vec![
                        CellState {
                            id: "row-0".into(),
                            kind: CellKind::Code,
                            source: "if show:\n    print(42)".into(),
                            revision: 1,
                            result_revision: Some(1),
                            result_actor: Some(actor.clone()),
                            previous_session: true,
                            exec_count: Some(1),
                            exec_ms: Some(1),
                            collapsed: false,
                            output_collapsed: false,
                            sql_connection: None,
                            sql_into: None,
                            cell_view: None,
                            outputs: OutputRange {
                                owner: OutputOwner::Cell {
                                    id: "row-0".into(),
                                    generation: 3,
                                },
                                count: 0,
                            },
                        },
                        CellState {
                            id: "row-1".into(),
                            kind: CellKind::Code,
                            source: "x = 1".into(),
                            revision: 1,
                            result_revision: Some(1),
                            result_actor: Some(actor.clone()),
                            previous_session: false,
                            exec_count: Some(2),
                            exec_ms: Some(2),
                            collapsed: false,
                            output_collapsed: false,
                            sql_connection: None,
                            sql_into: None,
                            cell_view: None,
                            outputs: OutputRange {
                                owner: OutputOwner::Cell {
                                    id: "row-1".into(),
                                    generation: 2,
                                },
                                count: 0,
                            },
                        },
                    ],
                    runs: vec![run_42_state.clone(), run_x_err_state.clone()],
                },
                0,
                false,
                w,
                cx,
            );
            assert_eq!(
                book.current_cell_output_range("row-0"),
                None,
                "cell view must show NO historical 42 when pulled empty cell sets previous_session=true"
            );
            assert_eq!(
                book.result_range("row-0"),
                None,
                "Space inspector must show NO historical 42 when pulled empty cell sets previous_session=true"
            );

            // Step 3 (Defense-in-depth — EVEN IF server sets `previous_session: false`!):
            // Re-run `row-0` producing `42` (`run-print-42-b`), then pull empty saved version
            // whose cell output generation advances (`4 -> 5`) with `count == 0` and
            // `previous_session: false`!
            let run_42_b = RunState {
                id: "run-print-42-b".into(),
                outputs: OutputRange {
                    owner: OutputOwner::Run {
                        id: "run-print-42-b".into(),
                    },
                    count: 1,
                },
                ..run_42_state.clone()
            };
            book.apply_change_with_kernel_generation(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-f5".into(),
                        sequence: 3,
                    },
                    kind: "run_finished".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Upsert {
                        index: 0,
                        cell: CellState {
                            id: "row-0".into(),
                            kind: CellKind::Code,
                            source: "if show:\n    print(42)".into(),
                            revision: 1,
                            result_revision: Some(1),
                            result_actor: Some(actor.clone()),
                            previous_session: false,
                            exec_count: Some(3),
                            exec_ms: Some(4),
                            collapsed: false,
                            output_collapsed: false,
                            sql_connection: None,
                            sql_into: None,
                            cell_view: None,
                            outputs: OutputRange {
                                owner: OutputOwner::Cell {
                                    id: "row-0".into(),
                                    generation: 4,
                                },
                                count: 1,
                            },
                        },
                    }),
                    run: Some(RunChange::Upsert {
                        run: run_42_b.clone(),
                    }),
                    edit: None,
                },
                None,
                w,
                cx,
            );
            assert_eq!(
                book.current_cell_output_range("row-0"),
                Some(run_42_b.outputs.clone())
            );
            // Also record a fresh in-session 0-output run with persistence error on `row-1`!
            let run_x_b = RunState {
                id: "run-x-persist-err-b".into(),
                outputs: OutputRange {
                    owner: OutputOwner::Run {
                        id: "run-x-persist-err-b".into(),
                    },
                    count: 1,
                },
                ..run_x_err_state.clone()
            };
            book.apply_change_with_kernel_generation(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-f5".into(),
                        sequence: 4,
                    },
                    kind: "run_finished".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Upsert {
                        index: 1,
                        cell: CellState {
                            id: "row-1".into(),
                            kind: CellKind::Code,
                            source: "x = 1".into(),
                            revision: 1,
                            result_revision: Some(1),
                            result_actor: Some(actor.clone()),
                            previous_session: false,
                            exec_count: Some(4),
                            exec_ms: Some(2),
                            collapsed: false,
                            output_collapsed: false,
                            sql_connection: None,
                            sql_into: None,
                            cell_view: None,
                            outputs: OutputRange {
                                owner: OutputOwner::Cell {
                                    id: "row-1".into(),
                                    generation: 4,
                                },
                                count: 0,
                            },
                        },
                    }),
                    run: Some(RunChange::Upsert {
                        run: run_x_b.clone(),
                    }),
                    edit: None,
                },
                None,
                w,
                cx,
            );
            let tok_err = Arc::new(());
            book.outputs.insert(
                run_x_b.outputs.owner.clone(),
                LoadedOutput {
                    pending: Some(tok_err.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &run_x_b.outputs.owner,
                &tok_err,
                Ok(vec![PresentedOutput::prepare(Output {
                    kind: "error".into(),
                    ename: Some("Error".into()),
                    evalue: Some("recovery: still visible".into()),
                    traceback: vec!["recovery: still visible".into()],
                    ..Default::default()
                })]),
                w,
                cx,
            );

            // Now pull/reload arrives with `previous_session: false` on `row-0`, advancing its
            // output generation `4 -> 5` with `count == 0`, while `row-1` keeps generation 4!
            book.apply_projection_with_kernel_generation(
                Projection {
                    cursor: Cursor {
                        session: "sess-f5".into(),
                        sequence: 5,
                    },
                    state: make_session_state(None),
                    cells: vec![
                        CellState {
                            id: "row-0".into(),
                            kind: CellKind::Code,
                            source: "if show:\n    print(42)".into(),
                            revision: 1,
                            result_revision: Some(1),
                            result_actor: Some(actor.clone()),
                            previous_session: false,
                            exec_count: Some(1),
                            exec_ms: Some(1),
                            collapsed: false,
                            output_collapsed: false,
                            sql_connection: None,
                            sql_into: None,
                            cell_view: None,
                            outputs: OutputRange {
                                owner: OutputOwner::Cell {
                                    id: "row-0".into(),
                                    generation: 5,
                                },
                                count: 0,
                            },
                        },
                        CellState {
                            id: "row-1".into(),
                            kind: CellKind::Code,
                            source: "x = 1".into(),
                            revision: 1,
                            result_revision: Some(1),
                            result_actor: Some(actor.clone()),
                            previous_session: false,
                            exec_count: Some(4),
                            exec_ms: Some(2),
                            collapsed: false,
                            output_collapsed: false,
                            sql_connection: None,
                            sql_into: None,
                            cell_view: None,
                            outputs: OutputRange {
                                owner: OutputOwner::Cell {
                                    id: "row-1".into(),
                                    generation: 4,
                                },
                                count: 0,
                            },
                        },
                    ],
                    runs: vec![run_42_b, run_x_b.clone()],
                },
                0,
                false,
                w,
                cx,
            );
            assert_eq!(
                book.current_cell_output_range("row-0"),
                None,
                "defense-in-depth must prevent cell view from re-attaching historical 42 on empty pulled cell"
            );
            assert_eq!(
                book.result_range("row-0"),
                None,
                "defense-in-depth must prevent Space inspector from re-attaching historical 42 on empty pulled cell"
            );
            // Meanwhile `x = 1` in-session 0-output run with post-finish recovery error STILL works!
            assert_eq!(
                book.current_cell_output_range("row-1"),
                Some(run_x_b.outputs.clone()),
                "x = 1 in-session 0-output recovery error must still render in cell view"
            );
            assert_eq!(
                book.result_range("row-1"),
                Some(run_x_b.outputs),
                "x = 1 in-session 0-output recovery error must still render in Space inspector"
            );

            // Step 4: Verify Space inspector on `row-0` does not show historical 42!
            book.active = "row-0".into();
            book.inspect(Inspector::Output("row-0".into()), w, cx);
        });
        w.render_frame(cx);
        assert!(
            w.within((
                gpui_kit::ElementId::from("cell"),
                gpui_kit::SharedString::from("row-0"),
            ))
            .try_find("cell-output")
            .is_none(),
            "empty pulled cell row-0 must render no cell-output"
        );
        assert!(
            w.try_find("notebook-inspector").is_none(),
            "Space inspector on empty pulled cell row-0 must not open for historical 42"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn streaming_burst_into_capped_transcript_skips_notebook_notify(cx: &mut TestAppContext) {
    use std::{cell::Cell as Counter, rc::Rc};

    cx.update(gpui_kit::init);
    let window = cx.add_window(|w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(state(1, "x = 1"), w, cx);
        book.enter_now("cell", true, false, w, cx);
        book
    });
    cx.run_until_parked();

    let owner = OutputOwner::Run { id: "run-1".into() };
    let token_1 = Arc::new(());
    window
        .update(cx, |book, w, cx| {
            let entry = book.outputs.entry(owner.clone()).or_default();
            entry.pending = Some(token_1.clone());
            let initial = (0..15).map(|i| format!("line {i}\n")).collect::<String>();
            book.complete_output(
                &owner,
                &token_1,
                Ok(vec![PresentedOutput::Stream(
                    StreamChannel::Stdout,
                    initial.into(),
                )]),
                w,
                cx,
            );
        })
        .unwrap();
    cx.run_until_parked();

    let notify_count = Rc::new(Counter::new(0));
    let _obs = window
        .update(cx, |_, _, cx| {
            let count = notify_count.clone();
            let entity = cx.entity();
            App::observe(cx, &entity, move |_, _| count.set(count.get() + 1))
        })
        .unwrap();

    let token_2 = Arc::new(());
    window
        .update(cx, |book, w, cx| {
            let entry = book.outputs.get_mut(&owner).unwrap();
            entry.pending = Some(token_2.clone());
            book.complete_output(
                &owner,
                &token_2,
                Ok(vec![PresentedOutput::Stream(
                    StreamChannel::Stdout,
                    "burst line 16\nburst line 17\n".into(),
                )]),
                w,
                cx,
            );
        })
        .unwrap();

    assert_eq!(
        notify_count.get(),
        0,
        "streaming burst into an already-capped TranscriptPane must not invalidate Notebook"
    );
    window
        .update(cx, |book, _, _| {
            let copied = book
                .copy_cell_output_text(&OutputRange {
                    owner: owner.clone(),
                    count: 2,
                })
                .unwrap();
            assert!(copied.contains("burst line 17"));
        })
        .unwrap();
}
