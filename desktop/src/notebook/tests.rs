use gpui_kit::TestAppContext;
use turbobook::{
    protocol::{CellState, Cursor, Lifetime, Output, SessionState},
    storage::Notebook as ExportNotebook,
};

use super::{
    export::{export_cells_html, export_cells_md, export_cells_py},
    *,
};
use crate::test_fixtures::{
    FakeWidgetTransport, TestNotebookTransport, broken_pipe_error, received_frame,
    sample_accepted_cell, sample_actor, sample_cell_state, sample_drive_meta, sample_drive_status,
    sample_projection, sample_projection_with_state, sample_run_state, sample_session_state,
    sample_snapshot, sample_status_probe, sample_widget_presented,
};

fn completed_cell_run_state(
    run_id: &str,
    cell_id: &str,
    revision: u64,
    kernel_generation: Option<u64>,
) -> RunState {
    sample_run_state(run_id, cell_id, revision, kernel_generation)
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
    sample_snapshot(revision, source)
}

fn accepted_cell(id: &str, revision: u64, sequence: u64, source: &str) -> Reply {
    sample_accepted_cell(id, revision, sequence, source)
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
                Ok(received_frame(
                    StreamFrame::Change(Box::new(SessionChange {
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
                                outputs: range,
                                result_revision: Some(1),
                                ..sample_cell_state("cell-12", 1, "value = 10")
                            },
                        }),
                        run: None,
                    })),
                    false,
                    1,
                )),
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

                notebook.project_with_reconnect_at_epoch(
                    sample_projection("test", 3, Vec::new()),
                    false,
                    1,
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
            .try_send(Ok(received_frame(
                StreamFrame::Change(Box::new(SessionChange {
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
                            outputs: OutputRange {
                                owner: OutputOwner::Cell {
                                    id: "cell".into(),
                                    generation,
                                },
                                count: 1,
                            },
                            result_revision: Some(1),
                            ..sample_cell_state("cell", 1, "value = 10")
                        },
                    }),
                    run: None,
                })),
                false,
                1,
            )))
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
            let id = book.close.begin_attempt();
            book.close.mark_awaiting_draft_clear(id);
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
            assert_eq!(book.widgets.value("w_slider"), Some(&serde_json::json!(10)));

            // Removing the cached output prunes the orphaned widget and reclaims tracked bytes.
            book.remove_cached_output(&owner);
            assert_eq!(book.cached_output_bytes, 0);
            assert!(book.widgets.value("w_slider").is_none());
            assert!(!book.widgets.has_live_widgets());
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
        book.test_transport = Some(TestNotebookTransport::default());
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
            let queue_replacement = |book: &mut Notebook, source: &str| {
                book.pending_replacements.push_back(PendingCellReplacement {
                    id: "row-1".into(),
                    base_text: Arc::from("b = 2"),
                    base_revision: Some(1),
                    source: source.into(),
                    run: false,
                });
            };

            // 1. Multi-cell selection run completion drains queued replacements.
            book.publishing = true;
            queue_replacement(book, "b = 10");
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
            assert!(book.pending_replacements.is_empty());
            assert_eq!(
                book.test_transport.as_ref().unwrap().submitted_cells.len(),
                1
            );

            // 2. Selection run error clears publishing/advance and still drains queued replacements.
            book.publishing = true;
            book.controls.advance = 2;
            queue_replacement(book, "b = 20");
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
            assert_eq!(
                book.test_transport.as_ref().unwrap().submitted_cells.len(),
                2
            );

            // 3. Structural edit (finish_block) still drains replacements even if focus moved away.
            let other_focus = cx.focus_handle();
            book.focus.focus(w, cx);
            book.publishing = true;
            book.controls.block = Some(keys::PendingBlock {
                cursor: Cursor {
                    session: "test".into(),
                    sequence: 1,
                },
                selection: Vec::new(),
                previous: "row-0".into(),
                row: 0,
                focus: Some(other_focus),
            });
            queue_replacement(book, "b = 30");
            book.finish_block(w, cx);
            assert!(!book.publishing);
            assert!(book.pending_replacements.is_empty());
            assert_eq!(
                book.test_transport.as_ref().unwrap().submitted_cells.len(),
                3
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
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(2);
        snap.cells[0].result_revision = Some(1);
        snap.cells[0].result_actor = Some(sample_actor("test-actor"));
        book.receive(snap, w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book
    });
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            book.upsert_run(sample_run_state("run-1", "row-0", 1, None), false);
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

            // Second run on the same cell supersedes run-1 and releases its cached output.
            book.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "test".into(),
                        sequence: 2,
                    },
                    kind: "run_completed".into(),
                    actor: None,
                    state: None,
                    cell: None,
                    run: Some(RunChange::Upsert {
                        run: sample_run_state("run-2", "row-0", 1, None),
                    }),
                    edit: None,
                },
                w,
                cx,
            );
            assert!(!book.outputs.contains_key(&owner_1));
            assert!(!book.output_owner_pinned(&owner_1, w));
            assert_eq!(book.cached_output_bytes, 0);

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
fn expired_run_output_falls_back_to_retained_cell_output_distinguishes_transient_errors_and_pins_activity_fallback(
    cx: &mut TestAppContext,
) {
    use turbobook::protocol::{ErrorCause, SessionRefusal};

    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.test_transport = Some(TestNotebookTransport::default());
        let mut snap = state(1, "x = 1");
        snap.cells[0].result_revision = Some(1);
        snap.cells[0].result_actor = Some(sample_actor("test-actor"));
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
            book.upsert_run(sample_run_state("run-1", "cell", 1, None), false);
            // 1. Transient error must NOT permanently expire run-2 (separate cell so it doesn't
            // supersede run-1 on "cell").
            book.upsert_run(sample_run_state("run-2", "other-cell", 1, None), false);
            let owner_2 = OutputOwner::Run { id: "run-2".into() };
            let tok_2 = Arc::new(());
            book.outputs.insert(
                owner_2.clone(),
                LoadedOutput {
                    pending: Some(tok_2.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &owner_2,
                &tok_2,
                Err(anyhow::anyhow!("connection reset by peer")),
                w,
                cx,
            );
            assert!(!book.is_run_output_expired("run-2"));
            assert!(
                book.outputs
                    .get(&owner_2)
                    .and_then(|o| o.error.as_ref())
                    .is_some()
            );

            // 2. Permanent NotFound expires run-1, falls back to cell output when revision+actor
            // match, and blocks repeated load loops.
            let owner_1 = OutputOwner::Run { id: "run-1".into() };
            let tok_1 = Arc::new(());
            book.outputs.insert(
                owner_1.clone(),
                LoadedOutput {
                    pending: Some(tok_1.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &owner_1,
                &tok_1,
                Err(SessionRefusal {
                    code: "not_found".into(),
                    message: "output reference is no longer available".into(),
                    cause: Some(ErrorCause::NotFound),
                }
                .into()),
                w,
                cx,
            );
            assert!(book.is_run_output_expired("run-1"));
            assert!(!book.outputs.contains_key(&owner_1));
            assert_eq!(
                book.cell_fallback_range_for_run("cell", "run-1"),
                Some(cell_range.clone())
            );
            let expired_view = book.output(
                &OutputRange {
                    owner: owner_1.clone(),
                    count: 1,
                },
                w,
                cx,
            );
            assert_eq!(
                expired_view.error.as_deref(),
                Some(EXPIRED_RUN_OUTPUT_MESSAGE)
            );
            assert!(!book.outputs.contains_key(&owner_1));

            // 3. Open Activity panel inspecting run-1 -> cell fallback stays pinned under pressure.
            book.activity = true;
            book.activity_rows.push_front("run-1".into());
            book.shell.selected_run = Some("run-1".into());
            book.outputs.insert(
                cell_range.owner.clone(),
                LoadedOutput {
                    values: vec![OutputItem::Result(Arc::new(PresentedOutput::Text(
                        "retained".into(),
                    )))],
                    received: 1,
                    requested: 1,
                    estimated_bytes: 128,
                    ..Default::default()
                },
            );
            book.output_lru.push_back(cell_range.owner.clone());
            let victim = OutputOwner::Cell {
                id: "offscreen-victim".into(),
                generation: 1,
            };
            book.outputs.insert(
                victim.clone(),
                LoadedOutput {
                    received: 1,
                    requested: 1,
                    estimated_bytes: MAX_CACHED_OUTPUT_BYTES + 1,
                    ..Default::default()
                },
            );
            book.output_lru.push_back(victim.clone());
            book.cached_output_bytes = MAX_CACHED_OUTPUT_BYTES + 129;
            book.prune_output_cache(w);
            assert!(book.outputs.contains_key(&cell_range.owner));
            assert!(!book.outputs.contains_key(&victim));

            // 4. Changing result_revision invalidates the old run's cell fallback.
            book.state.as_mut().unwrap().cells[0].result_revision = Some(2);
            assert!(book.cell_fallback_range_for_run("cell", "run-1").is_none());
        })
        .unwrap();
}

#[gpui_kit::test]
fn output_lru_eviction_preserves_live_widget_value_and_pending_ipc(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let transport = FakeWidgetTransport::connected();
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.widgets.set_transport(transport.clone());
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
            let widget = sample_widget_presented("w_live", "LR", 1);
            book.complete_output(&owner, &token, Ok(vec![widget]), w, cx);
            let kgen = book.kernel_generation;
            book.schedule_widget_update_for_generation(
                "w_live".into(),
                serde_json::json!(8),
                kgen,
                w,
                cx,
            );

            // Evicting the cached output frees output bytes while retaining the live value and
            // scheduled 80ms debounced IPC update.
            book.evict_cached_output(&owner);
            assert_eq!(book.cached_output_bytes, 0);
            assert_eq!(book.widgets.value("w_live"), Some(&serde_json::json!(8)));
        })
        .unwrap();

    cx.background_executor
        .advance_clock(Duration::from_millis(100));
    cx.run_until_parked();
    assert_eq!(
        transport.delivered(),
        vec![("w_live".to_owned(), serde_json::json!(8))]
    );
}

#[gpui_kit::test]
fn output_lru_protects_overdraw_symmetrically_and_skips_notify_after_offscreen_eviction(
    cx: &mut TestAppContext,
) {
    use gpui_kit::base::Root;
    use std::{cell::Cell as Counter, rc::Rc};

    cx.update(gpui_kit::init);
    let book = cx.update(|cx| cx.new(|cx| Notebook::unconnected(None, cx)));
    let window = cx.open_window(gpui_kit::size(px(900.), px(400.)), |w, cx| {
        book.update(cx, |book, cx| {
            book.test_transport = Some(TestNotebookTransport::default());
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
            let viewport = book.scroll.viewport_bounds();
            let lower_overdraw = (0..30).find_map(|i| {
                let id = format!("row-{i}");
                let idx = *book.positions.get(&id)?;
                let b = book.scroll.bounds_for_item(idx)?;
                (!b.intersects(&viewport) && book.cell_within_overdraw(&id)).then_some(id)
            });
            let overdraw_owner = OutputOwner::Cell {
                id: lower_overdraw.expect("expected row in lower overdraw buffer"),
                generation: 1,
            };
            book.outputs
                .insert(overdraw_owner.clone(), LoadedOutput::default());
            assert!(book.output_owner_pinned(&overdraw_owner, w));

            // Offscreen completion exceeding byte budget evicts without notifying.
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
            let before = notify_count.get();
            book.complete_output(
                &offscreen,
                &token,
                Ok(vec![PresentedOutput::Text("offscreen".into())]),
                w,
                cx,
            );
            assert!(!book.outputs.contains_key(&offscreen));
            assert_eq!(notify_count.get(), before);
        });
    })
    .unwrap();

    // Scroll to middle (row-15) and verify upper overdraw rows are also pinned symmetrically.
    cx.update_window(window.into(), |_, w, cx| {
        book.update(cx, |book, cx| {
            book.enter_now("row-15", false, false, w, cx);
            book.scroll.scroll_to_reveal_item(15);
        });
        w.draw(cx).clear(cx);
    })
    .unwrap();
    cx.update_window(window.into(), |_, w, cx| {
        book.update(cx, |book, _| {
            let viewport = book.scroll.viewport_bounds();
            let upper_overdraw = (0..15).rev().find_map(|i| {
                let id = format!("row-{i}");
                let idx = *book.positions.get(&id)?;
                let b = book.scroll.bounds_for_item(idx)?;
                (!b.intersects(&viewport) && book.cell_within_overdraw(&id)).then_some(id)
            });
            if let Some(upper_id) = upper_overdraw {
                let owner = OutputOwner::Cell {
                    id: upper_id,
                    generation: 1,
                };
                book.outputs.insert(owner.clone(), LoadedOutput::default());
                assert!(book.output_owner_pinned(&owner, w));
            }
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
        snap.cells[0].source = "top_remote = 99\nmid = 2\nbottom = 3".into();
        snap.cells[1].source = "x = remote_conflict".into();
        snap.cells[2].source = "y = remote_publish_conflict".into();
        book.receive(snap, w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book
    });
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            // 1. Non-overlapping edit with reused revision -> 3-way merge.
            let (submission, _, _, _) = book
                .prepare_replacement_submission(
                    PendingCellReplacement {
                        id: "row-0".into(),
                        base_text: Arc::from("top = 1\nmid = 2\nbottom = 3"),
                        base_revision: Some(1),
                        source: "top = 1\nmid = 2\nbottom = 300".into(),
                        run: false,
                    },
                    w,
                    cx,
                )
                .expect("non-overlapping same-revision edit must three-way merge");
            assert!(matches!(
                submission,
                CellSubmission::Edit { ref source, .. }
                    if source == "top_remote = 99\nmid = 2\nbottom = 300"
            ));

            // 2. Conflicting Replace All opens conflict UI instead of overwriting.
            book.ensure_field("row-1", w, cx);
            assert!(
                book.prepare_replacement_submission(
                    PendingCellReplacement {
                        id: "row-1".into(),
                        base_text: Arc::from("x = original"),
                        base_revision: Some(1),
                        source: "x = local_replace".into(),
                        run: false,
                    },
                    w,
                    cx,
                )
                .is_none()
            );
            assert_eq!(
                book.fields["row-1"]
                    .conflict
                    .as_ref()
                    .unwrap()
                    .published
                    .as_deref(),
                Some("x = remote_conflict")
            );

            // 3. Conflicting publish_cell on reused revision opens conflict UI.
            book.ensure_field("row-2", w, cx);
            let field = book.fields.get_mut("row-2").unwrap();
            field.base = Arc::from("y = original");
            field.revision = Some(1);
            field
                .input
                .update(cx, |i, cx| i.set_value("y = local_draft", w, cx));
            book.publish_cell("row-2".into(), false, Box::new(|_, _, _| {}), w, cx);
            assert_eq!(
                book.fields["row-2"]
                    .conflict
                    .as_ref()
                    .unwrap()
                    .published
                    .as_deref(),
                Some("y = remote_publish_conflict")
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn deleted_cell_retains_unpublished_edits_clears_indicator_and_preserves_typing_or_ime_on_late_reply(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(4);
        for i in 0..4 {
            snap.cells[i].source = format!("orig_{i} = 1");
        }
        book.receive(snap, w, cx);
        book.enter_now("row-0", false, false, w, cx);
        for id in ["row-1", "row-2", "row-3"] {
            book.ensure_field(id, w, cx);
        }
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            // 1. Inactive deleted row-1 with unpublished edit stays reachable and cleans up on Discard.
            book.fields["row-1"].input.update(cx, |i, cx| {
                i.set_value("unsaved_row_1", w, cx);
                cx.emit(InputEvent::Change);
            });
            book.apply(
                SessionChange {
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
                },
                w,
                cx,
            );
            assert!(book.rows.iter().any(|r| r == "row-1"));
            assert!(book.has_cell_draft("row-1"));
            book.resolve_draft("row-1", false, w, cx);
            assert!(!book.rows.iter().any(|r| r == "row-1"));
            assert!(!book.has_cell_draft("row-1"));

            // 2. User-initiated delete clears dirty indicator in both reply-before-event and
            // event-before-reply orders, while preserving subsequent typing or IME composition!
            let snap_2 = book.capture_field_snapshot("row-2", cx);
            let snap_3 = book.capture_field_snapshot("row-3", cx);

            // row-2 untouched: delete reply removes field and clears unpublished indicator.
            book.finish_delete_cell_reply("row-2", 2, 1, false, snap_2, Ok(Reply::Ok), w, cx);
            assert!(!book.fields.contains_key("row-2"));
            assert!(!book.has_cell_draft("row-2"));

            // row-3 receives GPUI IME composition BEFORE late delete reply lands -> preserved!
            book.fields["row-3"].input.update(cx, |i, cx| {
                i.replace_and_mark_text_in_range(None, "nihao", None, w, cx);
            });
            book.finish_delete_cell_reply("row-3", 3, 1, false, snap_3, Ok(Reply::Ok), w, cx);
            assert!(
                book.fields.contains_key("row-3"),
                "late delete reply must not drop editor with active IME composition"
            );
            assert_eq!(
                book.fields["row-3"].input.read(cx).value(),
                "nihaoorig_3 = 1"
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn delete_and_undo_reconciles_retained_conflict_and_keeps_via_edit_even_after_late_delete_reply(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.test_transport = Some(TestNotebookTransport::default());
        let mut snap = many_cells(2);
        snap.cells[0].source = "x = 1".into();
        snap.cells[1].source = "y = 1".into();
        book.receive(snap, w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book.ensure_field("row-1", w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            let delete_snap_0 = book.capture_field_snapshot("row-0", cx);
            let delete_snap_1 = book.capture_field_snapshot("row-1", cx);
            book.fields["row-0"].input.update(cx, |i, cx| {
                i.set_value("x = local_edit", w, cx);
                cx.emit(InputEvent::Change);
            });

            // 1. Delete arrives -> retained as deleted-cell conflict (revision == None).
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
            assert_eq!(
                book.fields["row-0"].conflict.as_ref().unwrap().revision,
                None
            );

            // 2. Undo restores row-0 and row-1 at revision 2 BEFORE late Delete replies arrive.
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
                        cell: sample_cell_state("row-0", 2, "x = restored"),
                    }),
                    run: None,
                    edit: None,
                },
                w,
                cx,
            );
            book.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "test".into(),
                        sequence: 4,
                    },
                    kind: "undo".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Upsert {
                        index: 1,
                        cell: sample_cell_state("row-1", 2, "y = restored"),
                    }),
                    run: None,
                    edit: None,
                },
                w,
                cx,
            );

            // 3. Stale delete replies (deleted_revision = 1 < live revision 2) MUST be ignored!
            book.finish_delete_cell_reply(
                "row-0",
                0,
                1,
                false,
                delete_snap_0,
                Ok(Reply::Ok),
                w,
                cx,
            );
            book.finish_delete_cell_reply(
                "row-1",
                1,
                1,
                false,
                delete_snap_1,
                Ok(Reply::Ok),
                w,
                cx,
            );
            assert_eq!(
                book.fields["row-0"].conflict.as_ref().unwrap().revision,
                Some(2)
            );
            assert_eq!(book.fields["row-1"].input.read(cx).value(), "y = restored");

            // 4. "Keep my edits" via real `resolve_draft` submits Edit (not duplicate Add).
            book.test_transport
                .as_mut()
                .unwrap()
                .submitted_cells
                .clear();
            book.resolve_draft("row-0", true, w, cx);
            assert_eq!(
                book.test_transport.as_ref().unwrap().submitted_cells,
                vec![CellSubmission::Edit {
                    cell: "row-0".into(),
                    revision: 2,
                    source: "x = local_edit".into(),
                    run: None,
                }]
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn save_and_close_and_discard_and_close_preserve_typing_ime_multi_cell_and_programmatic_merges(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        cx.set_global(crate::Quitting(false));
    });
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(Some(PathBuf::from("/tmp/close.tb")), cx);
        let mut snap = many_cells(2);
        snap.cells[0].source = "a = 1".into();
        snap.cells[1].source = "b = 1".into();
        book.receive(snap, w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book.ensure_field("row-1", w, cx);
        book
    });
    cx.run_until_parked();

    // 1. Typing during Save-and-Close cancels attempt even if reverted back to original text.
    let attempt_1 = window
        .update(cx, |book, w, cx| {
            let id = book.begin_close_attempt();
            book.fields["row-0"].input.update(cx, |i, cx| {
                i.set_value("a = 2", w, cx);
                cx.emit(InputEvent::Change);
            });
            id
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            book.fields["row-0"].input.update(cx, |i, cx| {
                i.set_value("a = 1", w, cx);
                cx.emit(InputEvent::Change);
            });
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            assert!(!book.is_close_attempt_active(attempt_1));
            book.saved(
                Ok(Reply::Saved {
                    path: PathBuf::from("/tmp/close.tb"),
                    revision: 1,
                    drafts: Vec::new(),
                }),
                Some(attempt_1),
                w,
                cx,
            );
            assert!(!book.close.has_pending_close());

            // 2. Discard-and-Close locks editors read-only while CloseEditor is in flight;
            // error re-enables editing.
            let attempt_2 = book.begin_close_attempt();
            book.close.begin_closing_editor(attempt_2);
            assert!(book.source_readonly("row-0"));
            book.finish_close_editor_reply(attempt_2, Err(anyhow::anyhow!("close failed")), w, cx);
            assert!(!book.source_readonly("row-0"));

            // 3. Multi-cell publish + programmatic merged replacement keeps Save-and-Close active!
            book.fields["row-0"].input.update(cx, |i, cx| {
                i.set_value("a = 10", w, cx);
                cx.emit(InputEvent::Change);
            });
            book.fields["row-1"].input.update(cx, |i, cx| {
                i.set_value("b = 20", w, cx);
                cx.emit(InputEvent::Change);
            });
        })
        .unwrap();
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            let attempt_3 = book.begin_close_attempt();
            let merged_ack = AcceptedCell {
                cursor: Cursor {
                    session: "test".into(),
                    sequence: 2,
                },
                id: "row-0".into(),
                revision: 2,
                source: "a = 10\n# merged".into(),
            };
            book.state.as_mut().unwrap().cells[0].revision = 2;
            book.state.as_mut().unwrap().cells[0].source = "a = 10\n# merged".into();
            book.reconcile_publish_reply("row-0", "a = 10".into(), merged_ack, w, cx);
            assert!(
                book.is_close_attempt_active(attempt_3),
                "programmatic merge ack during multi-cell Save & Close must NOT cancel close"
            );
            assert!(book.has_cell_draft("row-1"));

            // 4. Uncommitted IME composition in ANY editor cancels Save-and-Close on both `saved`
            // and `finish_draft_reply`!
            book.fields["row-1"].input.update(cx, |i, cx| {
                i.set_value("b = 1", w, cx);
                i.replace_and_mark_text_in_range(None, "kanji", None, w, cx);
            });
            let attempt_ime = book.begin_close_attempt();
            book.saved(
                Ok(Reply::Saved {
                    path: PathBuf::from("/tmp/close.tb"),
                    revision: 2,
                    drafts: Vec::new(),
                }),
                Some(attempt_ime),
                w,
                cx,
            );
            assert!(!book.close.has_pending_close());

            let attempt_ime2 = book.begin_close_attempt();
            book.close.mark_awaiting_draft_clear(attempt_ime2);
            book.finish_draft_reply(None, Ok(Reply::Ok), w, cx);
            assert!(!book.close.has_pending_close());
        })
        .unwrap();
}

#[gpui_kit::test]
fn sql_into_and_connection_menu_capture_live_revision_and_skip_unchanged_commit(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = state(3, "SELECT 1");
        snap.cells[0].kind = CellKind::Sql;
        snap.cells[0].revision = 3;
        snap.cells[0].sql_into = Some("df1".into());
        snap.cells[0].sql_connection = Some("duckdb".into());
        book.receive(snap, w, cx);
        book
    });
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            // Unchanged blur skips SetSqlMeta so concurrent edit isn't clobbered.
            book.start_edit_sql_into("cell", Some("df1"), w, cx);
            book.state.as_mut().unwrap().cells[0].revision = 4;
            book.state.as_mut().unwrap().cells[0].sql_into = Some("df2".into());
            assert!(book.plan_commit_sql_into("cell", cx).is_none());

            // Edited input sends the captured revision (4), not the later concurrent revision (5).
            book.start_edit_sql_into("cell", Some("df2"), w, cx);
            book.state.as_mut().unwrap().cells[0].revision = 5;
            book.sql_into_edit
                .as_ref()
                .unwrap()
                .input
                .update(cx, |i, cx| i.set_value("df3", w, cx));
            assert_eq!(
                book.plan_commit_sql_into("cell", cx),
                Some(Request::SetSqlMeta {
                    id: "cell".into(),
                    expected_revision: Some(4),
                    connection: Some("duckdb".into()),
                    into: Some("df3".into()),
                })
            );

            // Connection menu reads live (sql_into, revision) at click time.
            assert_eq!(
                book.plan_set_sql_connection("cell", "warehouse".into()),
                Some(Request::SetSqlMeta {
                    id: "cell".into(),
                    expected_revision: Some(5),
                    connection: Some("warehouse".into()),
                    into: Some("df2".into()),
                })
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn export_ipynb_and_html_marks_uncommitted_edits_with_existing_results_as_stale(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let dir = tempfile::tempdir().unwrap();
    let ipynb_path = dir.path().join("edited.ipynb");
    let html_path = dir.path().join("edited.html");

    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(4);
        let actor = sample_actor("mac-1");
        let stream = |txt: &str| Output {
            kind: "stream".into(),
            name: Some("stdout".into()),
            text: Some(txt.into()),
            ..Default::default()
        };
        let specs = [
            ("print(1)", 2, Some(2), Some(actor.clone()), "1\n"),
            ("print('fresh')", 2, Some(2), Some(actor.clone()), "fresh\n"),
            (
                "print('max1')",
                u64::MAX,
                Some(u64::MAX),
                Some(actor),
                "max1\n",
            ),
            ("print('imported1')", 1, None, None, "imported1\n"),
        ];
        for (i, (src, rev, rrev, ract, out)) in specs.into_iter().enumerate() {
            snap.cells[i].source = src.into();
            snap.cells[i].revision = rev;
            snap.cells[i].result_revision = rrev;
            snap.cells[i].result_actor = ract;
            snap.cells[i].outputs = vec![stream(out)];
        }
        book.receive(snap, w, cx);
        book.enter_now("row-0", false, false, w, cx);
        for id in ["row-1", "row-2", "row-3"] {
            book.ensure_field(id, w, cx);
        }
        book
    });
    cx.run_until_parked();

    let (ipynb_spec, html_spec) = window
        .update(cx, |book, w, cx| {
            for (id, val) in [
                ("row-0", "print(2)"),
                ("row-2", "print('max2')"),
                ("row-3", "print('imported2')"),
            ] {
                book.fields[id]
                    .input
                    .update(cx, |i, cx| i.set_value(val, w, cx));
            }
            (
                book.collect_export_spec("Edited", cx),
                book.collect_export_spec("Edited", cx),
            )
        })
        .unwrap();

    assert_eq!(ipynb_spec.cells[3].stored.source_revision(), 2);
    assert_eq!(ipynb_spec.cells[3].stored.result_revision(), Some(0));
    assert!(ipynb_spec.cells[3].stored.result_actor().is_none());

    write_export_file(&ipynb_path, ExportFormat::Ipynb, ipynb_spec).unwrap();
    write_export_file(&html_path, ExportFormat::Html, html_spec).unwrap();

    let (reopened, _) = turbobook::storage::read_notebook(&ipynb_path).unwrap();
    assert_eq!(reopened.cells[0].source_revision(), 3);
    assert_eq!(reopened.cells[0].result_revision(), Some(2));
    assert_eq!(reopened.cells[1].source_revision(), 2);
    assert_eq!(reopened.cells[1].result_revision(), Some(2));
    assert_eq!(reopened.cells[2].source_revision(), u64::MAX - 1);
    assert_eq!(reopened.cells[2].result_revision(), Some(u64::MAX));
    assert_eq!(reopened.cells[3].result_revision(), Some(0));
    assert!(reopened.cells[3].result_actor().is_none());

    let html = std::fs::read_to_string(&html_path).unwrap();
    assert_eq!(html.matches("class=\"stale-warning\"").count(), 3);
}

#[gpui_kit::test]
fn destructive_drive_pull_blocks_all_mutations_and_resumes_after_completion(
    cx: &mut TestAppContext,
) {
    use turbobook::drive::{DriveSyncAction, DriveSyncOutcome, DriveSyncState};

    cx.update(gpui_kit::init);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pull-guard.tb");
    std::fs::write(&path, "{}").unwrap();

    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(Some(path.clone()), cx);
        book.test_transport = Some(TestNotebookTransport::default());
        let mut snap = many_cells(3);
        snap.id = "sess-guard".into();
        snap.path = Some(path.clone());
        snap.cells[2].kind = CellKind::Sql;
        snap.cells[2].sql_into = Some("df1".into());
        book.receive(snap, w, cx);
        book.upsert_run(scratch("scratch-1"), false);
        book.enter_now("row-0", false, false, w, cx);
        book.ensure_field("row-1", w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            // 1. In-flight publish, queued replacements, and sending_draft each block starting pull.
            let confirm = book.capture_drive_pull_confirm().unwrap();
            book.publishing = true;
            book.execute_drive_sync(false, true, true, Some(confirm.clone()), w, cx);
            assert!(
                book.test_transport
                    .as_ref()
                    .unwrap()
                    .drive_sync_requests
                    .is_empty()
            );
            book.publishing = false;

            book.pending_replacements.push_back(PendingCellReplacement {
                id: "row-1".into(),
                base_text: Arc::from("x = 1"),
                base_revision: Some(1),
                source: "x = 2".into(),
                run: false,
            });
            book.execute_drive_sync(false, true, true, Some(confirm.clone()), w, cx);
            assert!(
                book.test_transport
                    .as_ref()
                    .unwrap()
                    .drive_sync_requests
                    .is_empty()
            );
            book.pending_replacements.clear();

            book.sending_draft = true;
            book.execute_drive_sync(false, true, true, Some(confirm.clone()), w, cx);
            assert!(
                book.test_transport
                    .as_ref()
                    .unwrap()
                    .drive_sync_requests
                    .is_empty()
            );
            book.sending_draft = false;

            // 2. Active destructive pull blocks navigation publish, draft send, runs, keep-as-cell,
            // collapse controls/shortcuts, and SQL-into commits/starts!
            book.fields["row-0"].input.update(cx, |i, cx| {
                i.set_value("row_0_draft", w, cx);
                cx.emit(InputEvent::Change);
            });
            book.start_edit_sql_into("row-2", Some("df1"), w, cx);
            book.sql_into_edit
                .as_ref()
                .unwrap()
                .input
                .update(cx, |i, cx| i.set_value("df_typed", w, cx));

            let (sync_id, pre_pull) = book
                .begin_remote_drive_sync("op-guard-1".into(), true, cx)
                .expect("start destructive pull");
            {
                let t = book.test_transport.as_mut().unwrap();
                t.submitted_cells.clear();
                t.sent_drafts.clear();
                t.commands.clear();
            }

            book.enter("row-1", true, w, cx);
            book.fields["row-1"].input.update(cx, |i, cx| {
                i.set_value("typed_during_pull", w, cx);
                cx.emit(InputEvent::Change);
            });
            book.note_draft(w, cx);
            book.send_draft(w, cx);
            book.run_cell("row-0", w, cx);
            book.run_selected(Destination::Stay, w, cx);
            book.keep_run_as_cell("scratch-1".into(), w, cx);
            book.toggle_cell_collapsed("row-0", cx);
            book.toggle_output_collapsed("row-0", cx);
            book.commit_sql_into("row-2", w, cx);
            assert!(
                book.sql_into_edit.is_some(),
                "active sql_into input must stay open"
            );
            assert_eq!(
                book.sql_into_edit.as_ref().unwrap().input.read(cx).value(),
                "df_typed"
            );
            book.cancel_sql_into(cx);
            book.start_edit_sql_into("row-2", Some("df1"), w, cx);
            assert!(book.sql_into_edit.is_none());

            let t = book.test_transport.as_ref().unwrap();
            assert!(t.submitted_cells.is_empty());
            assert!(t.sent_drafts.is_empty());
            assert!(t.commands.is_empty());

            // 3. Complete destructive pull -> mutations and draft sync resume cleanly.
            book.state.as_mut().unwrap().cells[0].revision = 2;
            book.state.as_mut().unwrap().cells[0].source = "pulled_0".into();
            let mut confirmed = sample_session_state(2);
            confirmed.path = Some(path.clone());
            confirmed.last_drive_pull_outcome = Some(turbobook::protocol::DrivePullCompletion {
                operation_id: "op-guard-1".into(),
                committed: true,
                discard_drafts: true,
            });
            book.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-guard".into(),
                        sequence: 2,
                    },
                    kind: "drive_synced".into(),
                    actor: None,
                    state: Some(confirmed),
                    cell: None,
                    run: None,
                    edit: None,
                },
                w,
                cx,
            );
            book.finish_drive_sync_reply(
                crate::drive_ui::DriveSyncReplyContext {
                    pull: true,
                    discard_local: true,
                    expected_session_id: Some("sess-guard"),
                    sync_id: Some(sync_id),
                    operation_id: None,
                    pre_pull_drafts: &pre_pull,
                },
                Ok(Reply::DriveSynced(DriveSyncOutcome {
                    action: DriveSyncAction::Pulled,
                    conflict: false,
                    local_path: path.clone(),
                    drive: sample_drive_meta("f1", DriveSyncState::Synced),
                    remote: None,
                })),
                w,
                cx,
            );
            assert!(!book.has_pending_destructive_pull());
            assert_eq!(book.fields["row-0"].input.read(cx).value(), "pulled_0");
            assert_eq!(
                book.fields["row-1"].input.read(cx).value(),
                "typed_during_pull"
            );

            book.keep_run_as_cell("scratch-1".into(), w, cx);
            book.toggle_cell_collapsed("row-0", cx);
            book.toggle_output_collapsed("row-0", cx);
            assert_eq!(book.test_transport.as_ref().unwrap().commands.len(), 3);
        })
        .unwrap();
}

#[gpui_kit::test]
fn destructive_drive_pull_preserves_drafts_on_failure_aba_edit_and_ime(cx: &mut TestAppContext) {
    use turbobook::drive::{DriveSyncAction, DriveSyncOutcome, DriveSyncState};

    cx.update(gpui_kit::init);
    let path = PathBuf::from("/tmp/aba-pull.tb");
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(Some(path.clone()), cx);
        book.test_transport = Some(TestNotebookTransport::default());
        let mut snap = many_cells(3);
        snap.id = "sess-aba".into();
        snap.path = Some(path.clone());
        book.receive(snap, w, cx);
        book.enter_now("row-0", false, false, w, cx);
        book.ensure_field("row-1", w, cx);
        book.ensure_field("row-2", w, cx);
        for (id, text) in [("row-0", "x = 1"), ("row-1", "y = 1"), ("row-2", "z = 1")] {
            book.fields[id].input.update(cx, |i, cx| {
                i.set_value(text, w, cx);
                cx.emit(InputEvent::Change);
            });
        }
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            // 1. Failed pull preserves all local drafts.
            let pre_fail = book.snapshot_local_drafts_for_pull(cx);
            book.finish_drive_sync_reply(
                crate::drive_ui::DriveSyncReplyContext {
                    pull: true,
                    discard_local: true,
                    expected_session_id: Some("sess-aba"),
                    sync_id: None,
                    operation_id: None,
                    pre_pull_drafts: &pre_fail,
                },
                Err(anyhow::anyhow!("network timeout")),
                w,
                cx,
            );
            assert_eq!(book.fields["row-0"].input.read(cx).value(), "x = 1");

            // 2. Start destructive pull, then perform ABA edit on row-0 (x=1 -> x=2 -> x=1)
            // and active IME composition on row-2, leaving row-1 untouched.
            let (sync_id, pre_pull) = book
                .begin_remote_drive_sync("op-aba".into(), true, cx)
                .expect("start pull");
            book.fields["row-0"].input.update(cx, |i, cx| {
                i.set_value("x = 2", w, cx);
                cx.emit(InputEvent::Change);
            });
            (sync_id, pre_pull)
        })
        .unwrap();
    cx.run_until_parked();
    let (sync_id, pre_pull) = window
        .update(cx, |book, w, cx| {
            book.fields["row-0"].input.update(cx, |i, cx| {
                i.set_value("x = 1", w, cx);
                cx.emit(InputEvent::Change);
            });
            book.fields["row-2"].input.update(cx, |i, cx| {
                i.replace_and_mark_text_in_range(None, "ime", None, w, cx);
            });
            let active = book.drive_sync.active_destructive_pull().unwrap();
            (active.id, active.drafts().unwrap().clone())
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            assert!(!book.field_confirmed_for_destructive_pull_discard("row-0", w, cx));
            assert!(book.field_confirmed_for_destructive_pull_discard("row-1", w, cx));
            assert!(!book.field_confirmed_for_destructive_pull_discard("row-2", w, cx));

            let mut pulled = book.state.clone().unwrap();
            pulled.event = 2;
            pulled.last_drive_pull_outcome = Some(turbobook::protocol::DrivePullCompletion {
                operation_id: "op-aba".into(),
                committed: true,
                discard_drafts: true,
            });
            for (i, src) in ["remote_0", "remote_1", "remote_2"].into_iter().enumerate() {
                pulled.cells[i].source = src.into();
            }
            book.receive(pulled, w, cx);
            book.finish_drive_sync_reply(
                crate::drive_ui::DriveSyncReplyContext {
                    pull: true,
                    discard_local: true,
                    expected_session_id: Some("sess-aba"),
                    sync_id: Some(sync_id),
                    operation_id: None,
                    pre_pull_drafts: &pre_pull,
                },
                Ok(Reply::DriveSyncCommittedWithError {
                    outcome: DriveSyncOutcome {
                        action: DriveSyncAction::Pulled,
                        conflict: false,
                        local_path: path.clone(),
                        drive: sample_drive_meta("f1", DriveSyncState::Dirty),
                        remote: None,
                    },
                    message: "manifest write failed".into(),
                }),
                w,
                cx,
            );

            assert_eq!(book.fields["row-0"].input.read(cx).value(), "x = 1");
            assert_eq!(book.fields["row-1"].input.read(cx).value(), "remote_1");
            assert_eq!(book.fields["row-2"].input.read(cx).value(), "imez = 1");
        })
        .unwrap();
}

#[gpui_kit::test]
fn same_session_projection_preserves_live_widgets_debounce_and_typed_stdin(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let transport = FakeWidgetTransport::connected();
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.widgets.set_transport(transport.clone());
        let mut snap = many_cells(2);
        snap.id = "sess-1".into();
        snap.stdin_prompt = Some(turbobook::protocol::StdinPrompt {
            run: "run-stdin".into(),
            sequence: 7,
            prompt: "Name?".into(),
            password: false,
        });
        book.receive(snap, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            prove_cell_run_in_current_kernel(book, "row-0", "run-0");
            prove_cell_run_in_current_kernel(book, "row-1", "run-1");
            for (cell, wid, val) in [("row-0", "w_keep", 1), ("row-1", "w_obsolete", 2)] {
                let owner = OutputOwner::Cell {
                    id: cell.into(),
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
                    Ok(vec![sample_widget_presented(wid, wid, val)]),
                    w,
                    cx,
                );
            }
            let kgen = book.kernel_generation;
            book.schedule_widget_update_for_generation(
                "w_keep".into(),
                serde_json::json!(42),
                kgen,
                w,
                cx,
            );
            book.ensure_stdin_input("run-stdin", 7, "Name?", false, w, cx);
            book.stdin_input
                .as_ref()
                .unwrap()
                .2
                .update(cx, |i, cx| i.set_value("alice", w, cx));

            // 1. Same-session Projection: row-0 + stdin (run-stdin, 7) survive; row-1 disappears.
            let mut st = sample_session_state(2);
            st.stdin_prompt = Some(turbobook::protocol::StdinPrompt {
                run: "run-stdin".into(),
                sequence: 7,
                prompt: "Name?".into(),
                password: false,
            });
            let mut c0 = sample_cell_state("row-0", 1, "x = 1");
            c0.outputs.owner = OutputOwner::Cell {
                id: "row-0".into(),
                generation: 1,
            };
            c0.outputs.count = 1;
            book.project_with_reconnect_at_epoch(
                sample_projection_with_state("sess-1", 2, st, vec![c0]),
                false,
                1,
                w,
                cx,
            );
            assert_eq!(book.widgets.value("w_keep"), Some(&serde_json::json!(42)));
            assert!(book.widgets.value("w_obsolete").is_none());
            assert_eq!(
                book.stdin_input.as_ref().unwrap().2.read(cx).value(),
                "alice"
            );

            // 2. Different stdin sequence clears stdin_input; different session resets everything.
            let mut st2 = sample_session_state(3);
            st2.stdin_prompt = Some(turbobook::protocol::StdinPrompt {
                run: "run-stdin".into(),
                sequence: 8,
                prompt: "Next?".into(),
                password: false,
            });
            book.project_with_reconnect_at_epoch(
                sample_projection_with_state("sess-1", 3, st2, Vec::new()),
                false,
                2,
                w,
                cx,
            );
            assert!(book.stdin_input.is_none());

            book.project_with_reconnect_at_epoch(
                sample_projection("sess-2", 1, Vec::new()),
                false,
                3,
                w,
                cx,
            );
            assert!(!book.widgets.has_live_widgets());
        })
        .unwrap();
}

#[gpui_kit::test]
fn widget_updates_enforce_one_in_flight_three_attempt_exhaustion_retry_and_client_id_lifecycle(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let transport = FakeWidgetTransport::connected();
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.widgets.set_transport(transport.clone());
        let mut snap = many_cells(2);
        snap.id = "sess-w".into();
        snap.kernel_generation = 1;
        book.receive(snap, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            prove_cell_run_in_current_kernel(book, "row-0", "run-0");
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
                Ok(vec![sample_widget_presented("w1", "Step", 0)]),
                w,
                cx,
            );

            // 1. Strict 1-in-flight: 10 in flight while 20 and 30 arrive -> coalesces to 30 and
            // sends 30 strictly after 10 completes.
            transport.set_defer_ok(true);
            book.send_widget_update_for_generation(
                "w1".into(),
                serde_json::json!(10),
                Some(1),
                w,
                cx,
            );
            book.send_widget_update_for_generation(
                "w1".into(),
                serde_json::json!(20),
                Some(1),
                w,
                cx,
            );
            book.send_widget_update_for_generation(
                "w1".into(),
                serde_json::json!(30),
                Some(1),
                w,
                cx,
            );
            assert_eq!(transport.dispatched().len(), 1);
            assert_eq!(transport.dispatched()[0].value, serde_json::json!(10));
            assert!(transport.deliver_next(book, w, cx));
            assert_eq!(transport.dispatched().len(), 2);
            assert_eq!(transport.dispatched()[1].value, serde_json::json!(30));
            assert!(transport.deliver_next(book, w, cx));
            transport.set_defer_ok(false);

            // 2. Client ID survives same-session disconnect+reconnect, rotates on restart/new session.
            let cid_1 = book.widget_client_id.clone();
            book.disconnect_session();
            transport.set_connected(false);
            book.send_widget_update_for_generation(
                "w1".into(),
                serde_json::json!(40),
                Some(1),
                w,
                cx,
            );
            transport.set_connected(true);
            let mut same_proj = sample_projection(
                "sess-w",
                2,
                vec![CellState {
                    outputs: OutputRange {
                        owner: owner.clone(),
                        count: 1,
                    },
                    result_revision: Some(1),
                    ..sample_cell_state("row-0", 1, "x = 1")
                }],
            );
            same_proj.state.kernel_generation = 1;
            book.project_with_reconnect_at_epoch(same_proj, true, 10, w, cx);
            assert_eq!(book.widget_client_id, cid_1);
            assert!(
                transport
                    .delivered()
                    .iter()
                    .any(|(id, v)| id == "w1" && v == &serde_json::json!(40))
            );

            // 3. Isolated transport failure retries exactly 3 total transmissions (1 + 2 backoff)
            // then surfaces an explicit retryable error preserved across ordinary snapshots.
            transport.clear_dispatched();
            transport.clear_delivered();
            for _ in 0..3 {
                transport.push_error(broken_pipe_error());
            }
            book.send_widget_update_for_generation(
                "w1".into(),
                serde_json::json!(50),
                Some(1),
                w,
                cx,
            );
            assert_eq!(transport.dispatched().len(), 1);
        })
        .unwrap();

    for ms in [260_u64, 520] {
        cx.background_executor
            .advance_clock(Duration::from_millis(ms));
        cx.run_until_parked();
    }

    window
        .update(cx, |book, w, cx| {
            assert_eq!(transport.dispatched().len(), 3);
            assert!(book.widgets.failed_error("w1").is_some());

            // Ordinary mid-stream same-session projection preserves exhausted error.
            let mut ord = sample_projection(
                "sess-w",
                3,
                vec![CellState {
                    outputs: OutputRange {
                        owner: OutputOwner::Cell {
                            id: "row-0".into(),
                            generation: 1,
                        },
                        count: 1,
                    },
                    result_revision: Some(1),
                    ..sample_cell_state("row-0", 1, "x = 1")
                }],
            );
            ord.state.kernel_generation = 1;
            book.project_with_reconnect_at_epoch(ord, false, 11, w, cx);
            assert!(book.widgets.failed_error("w1").is_some());
            assert_eq!(transport.dispatched().len(), 3);

            // Manual retry dispatches cleanly and clears error.
            book.retry_failed_widget_update("w1", w, cx);
            assert!(book.widgets.failed_error("w1").is_none());
            assert_eq!(
                transport.delivered(),
                vec![("w1".to_owned(), serde_json::json!(50))]
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn kernel_generation_lifecycle_rejects_stale_projections_and_resets_on_restart_or_worker_loss(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let transport = FakeWidgetTransport::connected();
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.test_transport = Some(TestNotebookTransport::default());
        book.widgets.set_transport(transport.clone());
        let mut snap = state(1, "x = 1");
        snap.id = "sess-kg".into();
        snap.kernel_generation = 1;
        book.receive(snap, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            let cid_1 = book.widget_client_id.clone();
            book.send_widget_update_for_generation(
                "w1".into(),
                serde_json::json!(1),
                Some(1),
                w,
                cx,
            );

            // 1. Client-side Restart Kernel command MUST NOT prematurely reset widget_client_id.
            book.restart_kernel(None, w, cx);
            assert_eq!(book.widget_client_id, cid_1);
            assert_eq!(book.kernel_generation, Some(1));

            // 2. External kernel restart (gen 1 -> 2) rotates widget_client_id and clears widgets.
            let mut p2 = sample_projection("sess-kg", 5, Vec::new());
            p2.state.kernel_generation = 2;
            book.project_with_reconnect_at_epoch(p2, false, 2, w, cx);
            let cid_2 = book.widget_client_id.clone();
            assert_ne!(cid_2, cid_1);
            assert_eq!(book.kernel_generation, Some(2));
            assert!(!book.widgets.has_live_widgets());

            // 3. Stale older same-session projection (event 4 < 5, gen 1) MUST be rejected before
            // mutating kernel_generation or widgets!
            book.send_widget_update_for_generation(
                "w2".into(),
                serde_json::json!(2),
                Some(2),
                w,
                cx,
            );
            let mut stale = sample_projection("sess-kg", 4, Vec::new());
            stale.state.kernel_generation = 1;
            book.project_with_reconnect_at_epoch(stale, false, 3, w, cx);
            assert_eq!(book.kernel_generation, Some(2));
            assert_eq!(book.widget_client_id, cid_2);
            assert_eq!(book.widgets.value("w2"), Some(&serde_json::json!(2)));

            // 4. Worker loss / SwitchBackend advancing generation (2 -> 3) rotates client_id again.
            let mut switched = state(6, "x = 1");
            switched.id = "sess-kg".into();
            switched.kernel_generation = 3;
            book.receive(switched, w, cx);
            assert_ne!(book.widget_client_id, cid_2);
            assert_eq!(book.kernel_generation, Some(3));
        })
        .unwrap();
}

#[gpui_kit::test]
fn widget_interactivity_renders_pre_restart_and_unproven_statically_while_keeping_live_run_interactive(
    cx: &mut TestAppContext,
) {
    use gpui_kit::{
        Entity, IntoElement, ParentElement as _, Render, Role, base::Root, test::TestWindowExt as _,
    };

    struct CellWidgetHarness {
        book: Entity<Notebook>,
        owner_a: OutputOwner,
        owner_b: OutputOwner,
        spec_a: crate::widgets::WidgetSpec,
        spec_b: crate::widgets::WidgetSpec,
    }
    impl Render for CellWidgetHarness {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.book.update(cx, |book, cx| {
                let colors = crate::appearance::Colors::from(cx);
                let render_for_owner =
                    |book: &mut Notebook,
                     owner: &OutputOwner,
                     spec: &crate::widgets::WidgetSpec,
                     window: &mut Window,
                     cx: &mut Context<Notebook>| {
                        if let Some(kgen) = book.output_owner_interactive_generation(owner) {
                            book.render_widget_output_for_generation(spec, kgen, colors, window, cx)
                        } else {
                            Notebook::render_static_widget_output(spec, colors, cx)
                        }
                    };
                let el_a = render_for_owner(book, &self.owner_a, &self.spec_a, window, cx);
                let el_b = render_for_owner(book, &self.owner_b, &self.spec_b, window, cx);
                gpui_kit::div().child(el_a).child(el_b)
            })
        }
    }

    cx.update(gpui_kit::init);
    let transport = FakeWidgetTransport::connected();
    let book = cx.update(|cx| cx.new(|cx| Notebook::unconnected(None, cx)));
    let owner_a = OutputOwner::Cell {
        id: "row-0".into(),
        generation: 1,
    };
    let owner_b = OutputOwner::Run {
        id: "run-live".into(),
    };
    let spec_a = crate::widgets::WidgetSpec::Checkbox {
        widget_id: "w_shared".into(),
        label: "Old".into(),
        value: false,
    };
    let spec_b = crate::widgets::WidgetSpec::Checkbox {
        widget_id: "w_shared".into(),
        label: "Live".into(),
        value: false,
    };

    let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
        book.update(cx, |book, cx| {
            book.widgets.set_transport(transport.clone());
            let mut snap = many_cells(2);
            snap.id = "sess-int".into();
            snap.kernel_generation = 2;
            snap.cells[0].previous_session = true;
            snap.cells[0].result_revision = Some(1);
            book.receive(snap, w, cx);
            // Unproven cell (gen 0/previous_session) stays static; live run in gen 2 stays interactive!
            let mut live_run = sample_run_state("run-live", "row-0", 1, Some(2));
            live_run.outcome = None;
            book.upsert_run_with_kernel_generation(live_run, false, Some(2));
        });
        let view = cx.new(|_| CellWidgetHarness {
            book: book.clone(),
            owner_a: owner_a.clone(),
            owner_b: owner_b.clone(),
            spec_a: spec_a.clone(),
            spec_b: spec_b.clone(),
        });
        Root::new(view, w, cx)
    });

    cx.update_window(window.into(), |_, w, cx| {
        w.render_frame(cx);
        book.update(cx, |book, cx| {
            assert_eq!(book.output_owner_interactive_generation(&owner_a), None);
            assert_eq!(
                book.output_owner_interactive_generation(&owner_b),
                Some(Some(2))
            );

            // Update bound to pre-restart generation 0 MUST be dropped and never touch gen-2 widget.
            book.send_widget_update_for_generation(
                "w_shared".into(),
                serde_json::json!(true),
                Some(0),
                w,
                cx,
            );
            assert!(transport.dispatched().is_empty());
        });
        let cb_id = (
            gpui_kit::ElementId::from("widget-checkbox"),
            gpui_kit::SharedString::from("w_shared"),
        );
        let cb = w.find(cb_id);
        assert_eq!(cb.role(), Some(Role::CheckBox));
        assert_eq!(cb.label(), Some("Live"));
    })
    .unwrap();
}

#[gpui_kit::test]
fn resumed_stream_and_reconnect_projection_verify_widgets_prune_replaced_and_gate_timers(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let transport = FakeWidgetTransport::connected();
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.test_transport = Some(TestNotebookTransport::default());
        book.widgets.set_transport(transport.clone());
        let mut snap = many_cells(2);
        snap.id = "sess-res".into();
        snap.event = 10;
        snap.kernel_generation = 1;
        book.receive(snap, w, cx);
        book
    });
    cx.run_until_parked();

    let probe_gen_2 = window
        .update(cx, |book, w, cx| {
            for (cell, run, wid) in [
                ("row-0", "run-0", "w_replaced"),
                ("row-1", "run-1", "w_keep"),
            ] {
                prove_cell_run_in_current_kernel(book, cell, run);
                let owner = OutputOwner::Cell {
                    id: cell.into(),
                    generation: 1,
                };
                book.cell_outputs.insert(
                    cell.into(),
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
                book.complete_output(
                    &owner,
                    &tok,
                    Ok(vec![sample_widget_presented(wid, wid, 1)]),
                    w,
                    cx,
                );
            }

            // 1. StreamFrame::Resumed with live widgets & ZERO pending updates still arms replay!
            book.stream_frame(
                Ok(received_frame(
                    StreamFrame::Resumed(Cursor {
                        session: "sess-res".into(),
                        sequence: 10,
                    }),
                    true,
                    2,
                )),
                w,
                cx,
            );
            assert!(book.is_resumed_widget_replay_pending());
            let stale_probe_gen = book.reconnect.probe_generation();

            // User edits both widgets while replay is active -> debounced & direct sends are gated!
            book.schedule_widget_update_for_generation(
                "w_replaced".into(),
                serde_json::json!(99),
                Some(1),
                w,
                cx,
            );
            book.send_widget_update_for_generation(
                "w_keep".into(),
                serde_json::json!(77),
                Some(1),
                w,
                cx,
            );
            assert!(transport.dispatched().is_empty());

            // 2. Second resume advances probe_generation; stale probe reply MUST be ignored.
            book.stream_frame(
                Ok(received_frame(
                    StreamFrame::Resumed(Cursor {
                        session: "sess-res".into(),
                        sequence: 10,
                    }),
                    true,
                    3,
                )),
                w,
                cx,
            );
            let probe_gen_2 = book.reconnect.probe_generation();
            book.finish_resumed_status_reply(
                "sess-res",
                stale_probe_gen,
                sample_status_probe(
                    "sess-res",
                    10,
                    None,
                    1,
                    sample_drive_status(false, None, None),
                ),
                w,
                cx,
            );
            assert!(book.is_resumed_widget_replay_pending());
            assert!(transport.dispatched().is_empty());

            // 3. Current status probe reports event 11 (> 10): MUST NOT jump event or flush yet!
            book.finish_resumed_status_reply(
                "sess-res",
                probe_gen_2,
                sample_status_probe(
                    "sess-res",
                    11,
                    None,
                    1,
                    sample_drive_status(false, None, None),
                ),
                w,
                cx,
            );
            assert_eq!(book.state.as_ref().unwrap().event, 10);
            assert!(book.is_resumed_widget_replay_pending());
            probe_gen_2
        })
        .unwrap();

    // Debounce timer firing during active replay must NOT dispatch either widget!
    cx.background_executor
        .advance_clock(Duration::from_millis(120));
    cx.run_until_parked();
    assert!(transport.dispatched().is_empty());

    window
        .update(cx, |book, w, cx| {
            // 4. Missed change at seq 11 bumps row-0 to generation 2 (now unverified) and finishes
            // replay catchup -> verified w_keep flushes ONCE; unverified w_replaced stays blocked!
            let _ = probe_gen_2;
            let mut c0 = sample_cell_state("row-0", 2, "print('plain')");
            c0.outputs = OutputRange {
                owner: OutputOwner::Cell {
                    id: "row-0".into(),
                    generation: 2,
                },
                count: 1,
            };
            book.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-res".into(),
                        sequence: 11,
                    },
                    kind: "run_finished".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Upsert { index: 0, cell: c0 }),
                    run: None,
                    edit: None,
                },
                w,
                cx,
            );
            assert!(!book.is_resumed_widget_replay_pending());
            assert_eq!(
                transport.delivered(),
                vec![("w_keep".to_owned(), serde_json::json!(77))]
            );

            // 5. Hydrating row-0 gen 2 with plain text prunes w_replaced with ZERO dispatches!
            let owner_new = OutputOwner::Cell {
                id: "row-0".into(),
                generation: 2,
            };
            let tok = Arc::new(());
            book.outputs.insert(
                owner_new.clone(),
                LoadedOutput {
                    pending: Some(tok.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &owner_new,
                &tok,
                Ok(vec![PresentedOutput::Text("plain".into())]),
                w,
                cx,
            );
            assert!(book.widgets.value("w_replaced").is_none());
            assert_eq!(transport.dispatched().len(), 1);
        })
        .unwrap();
}

#[gpui_kit::test]
fn failed_output_read_blocks_widget_across_owners_exposes_inline_retry_and_flushes_on_clear_or_delete(
    cx: &mut TestAppContext,
) {
    use gpui_kit::{Entity, IntoElement, Render, base::Root, test::TestWindowExt as _};

    struct MultiOwnerHarness {
        book: Entity<Notebook>,
        spec: crate::widgets::WidgetSpec,
    }
    impl Render for MultiOwnerHarness {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.book.update(cx, |book, cx| {
                let kgen = book.kernel_generation;
                book.render_widget_output_for_generation(
                    &self.spec,
                    kgen,
                    crate::appearance::Colors::from(cx),
                    window,
                    cx,
                )
            })
        }
    }

    cx.update(gpui_kit::init);
    let transport = FakeWidgetTransport::connected();
    let book = cx.update(|cx| cx.new(|cx| Notebook::unconnected(None, cx)));
    let spec = crate::widgets::WidgetSpec::Slider {
        widget_id: "w_multi".into(),
        label: "Shared".into(),
        value: 1.0,
        min: 0.0,
        max: 100.0,
        step: 1.0,
        is_int: true,
    };

    let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
        book.update(cx, |book, cx| {
            book.test_transport = Some(TestNotebookTransport::default());
            book.widgets.set_transport(transport.clone());
            let mut snap = many_cells(3);
            snap.id = "sess-mo".into();
            snap.kernel_generation = 1;
            book.receive(snap, w, cx);

            for (cell, run) in [("row-0", "run-0"), ("row-1", "run-1"), ("row-2", "run-2")] {
                prove_cell_run_in_current_kernel(book, cell, run);
                let owner = OutputOwner::Cell {
                    id: cell.into(),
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
                let wid = if cell == "row-2" {
                    "w_sibling"
                } else {
                    "w_multi"
                };
                book.complete_output(
                    &owner,
                    &tok,
                    Ok(vec![sample_widget_presented(wid, wid, 1)]),
                    w,
                    cx,
                );
            }

            // Reconnect projection bumps all 3 cells to generation 2 while keeping matching runs.
            let cells: Vec<_> = (0..3)
                .map(|i| {
                    let mut c = sample_cell_state(&format!("row-{i}"), 1, "x = 1");
                    c.outputs = OutputRange {
                        owner: OutputOwner::Cell {
                            id: format!("row-{i}"),
                            generation: 2,
                        },
                        count: 1,
                    };
                    c.result_revision = Some(1);
                    c
                })
                .collect();
            let mut proj = sample_projection("sess-mo", 2, cells);
            proj.state.kernel_generation = 1;
            proj.runs = vec![
                sample_run_state("run-0", "row-0", 1, Some(1)),
                sample_run_state("run-1", "row-1", 1, Some(1)),
                sample_run_state("run-2", "row-2", 1, Some(1)),
            ];
            book.project_with_reconnect_at_epoch(proj, true, 5, w, cx);

            book.send_widget_update_for_generation(
                "w_multi".into(),
                serde_json::json!(55),
                Some(1),
                w,
                cx,
            );
            book.send_widget_update_for_generation(
                "w_sibling".into(),
                serde_json::json!(88),
                Some(1),
                w,
                cx,
            );

            // Fail reads for both owners of w_multi; succeed for w_sibling's owner ->
            // ONLY w_sibling flushes; w_multi remains blocked and surfaces verification error!
            for cid in ["row-0", "row-1"] {
                let owner = OutputOwner::Cell {
                    id: cid.into(),
                    generation: 2,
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
                book.complete_output(&owner, &tok, Err(broken_pipe_error()), w, cx);
            }
            let owner_sib = OutputOwner::Cell {
                id: "row-2".into(),
                generation: 2,
            };
            let tok_sib = Arc::new(());
            book.outputs.insert(
                owner_sib.clone(),
                LoadedOutput {
                    pending: Some(tok_sib.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &owner_sib,
                &tok_sib,
                Ok(vec![sample_widget_presented("w_sibling", "w_sibling", 1)]),
                w,
                cx,
            );
            assert_eq!(
                transport.delivered(),
                vec![("w_sibling".to_owned(), serde_json::json!(88))]
            );
            assert!(book.widget_verification_error("w_multi").is_some());
        });
        let view = cx.new(|_| MultiOwnerHarness {
            book: book.clone(),
            spec: spec.clone(),
        });
        Root::new(view, w, cx)
    });

    cx.update_window(window.into(), |_, w, cx| {
        w.render_frame(cx);
        let retry_btn = (
            gpui_kit::ElementId::from("widget-verify-retry"),
            gpui_kit::SharedString::from("w_multi"),
        );
        assert_eq!(w.find(retry_btn).label(), Some("Retry"));

        book.update(cx, |book, cx| {
            // 1. Deleting row-1 (1 of 2 unverified owners) keeps w_multi blocked.
            book.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-mo".into(),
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
            assert!(book.is_widget_awaiting_reconnect_verification("w_multi"));
            assert_eq!(transport.delivered().len(), 1);

            // 2. Also add a surviving verified live owner (`row-2`), then clear `row-0`
            // (the LAST unverified owner) -> w_multi clears verification error and flushes ONCE!
            let surviving_owner = OutputOwner::Cell {
                id: "row-2".into(),
                generation: 2,
            };
            book.widgets
                .record_widget_owner("w_multi".into(), surviving_owner);
            let mut cleared = sample_cell_state("row-0", 2, "x = 2");
            cleared.outputs = OutputRange {
                owner: OutputOwner::Cell {
                    id: "row-0".into(),
                    generation: 3,
                },
                count: 0,
            };
            book.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-mo".into(),
                        sequence: 4,
                    },
                    kind: "outputs_cleared".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Upsert {
                        index: 0,
                        cell: cleared,
                    }),
                    run: None,
                    edit: None,
                },
                w,
                cx,
            );
            assert!(!book.is_widget_awaiting_reconnect_verification("w_multi"));
            assert_eq!(
                transport.delivered(),
                vec![
                    ("w_sibling".to_owned(), serde_json::json!(88)),
                    ("w_multi".to_owned(), serde_json::json!(55)),
                ]
            );
        });
    })
    .unwrap();
}

#[gpui_kit::test]
fn cell_delete_and_projection_keep_only_latest_completed_producing_run_owners(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let transport = FakeWidgetTransport::connected();
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.widgets.set_transport(transport.clone());
        let mut snap = many_cells(2);
        snap.id = "sess-run-own".into();
        snap.kernel_generation = 1;
        book.receive(snap, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            // Register widgets on a superseded run and on a deleted cell's run.
            book.upsert_run_with_kernel_generation(
                sample_run_state("run-old", "row-1", 1, Some(1)),
                false,
                Some(1),
            );
            book.upsert_run_with_kernel_generation(
                sample_run_state("run-latest", "row-1", 1, Some(1)),
                false,
                Some(1),
            );
            book.upsert_run_with_kernel_generation(
                sample_run_state("run-del", "row-0", 1, Some(1)),
                false,
                Some(1),
            );
            for (run_id, wid) in [
                ("run-old", "w_old"),
                ("run-latest", "w_latest"),
                ("run-del", "w_del"),
            ] {
                let owner = OutputOwner::Run { id: run_id.into() };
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
                    Ok(vec![sample_widget_presented(wid, wid, 1)]),
                    w,
                    cx,
                );
                book.widgets.set_value(wid, serde_json::json!(1));
            }

            // 1. Deleting row-0 prunes run-del's widget owner.
            book.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-run-own".into(),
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
            assert!(!book.widgets.has_widget_owner("w_del"));
            assert!(book.widgets.value("w_del").is_none());

            // 2. Projection containing both run-old and run-latest keeps ONLY latest producing run.
            let mut c1 = sample_cell_state("row-1", 1, "x = 1");
            c1.outputs.count = 1;
            c1.result_revision = Some(1);
            c1.result_actor = Some(sample_actor("test-actor"));
            let mut proj = sample_projection("sess-run-own", 3, vec![c1]);
            proj.state.kernel_generation = 1;
            proj.runs = vec![
                sample_run_state("run-old", "row-1", 1, Some(1)),
                sample_run_state("run-latest", "row-1", 1, Some(1)),
            ];
            book.project_with_reconnect_at_epoch(proj, true, 4, w, cx);
            assert!(!book.widgets.has_widget_owner("w_old"));
            assert!(book.widgets.value("w_old").is_none());
            assert!(book.widgets.has_widget_owner("w_latest"));
            assert!(book.widgets.value("w_latest").is_some());
        })
        .unwrap();
}

#[gpui_kit::test]
fn fresh_subscription_recovery_preserves_actor_and_in_flight_replies_and_retries_obsolete_projections(
    cx: &mut TestAppContext,
) {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::net::UnixListener;
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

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
    let make_proj = move |path: &Path, seq: u64, source: &str| {
        let mut st = sample_session_state(seq);
        st.path = Some(path.to_path_buf());
        st.saved_revision = 1;
        st.draft_generation = 1;
        sample_projection_with_state(
            session_id,
            seq,
            st,
            vec![sample_cell_state("row-0", seq, source)],
        )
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
                        1 => make_proj_srv(&demo_path_srv, 2, "x = 2"),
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
        let mut book = Notebook::unconnected(Some(demo_path.clone()), cx);
        book.connection = Some(conn);
        book.subscribe(initial_frames, w, cx);
        book
    });

    for _ in 0..50 {
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        if window
            .read_with(cx, |book, _| {
                book.state.as_ref().is_some_and(|s| s.event == 2)
            })
            .unwrap()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    window
        .update(cx, |book, w, cx| {
            assert_eq!(book.state.as_ref().unwrap().event, 2);
            assert_eq!(attach_count.load(Ordering::SeqCst), 1);

            // 1. Stale probe_generation rejects BOTH Err and Ok outcomes.
            let gen_now = book.generation;
            let stale_probe = book.reconnect.probe_generation();
            book.reconnect.bump_probe_generation();
            book.finish_fresh_subscription_recovery(
                session_id,
                gen_now,
                stale_probe,
                Err(anyhow::anyhow!("stale")),
                w,
                cx,
            );
            assert!(book.reconnect.recovery_error().is_none());
            let (_, dummy_rx) = async_channel::bounded(1);
            book.finish_fresh_subscription_recovery(
                session_id,
                gen_now,
                stale_probe,
                Ok(crate::connection::FreshSubscription::for_test(
                    received_frame(
                        StreamFrame::Projection(Box::new(make_proj(&demo_path, 99, "stale"))),
                        true,
                        9,
                    ),
                    dummy_rx,
                )),
                w,
                cx,
            );
            assert_eq!(book.state.as_ref().unwrap().event, 2);

            // 2. Obsolete initial Projection (seq 1 < current event 2) MUST NOT retire reader.
            let probe_now = book.reconnect.probe_generation();
            let sub_gen_before_obsolete = book.reconnect.subscription_generation();
            let (_, obs_rx) = async_channel::bounded(1);
            book.finish_fresh_subscription_recovery(
                session_id,
                gen_now,
                probe_now,
                Ok(crate::connection::FreshSubscription::for_test(
                    received_frame(
                        StreamFrame::Projection(Box::new(make_proj(&demo_path, 1, "old"))),
                        true,
                        10,
                    ),
                    obs_rx,
                )),
                w,
                cx,
            );
            assert_eq!(
                book.reconnect.subscription_generation(),
                sub_gen_before_obsolete
            );
            assert!(book.reconnect.recovery_error().is_some());

            // 3. Start in-flight Draft and Drive RPC, then install real fresh subscription ->
            // keeps self.generation + original actor (zero extra attach_as) while advancing sub_gen!
            book.enter_now("row-0", false, false, w, cx);
            book.fields["row-0"].input.update(cx, |i, cx| {
                i.set_value("draft_in_flight = 1", w, cx);
                cx.emit(InputEvent::Change);
            });
            book.note_draft(w, cx);
            book.send_draft(w, cx);
            assert!(book.sending_draft);

            let (drive_sync_id, _) = book
                .begin_remote_drive_sync("op-inflight-drive".into(), false, cx)
                .unwrap();
            book.request_remote(
                |_client| Ok(Reply::Ok),
                move |this, result, _, _| {
                    assert!(result.is_ok());
                    this.clear_remote_drive_sync(Some(drive_sync_id));
                },
                w,
                cx,
            );

            let conn_gen_before = book.generation;
            let sub_gen_before = book.reconnect.subscription_generation();
            let fresh = book
                .connection
                .as_ref()
                .unwrap()
                .fresh_subscription_starter()
                .open()
                .unwrap();
            let probe_fresh = book.reconnect.probe_generation();
            book.finish_fresh_subscription_recovery(
                session_id,
                conn_gen_before,
                probe_fresh,
                Ok(fresh),
                w,
                cx,
            );
            assert_eq!(book.generation, conn_gen_before);
            assert!(book.reconnect.subscription_generation() > sub_gen_before);
            assert_eq!(book.connection.as_ref().unwrap().actor(), original_actor);
            assert_eq!(attach_count.load(Ordering::SeqCst), 1);
            assert_eq!(book.state.as_ref().unwrap().event, 5);
        })
        .unwrap();

    // 4. In-flight Draft and Drive replies land cleanly after fresh subscription recovery.
    cx.run_until_parked();
    window
        .update(cx, |book, _, _| {
            assert!(!book.sending_draft);
            assert!(book.draft_saved.is_some());
            assert!(book.drive_sync.active_remote().is_none());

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
            assert!(pull_reply.is_ok());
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
fn cleared_and_drive_pulled_empty_cells_never_reattach_historical_runs_in_cell_or_inspector(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = many_cells(2);
        snap.id = "sess-empty".into();
        snap.kernel_generation = 1;
        for i in 0..2 {
            snap.cells[i].result_revision = Some(1);
            snap.cells[i].result_actor = Some(sample_actor("test-actor"));
        }
        book.receive(snap, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            for (cell, run) in [("row-0", "run-0"), ("row-1", "run-1")] {
                book.upsert_run_with_kernel_generation(
                    sample_run_state(run, cell, 1, Some(1)),
                    false,
                    Some(1),
                );
                let owner = OutputOwner::Run { id: run.into() };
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
                    Ok(vec![PresentedOutput::Text("historical 42".into())]),
                    w,
                    cx,
                );
            }

            // 1. Clear output on row-0 -> count == 0 and cleared result metadata must NOT fall back.
            let mut cleared = sample_cell_state("row-0", 1, "x = 1");
            cleared.outputs = OutputRange {
                owner: OutputOwner::Cell {
                    id: "row-0".into(),
                    generation: 2,
                },
                count: 0,
            };
            cleared.result_revision = None;
            cleared.result_actor = None;
            book.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-empty".into(),
                        sequence: 2,
                    },
                    kind: "outputs_cleared".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Upsert {
                        index: 0,
                        cell: cleared,
                    }),
                    run: None,
                    edit: None,
                },
                w,
                cx,
            );
            assert_eq!(book.current_cell_output_range("row-0"), None);
            assert_eq!(book.result_range("row-0"), None);

            // 2. Drive-pulled empty saved cell on row-1 (previous_session = true, count == 0)
            // even with matching revision+actor MUST NEVER reattach historical run-1!
            let mut pulled = sample_cell_state("row-1", 1, "x = 1");
            pulled.previous_session = true;
            pulled.result_revision = Some(1);
            pulled.result_actor = Some(sample_actor("test-actor"));
            pulled.outputs = OutputRange {
                owner: OutputOwner::Cell {
                    id: "row-1".into(),
                    generation: 2,
                },
                count: 0,
            };
            let mut proj = sample_projection("sess-empty", 3, vec![pulled]);
            proj.state.kernel_generation = 1;
            proj.runs = vec![sample_run_state("run-1", "row-1", 1, Some(1))];
            book.project_with_reconnect_at_epoch(proj, false, 2, w, cx);
            assert_eq!(book.current_cell_output_range("row-1"), None);
            assert_eq!(book.result_range("row-1"), None);
        })
        .unwrap();
}

#[gpui_kit::test]
fn current_run_persistence_error_displayed_when_cell_produced_zero_normal_outputs(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = state(1, "x = 1");
        snap.id = "sess-persist-err".into();
        snap.cells[0].result_revision = Some(1);
        snap.cells[0].result_actor = Some(sample_actor("test-actor"));
        book.receive(snap, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            // Current producing run produced 0 cell outputs, but recorded a persistence error on
            // the run owner (`run.outputs.count == 1`).
            book.cell_outputs.insert(
                "cell".into(),
                OutputRange {
                    owner: OutputOwner::Cell {
                        id: "cell".into(),
                        generation: 1,
                    },
                    count: 0,
                },
            );
            let mut err_run = sample_run_state("run-err", "cell", 1, Some(0));
            err_run.outcome = Some(turbobook::protocol::Outcome::Failed);
            book.upsert_run(err_run, false);

            let expected = OutputRange {
                owner: OutputOwner::Run {
                    id: "run-err".into(),
                },
                count: 1,
            };
            assert_eq!(
                book.current_cell_output_range("cell"),
                Some(expected.clone())
            );
            assert_eq!(book.result_range("cell"), Some(expected));

            // Contrast: Drive-pulled empty cell (`previous_session = true`) returns None.
            let mut pulled = sample_cell_state("cell", 1, "x = 1");
            pulled.previous_session = true;
            pulled.result_revision = Some(1);
            pulled.result_actor = Some(sample_actor("test-actor"));
            pulled.outputs = OutputRange {
                owner: OutputOwner::Cell {
                    id: "cell".into(),
                    generation: 2,
                },
                count: 0,
            };
            book.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-persist-err".into(),
                        sequence: 2,
                    },
                    kind: "drive_synced".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Upsert {
                        index: 0,
                        cell: pulled,
                    }),
                    run: None,
                    edit: None,
                },
                w,
                cx,
            );
            assert_eq!(book.current_cell_output_range("cell"), None);
            assert_eq!(book.result_range("cell"), None);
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

    assert_eq!(notify_count.get(), 0);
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

#[gpui_kit::test]
fn ordinary_same_session_snapshot_preserves_exhausted_widget_and_in_progress_retry_with_exact_three_attempts(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let transport = FakeWidgetTransport::connected();
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.widgets.set_transport(transport.clone());
        let mut snap = many_cells(2);
        snap.id = "sess-ord".into();
        snap.kernel_generation = 0;
        book.receive(snap, w, cx);
        book
    });
    cx.run_until_parked();

    let make_proj = |seq: u64, sibling_gen: u64, with_third_cell: bool| {
        let mut cells = vec![
            CellState {
                outputs: OutputRange {
                    owner: OutputOwner::Cell {
                        id: "row-0".into(),
                        generation: 1,
                    },
                    count: 1,
                },
                result_revision: Some(1),
                ..sample_cell_state("row-0", 1, "w_split")
            },
            CellState {
                outputs: OutputRange {
                    owner: OutputOwner::Cell {
                        id: "row-1".into(),
                        generation: sibling_gen,
                    },
                    count: 1,
                },
                result_revision: Some(1),
                ..sample_cell_state("row-1", 1, "w_sibling")
            },
        ];
        if with_third_cell {
            cells.push(CellState {
                outputs: OutputRange {
                    owner: OutputOwner::Cell {
                        id: "row-2".into(),
                        generation: 1,
                    },
                    count: 0,
                },
                ..sample_cell_state("row-2", 1, "split_bottom")
            });
        }
        let mut proj = sample_projection("sess-ord", seq, cells);
        proj.state.kernel_generation = 0;
        proj.runs = vec![
            completed_cell_run_state("run-split", "row-0", 1, Some(0)),
            completed_cell_run_state("run-sibling", "row-1", 1, Some(0)),
        ];
        proj
    };

    window
        .update(cx, |book, w, cx| {
            for (cell_id, run_id, wid) in [
                ("row-0", "run-split", "w_split"),
                ("row-1", "run-sibling", "w_sibling"),
            ] {
                prove_cell_run_in_current_kernel(book, cell_id, run_id);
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
                book.complete_output(
                    &owner,
                    &tok,
                    Ok(vec![sample_widget_presented(wid, wid, 0)]),
                    w,
                    cx,
                );
            }

            // Queue 4 errors so any bug attempting a 4th transmission is caught immediately.
            transport.clear_dispatched();
            transport.clear_delivered();
            for _ in 0..4 {
                transport.push_error(broken_pipe_error());
            }

            // Attempt 1 fails -> schedules backoff retry 1 (`RetryScheduled`).
            book.send_widget_update_for_generation(
                "w_split".into(),
                serde_json::json!(1),
                Some(0),
                w,
                cx,
            );
            assert_eq!(transport.dispatched().len(), 1);
            assert!(book.widgets.failed_error("w_split").is_none());

            // Ordinary connected same-session Projection (`reconnected = false`) where a sibling
            // widget owner (`row-1` gen 1 -> 2) changes MUST NOT insert `row-1` into
            // `owner_verification`, hydrate reconnect verification, or re-dispatch `w_split`!
            book.project_with_reconnect_at_epoch(make_proj(2, 2, true), false, 2, w, cx);
            let sib_gen2 = OutputOwner::Cell {
                id: "row-1".into(),
                generation: 2,
            };
            assert!(
                !book.widgets.is_owner_verifying(&sib_gen2),
                "ordinary non-reconnect Projection must NOT mark changed sibling owner for reconnect verification"
            );
            assert_eq!(
                transport.dispatched().len(),
                1,
                "ordinary cell-split/sibling-change Projection must not re-dispatch in-progress retry"
            );

            // Even when sibling `row-1` (gen 2) subsequently hydrates during normal rendering,
            // `complete_output` must NOT call `mark_reconnect_pending()` or flush `w_split`!
            let tok = Arc::new(());
            book.outputs.insert(
                sib_gen2.clone(),
                LoadedOutput {
                    pending: Some(tok.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &sib_gen2,
                &tok,
                Ok(vec![sample_widget_presented("w_sibling", "w_sibling", 1)]),
                w,
                cx,
            );
            assert_eq!(
                transport.dispatched().len(),
                1,
                "normal hydration of changed sibling owner must NOT flush unrelated RetryScheduled widget"
            );
        })
        .unwrap();

    // Retry 1 (attempt 2, after 250ms) fails -> schedules retry 2 (500ms).
    cx.background_executor
        .advance_clock(Duration::from_millis(260));
    cx.run_until_parked();
    window
        .update(cx, |book, _, _| {
            assert_eq!(transport.dispatched().len(), 2);
            assert!(book.widgets.failed_error("w_split").is_none());
        })
        .unwrap();

    // Retry 2 (attempt 3, after 500ms) fails -> EXHAUSTED at exactly 3 total transmissions!
    cx.background_executor
        .advance_clock(Duration::from_millis(520));
    cx.run_until_parked();
    window
        .update(cx, |book, w, cx| {
            assert_eq!(
                transport.dispatched().len(),
                3,
                "must cap at exactly 3 total transmissions (1 initial + 2 retries)"
            );
            assert!(book.widgets.failed_error("w_split").is_some());

            // Ordinary connected same-session Projection with ANOTHER changed sibling owner
            // (`row-1` gen 2 -> 3) + sibling hydration MUST preserve `Exhausted` untouched!
            book.project_with_reconnect_at_epoch(make_proj(3, 3, false), false, 3, w, cx);
            let sib_gen3 = OutputOwner::Cell {
                id: "row-1".into(),
                generation: 3,
            };
            assert!(!book.widgets.is_owner_verifying(&sib_gen3));
            let tok = Arc::new(());
            book.outputs.insert(
                sib_gen3.clone(),
                LoadedOutput {
                    pending: Some(tok.clone()),
                    requested: 1,
                    ..Default::default()
                },
            );
            book.complete_output(
                &sib_gen3,
                &tok,
                Ok(vec![sample_widget_presented("w_sibling", "w_sibling", 2)]),
                w,
                cx,
            );
            assert_eq!(
                transport.dispatched().len(),
                3,
                "ordinary Projection + sibling hydration must NOT restart exhausted widget retries"
            );
            assert!(book.widgets.failed_error("w_split").is_some());

            // Actual transport recovery (`StreamFrame::Resumed`) defers for status confirmation,
            // then DOES retry the exhausted widget once replay settles!
            transport.clear_errors();
            book.stream_frame(
                Ok(received_frame(
                    StreamFrame::Resumed(Cursor {
                        session: "sess-ord".into(),
                        sequence: 3,
                    }),
                    true,
                    4,
                )),
                w,
                cx,
            );
            assert_eq!(transport.dispatched().len(), 3);
        })
        .unwrap();

    cx.background_executor
        .advance_clock(Duration::from_millis(60));
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            assert_eq!(
                transport.dispatched().len(),
                3,
                "resumed replay must wait for confirmed status probe before retrying"
            );
            let probe_gen = book.reconnect.probe_generation();
            book.finish_resumed_status_reply(
                "sess-ord",
                probe_gen,
                sample_status_probe(
                    "sess-ord",
                    3,
                    None,
                    0,
                    sample_drive_status(false, None, None),
                ),
                w,
                cx,
            );
            assert_eq!(transport.dispatched().len(), 4);
            assert!(book.widgets.failed_error("w_split").is_none());
            assert_eq!(
                transport.delivered(),
                vec![("w_split".to_owned(), serde_json::json!(1))]
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn automatic_reconnect_full_snapshot_retries_surviving_exhausted_widget_once_and_skips_replaced(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let transport = FakeWidgetTransport::connected();
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.widgets.set_transport(transport.clone());
        let mut snap = many_cells(2);
        snap.id = "sess-reconn".into();
        snap.kernel_generation = 0;
        book.receive(snap, w, cx);
        book
    });
    cx.run_until_parked();

    let make_split_proj = |seq: u64, row0_gen: u64, keep_second: bool, kgen: u64| {
        let mut cells = vec![CellState {
            outputs: OutputRange {
                owner: OutputOwner::Cell {
                    id: "row-0".into(),
                    generation: row0_gen,
                },
                count: 1,
            },
            result_revision: Some(1),
            ..sample_cell_state("row-0", 2, "w_survive")
        }];
        if keep_second {
            cells.push(CellState {
                outputs: OutputRange {
                    owner: OutputOwner::Cell {
                        id: "row-1".into(),
                        generation: 1,
                    },
                    count: 1,
                },
                result_revision: Some(1),
                ..sample_cell_state("row-1", 1, "w_deleted")
            });
        }
        let mut proj = sample_projection("sess-reconn", seq, cells);
        proj.state.kernel_generation = kgen;
        proj.runs = vec![completed_cell_run_state("run-survive", "row-0", 1, Some(0))];
        proj
    };

    window
        .update(cx, |book, w, cx| {
            for (cell_id, widget_id) in [("row-0", "w_survive"), ("row-1", "w_deleted")] {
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
                book.complete_output(
                    &owner,
                    &tok,
                    Ok(vec![sample_widget_presented(widget_id, widget_id, 0)]),
                    w,
                    cx,
                );
            }

            // Exhaust all 3 attempts for both widgets.
            transport.clear_dispatched();
            transport.clear_delivered();
            for _ in 0..6 {
                transport.push_error(broken_pipe_error());
            }
            book.send_widget_update_for_generation(
                "w_survive".into(),
                serde_json::json!(1),
                Some(0),
                w,
                cx,
            );
            book.send_widget_update_for_generation(
                "w_deleted".into(),
                serde_json::json!(1),
                Some(0),
                w,
                cx,
            );
        })
        .unwrap();

    for step_ms in [260_u64, 520] {
        cx.background_executor
            .advance_clock(Duration::from_millis(step_ms));
        cx.run_until_parked();
    }

    window
        .update(cx, |book, w, cx| {
            assert_eq!(transport.dispatched().len(), 6);
            assert!(book.widgets.failed_error("w_survive").is_some());
            assert!(book.widgets.failed_error("w_deleted").is_some());
            transport.clear_errors();

            // 1. Ordinary mid-stream full Projection (`reconnected == false`) preserves exhausted state.
            book.stream_frame(
                Ok(received_frame(
                    StreamFrame::Projection(Box::new(make_split_proj(2, 1, true, 0))),
                    false,
                    2,
                )),
                w,
                cx,
            );
            assert_eq!(transport.dispatched().len(), 6);
            assert!(book.widgets.failed_error("w_survive").is_some());
            assert!(book.widgets.failed_error("w_deleted").is_some());

            // 2. Automatic reconnect full Projection (`reconnected == true`) deleting row-1 and
            //    advancing row-0 gen 1 -> 2 prunes `w_deleted` immediately, waits for row-0 gen 2
            //    hydration, and retries surviving `w_survive` ONCE after hydration confirms it!
            book.stream_frame(
                Ok(received_frame(
                    StreamFrame::Projection(Box::new(make_split_proj(3, 2, false, 0))),
                    true,
                    3,
                )),
                w,
                cx,
            );
            assert!(!book.widgets.has_widget_owner("w_deleted"));
            assert!(book.widgets.failed_error("w_deleted").is_none());
            assert_eq!(
                transport.dispatched().len(),
                6,
                "changed cell output generation must wait for hydration before retrying w_survive"
            );

            let owner0_gen2 = OutputOwner::Cell {
                id: "row-0".into(),
                generation: 2,
            };
            let tok_gen2 = Arc::new(());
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
                Ok(vec![sample_widget_presented("w_survive", "w_survive", 0)]),
                w,
                cx,
            );
            assert!(book.widgets.failed_error("w_survive").is_none());
            assert_eq!(transport.dispatched().len(), 7);
            assert_eq!(
                transport.delivered(),
                vec![("w_survive".to_owned(), serde_json::json!(1))]
            );

            // 3. Reconnect delivering a full Projection where row-0 was replaced with plain text
            //    (gen 2 -> 3) while row-1 is unchanged: retries unchanged immediately once, and
            //    prunes replaced widget after plain-text hydration with ZERO retries!
            book.receive(
                {
                    let mut s = many_cells(2);
                    s.id = "sess-reconn".into();
                    s.event = 4;
                    s.kernel_generation = 0;
                    s
                },
                w,
                cx,
            );
            for (cell_id, widget_id) in [("row-0", "w_replaced"), ("row-1", "w_unchanged")] {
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
                book.complete_output(
                    &owner,
                    &tok,
                    Ok(vec![sample_widget_presented(widget_id, widget_id, 0)]),
                    w,
                    cx,
                );
            }
            transport.clear_dispatched();
            transport.clear_delivered();
            for _ in 0..6 {
                transport.push_error(broken_pipe_error());
            }
            book.send_widget_update_for_generation(
                "w_replaced".into(),
                serde_json::json!(2),
                Some(0),
                w,
                cx,
            );
            book.send_widget_update_for_generation(
                "w_unchanged".into(),
                serde_json::json!(2),
                Some(0),
                w,
                cx,
            );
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
            transport.clear_errors();
            transport.clear_dispatched();
            transport.clear_delivered();

            let mut proj = sample_projection(
                "sess-reconn",
                5,
                vec![
                    CellState {
                        outputs: OutputRange {
                            owner: OutputOwner::Cell {
                                id: "row-0".into(),
                                generation: 2,
                            },
                            count: 1,
                        },
                        result_revision: Some(2),
                        ..sample_cell_state("row-0", 2, "print('plain')")
                    },
                    CellState {
                        outputs: OutputRange {
                            owner: OutputOwner::Cell {
                                id: "row-1".into(),
                                generation: 1,
                            },
                            count: 1,
                        },
                        result_revision: Some(1),
                        ..sample_cell_state("row-1", 1, "w_unchanged")
                    },
                ],
            );
            proj.state.kernel_generation = 0;
            book.stream_frame(
                Ok(received_frame(
                    StreamFrame::Projection(Box::new(proj)),
                    true,
                    5,
                )),
                w,
                cx,
            );

            // Unchanged row-1 retries immediately once; changed row-0 waits for hydration!
            assert_eq!(
                transport.delivered(),
                vec![("w_unchanged".to_owned(), serde_json::json!(2))]
            );
            assert_eq!(transport.dispatched().len(), 1);

            // Hydrate row-0 gen 2 with plain text -> `w_replaced` pruned with ZERO retries!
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
            assert!(!book.widgets.has_widget_owner("w_replaced"));
            assert!(book.widgets.failed_error("w_replaced").is_none());
            assert_eq!(
                transport.dispatched().len(),
                1,
                "widget replaced by plain text must NEVER be retried on reconnect"
            );

            // 4. Reconnect Projection with NEW kernel_generation (0 -> 1) resets instead of retrying!
            for _ in 0..3 {
                transport.push_error(broken_pipe_error());
            }
            book.send_widget_update_for_generation(
                "w_unchanged".into(),
                serde_json::json!(3),
                Some(0),
                w,
                cx,
            );
        })
        .unwrap();

    for step_ms in [260_u64, 520] {
        cx.background_executor
            .advance_clock(Duration::from_millis(step_ms));
        cx.run_until_parked();
    }

    window
        .update(cx, |book, w, cx| {
            assert!(book.widgets.failed_error("w_unchanged").is_some());
            transport.clear_errors();
            let before = transport.dispatched().len();
            book.project_with_reconnect_at_epoch(make_split_proj(6, 2, false, 1), true, 6, w, cx);
            assert_eq!(book.kernel_generation, Some(1));
            assert_eq!(
                transport.dispatched().len(),
                before,
                "reconnect Projection with changed kernel_generation must reset instead of retrying stale widgets"
            );
            assert!(book.widgets.failed_error("w_unchanged").is_none());
            assert!(!book.widgets.has_live_widgets());
        })
        .unwrap();
}

#[gpui_kit::test]
fn ssh_reconnection_retains_and_retries_failed_widget_update_on_resume(cx: &mut TestAppContext) {
    use turbobook::protocol::{ErrorCause, SessionRefusal};

    cx.update(gpui_kit::init);
    let transport = FakeWidgetTransport::connected();
    let window = cx.open_window(gpui_kit::size(px(940.), px(600.)), |w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.widgets.set_transport(transport.clone());
        let mut snap = many_cells(1);
        snap.id = "sess-ssh".into();
        snap.kernel_generation = 0;
        book.receive(snap, w, cx);
        book
    });
    cx.run_until_parked();

    let disconnected_refusal = || {
        anyhow::Error::new(SessionRefusal {
            code: "disconnected".into(),
            message: "ssh channel dropped".into(),
            cause: Some(ErrorCause::Disconnected),
        })
    };

    // 1. Debounced RPC fails with `SessionRefusal { cause: Some(ErrorCause::Disconnected) }`
    //    while transport still appears connected -> retained as transport error (NOT dropped!)
    //    and retried after `StreamFrame::Resumed` + confirmed status probe!
    window
        .update(cx, |book, w, cx| {
            transport.push_error(disconnected_refusal());
            book.schedule_widget_update_for_generation(
                "w_ssh".into(),
                serde_json::json!("v2"),
                Some(0),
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
            assert!(transport.delivered().is_empty());
            assert_eq!(transport.dispatched().len(), 1);
            assert!(book.widgets.has_reconnect_work());

            book.stream_frame(
                Ok(received_frame(
                    StreamFrame::Resumed(Cursor {
                        session: "sess-ssh".into(),
                        sequence: 2,
                    }),
                    true,
                    2,
                )),
                w,
                cx,
            );
            assert!(transport.delivered().is_empty());
        })
        .unwrap();

    cx.background_executor
        .advance_clock(Duration::from_millis(60));
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            assert!(
                transport.delivered().is_empty(),
                "resumed replay must NOT flush before status probe confirms"
            );
            let probe_gen = book.reconnect.probe_generation();
            book.finish_resumed_status_reply(
                "sess-ssh",
                probe_gen,
                sample_status_probe(
                    "sess-ssh",
                    1,
                    None,
                    0,
                    sample_drive_status(false, None, None),
                ),
                w,
                cx,
            );
            assert_eq!(
                transport.delivered(),
                vec![("w_ssh".to_owned(), serde_json::json!("v2"))]
            );

            // 2. Out-of-order race #1: `StreamFrame::Resumed` arrives BEFORE deferred
            //    `ErrorCause::Disconnected` callback returns -> held during replay until status confirms!
            transport.clear_delivered();
            transport.clear_dispatched();
            transport.set_defer_errors(true);
            transport.push_error(disconnected_refusal());
            book.send_widget_update_for_generation(
                "w_race".into(),
                serde_json::json!("v3"),
                Some(0),
                w,
                cx,
            );
            assert_eq!(transport.dispatched().len(), 1);

            book.stream_frame(
                Ok(received_frame(
                    StreamFrame::Resumed(Cursor {
                        session: "sess-ssh".into(),
                        sequence: 3,
                    }),
                    true,
                    3,
                )),
                w,
                cx,
            );
            transport.set_defer_errors(false);
            assert!(transport.deliver_next(book, w, cx));
            assert!(
                transport.delivered().is_empty(),
                "deferred error arriving during resumed replay must stay queued until status confirms"
            );
            let probe_gen = book.reconnect.probe_generation();
            book.finish_resumed_status_reply(
                "sess-ssh",
                probe_gen,
                sample_status_probe(
                    "sess-ssh",
                    1,
                    None,
                    0,
                    sample_drive_status(false, None, None),
                ),
                w,
                cx,
            );
            assert_eq!(
                transport.delivered(),
                vec![("w_race".to_owned(), serde_json::json!("v3"))]
            );

            // 3. Out-of-order race #2 (`resume_epoch > dispatch_epoch`): session ALREADY resumed
            //    and flushed before the stale failing RPC callback arrives -> must retry IMMEDIATELY
            //    on the resumed connection with fresh budget (no backoff wait)!
            transport.clear_delivered();
            transport.clear_dispatched();
            prove_cell_run_in_current_kernel(book, "row-0", "run-w_epoch");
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
            book.widgets
                .record_widget_owner("w_epoch".into(), owner0.clone());
            transport.set_defer_errors(true);
            transport.push_error(disconnected_refusal());
            book.send_widget_update_for_generation(
                "w_epoch".into(),
                serde_json::json!("v4"),
                Some(0),
                w,
                cx,
            );
            assert_eq!(transport.dispatched().len(), 1);

            // Complete a reconnect flush while `w_epoch` is still in flight -> bumps `resume_epoch`!
            let mut resumed_proj = sample_projection(
                "sess-ssh",
                2,
                vec![CellState {
                    outputs: OutputRange {
                        owner: owner0.clone(),
                        count: 1,
                    },
                    result_revision: Some(1),
                    ..sample_cell_state("row-0", 1, "x = 1")
                }],
            );
            resumed_proj.state.kernel_generation = 0;
            resumed_proj.runs = vec![completed_cell_run_state("run-w_epoch", "row-0", 1, Some(0))];
            book.project_with_reconnect_at_epoch(resumed_proj, true, 4, w, cx);
            assert!(transport.delivered().is_empty());

            // Now deliver the stale deferred `ErrorCause::Disconnected` failure -> immediate retry!
            transport.set_defer_errors(false);
            assert!(transport.deliver_next(book, w, cx));
            assert_eq!(
                transport.delivered(),
                vec![("w_epoch".to_owned(), serde_json::json!("v4"))],
                "stale disconnect failure after resume_epoch advanced must retry immediately"
            );
            assert_eq!(transport.dispatched().len(), 2);

            // 4. Newer `seq` supersedes failing older `seq`: older failure must NOT overwrite newer!
            transport.clear_delivered();
            transport.clear_dispatched();
            transport.set_defer_errors(true);
            transport.push_error(broken_pipe_error());
            book.send_widget_update_for_generation(
                "w_seq".into(),
                serde_json::json!("old"),
                Some(0),
                w,
                cx,
            );
            transport.set_defer_errors(false);
            book.send_widget_update_for_generation(
                "w_seq".into(),
                serde_json::json!("new"),
                Some(0),
                w,
                cx,
            );
            assert!(transport.deliver_next(book, w, cx));
            assert_eq!(
                transport.delivered(),
                vec![("w_seq".to_owned(), serde_json::json!("new"))]
            );

            // 5. Non-transport server refusal (`ErrorCause::NotFound`) MUST NOT be retried.
            transport.clear_delivered();
            transport.clear_dispatched();
            book.message = None;
            transport.push_error(anyhow::Error::new(SessionRefusal {
                code: "not_found".into(),
                message: "widget gone".into(),
                cause: Some(ErrorCause::NotFound),
            }));
            book.send_widget_update_for_generation(
                "w_refused".into(),
                serde_json::json!("x"),
                Some(0),
                w,
                cx,
            );
            assert!(transport.delivered().is_empty());
            assert_eq!(transport.dispatched().len(), 1);
            assert!(book.message.is_some());

            // 6. Full `disconnect_session()` while an RPC is in flight requeues it for reconnect.
            transport.clear_delivered();
            transport.clear_dispatched();
            book.widgets
                .record_widget_owner("w_disc".into(), owner0.clone());
            transport.set_defer_errors(true);
            transport.push_error(broken_pipe_error());
            book.send_widget_update_for_generation(
                "w_disc".into(),
                serde_json::json!("v5"),
                Some(0),
                w,
                cx,
            );
            book.disconnect_session();
            transport.set_defer_errors(false);
            assert!(book.widgets.needs_reconnect_flush());
            let mut reconnect_proj = sample_projection(
                "sess-ssh",
                3,
                vec![CellState {
                    outputs: OutputRange {
                        owner: owner0,
                        count: 1,
                    },
                    result_revision: Some(1),
                    ..sample_cell_state("row-0", 1, "x = 1")
                }],
            );
            reconnect_proj.state.kernel_generation = 0;
            reconnect_proj.runs =
                vec![completed_cell_run_state("run-w_epoch", "row-0", 1, Some(0))];
            book.project_with_reconnect_at_epoch(reconnect_proj, true, 5, w, cx);
            assert_eq!(
                transport.delivered(),
                vec![("w_disc".to_owned(), serde_json::json!("v5"))]
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn four_consecutive_status_probe_failures_trigger_fresh_subscription_recovery_and_visible_retry(
    cx: &mut TestAppContext,
) {
    use gpui_kit::{base::Root, test::TestWindowExt as _};
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use turbobook::protocol::SessionStatus;

    cx.executor().allow_parking();
    cx.update(gpui_kit::init);

    let dir = tempfile::tempdir().unwrap();
    let session_id = "0123456789abcdef0123456789abcdef";
    let sock_path = dir.path().join(format!("{session_id}.sock"));
    let listener = UnixListener::bind(&sock_path).unwrap();

    let status_calls = Arc::new(AtomicUsize::new(0));
    let sub_calls = Arc::new(AtomicUsize::new(0));
    let status_calls_srv = Arc::clone(&status_calls);
    let sub_calls_srv = Arc::clone(&sub_calls);
    let demo_path = dir.path().join("large.tb");
    let demo_path_srv = demo_path.clone();

    let make_proj = move |path: &Path, seq: u64| {
        let mut st = sample_session_state(seq);
        st.path = Some(path.to_path_buf());
        st.kernel_generation = 0;
        let mut proj = sample_projection_with_state(
            session_id,
            seq,
            st,
            vec![CellState {
                outputs: OutputRange {
                    owner: OutputOwner::Cell {
                        id: "row-0".into(),
                        generation: 1,
                    },
                    count: 1,
                },
                result_revision: Some(1),
                ..sample_cell_state("row-0", 1, "cb")
            }],
        );
        proj.runs = vec![completed_cell_run_state("run-w_big", "row-0", 1, Some(0))];
        proj
    };

    let server = std::thread::spawn(move || {
        let mut keep_alive = Vec::new();
        for incoming in listener.incoming() {
            let Ok(stream) = incoming else { break };
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            let env: serde_json::Value = serde_json::from_str(&line).unwrap();
            let req_kind = env["request"]["command"]
                .as_str()
                .or_else(|| env["request"].as_str())
                .unwrap_or_default();
            let mut stream = reader.into_inner();
            match req_kind {
                "attach_as" => {
                    writeln!(stream, "{}", serde_json::to_string(&Reply::Ok).unwrap()).unwrap();
                    stream.flush().unwrap();
                    keep_alive.push(stream);
                }
                "subscribe" => {
                    let n = sub_calls_srv.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 {
                        let proj = make_proj(&demo_path_srv, 5);
                        writeln!(
                            stream,
                            "{}",
                            serde_json::to_string(&StreamFrame::Projection(Box::new(proj)))
                                .unwrap()
                        )
                        .unwrap();
                        stream.flush().unwrap();
                        keep_alive.push(stream);
                    }
                    // 2nd subscribe (automatic fresh subscription after 4 status failures):
                    // drop stream immediately without sending Projection so recovery surfaces
                    // the visible `status-recovery-banner` + `retry-status-recovery` button!
                }
                "status" => {
                    let n = status_calls_srv.fetch_add(1, Ordering::SeqCst) + 1;
                    let reply = if n <= 4 {
                        Reply::Error {
                            code: "frame_too_large".into(),
                            message: "frame exceeds 64 MiB limit".into(),
                            cause: None,
                        }
                    } else {
                        Reply::Status(SessionStatus {
                            id: session_id.into(),
                            path: Some(demo_path_srv.clone()),
                            path_digest: None,
                            event: 5,
                            kernel_generation: 0,
                            drive_sync_in_flight: false,
                            drive_sync_operation_id: None,
                            last_drive_pull_outcome: None,
                        })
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
    let transport = FakeWidgetTransport::connected();

    let mut book_entity: Option<Entity<Notebook>> = None;
    let window = cx.add_window(|w, cx| {
        let book = cx.new(|cx| {
            let mut book = Notebook::unconnected(Some(demo_path.clone()), cx);
            book.widgets.set_transport(transport.clone());
            book.connection = Some(conn);
            book.subscribe(initial_frames, w, cx);
            book
        });
        book_entity = Some(book.clone());
        Root::new(book, w, cx)
    });
    let book = book_entity.unwrap();

    // Wait for initial Projection (event 5) to arrive over the Unix socket.
    for _ in 0..80 {
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        if window
            .read_with(cx, |_, cx| {
                book.read(cx).state.as_ref().is_some_and(|s| s.event == 5)
            })
            .unwrap()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    // Hydrate widget `w_big` on row-0, then trigger `StreamFrame::Resumed` + queue widget update.
    cx.update_window(window.into(), |_, w, cx| {
        book.update(cx, |book, cx| {
            assert_eq!(book.state.as_ref().unwrap().event, 5);
            prove_cell_run_in_current_kernel(book, "row-0", "run-w_big");
            let owner0 = OutputOwner::Cell {
                id: "row-0".into(),
                generation: 1,
            };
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
                Ok(vec![sample_widget_presented("w_big", "Big", 0)]),
                w,
                cx,
            );
            transport.clear_delivered();
            transport.clear_dispatched();

            book.stream_frame(
                Ok(received_frame(
                    StreamFrame::Resumed(Cursor {
                        session: session_id.into(),
                        sequence: 5,
                    }),
                    true,
                    2,
                )),
                w,
                cx,
            );
            book.send_widget_update_for_generation(
                "w_big".into(),
                serde_json::json!(1),
                Some(0),
                w,
                cx,
            );
            assert!(book.is_resumed_widget_replay_pending());
        });
    })
    .unwrap();

    // Drive through all 4 consecutive status probe failures (initial + 250ms + 500ms + 1000ms
    // retries) -> automatic fresh subscription attempt #2 (fails) -> visible recovery banner!
    for (expected_calls, backoff_ms) in [(1usize, 260u64), (2, 520), (3, 1020)] {
        for _ in 0..80 {
            cx.run_until_parked();
            if status_calls.load(Ordering::SeqCst) >= expected_calls {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(status_calls.load(Ordering::SeqCst), expected_calls);
        assert_eq!(sub_calls.load(Ordering::SeqCst), 1);
        cx.background_executor
            .advance_clock(Duration::from_millis(backoff_ms));
        cx.run_until_parked();
    }

    // Wait for 4th status probe failure -> fresh subscription attempt (`sub_calls == 2`) -> Failed banner!
    for _ in 0..100 {
        cx.run_until_parked();
        let failed = window
            .read_with(cx, |_, cx| {
                book.read(cx).reconnect.recovery_error().is_some()
            })
            .unwrap();
        if status_calls.load(Ordering::SeqCst) >= 4
            && sub_calls.load(Ordering::SeqCst) >= 2
            && failed
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    // Assert visible `status-recovery-banner` + `retry-status-recovery` button, then click Retry!
    cx.update_window(window.into(), |_, w, cx| {
        assert_eq!(status_calls.load(Ordering::SeqCst), 4);
        assert_eq!(sub_calls.load(Ordering::SeqCst), 2);
        assert!(transport.delivered().is_empty());
        assert!(
            book.read(cx)
                .reconnect
                .recovery_error()
                .is_some_and(|msg| msg.contains("Retry to refresh"))
        );
        w.render_frame(cx);
        let retry_btn = w.find("retry-status-recovery");
        assert!(retry_btn.visible());
        assert_eq!(retry_btn.label(), Some("Retry"));

        let gen_before = book.read(cx).reconnect.probe_generation();
        w.click("retry-status-recovery", cx);
        assert!(book.read(cx).reconnect.recovery_error().is_none());
        assert!(book.read(cx).reconnect.probe_generation() > gen_before);
    })
    .unwrap();

    // Wait for 5th status probe (triggered by Retry button) to succeed and flush queued `w_big`!
    for _ in 0..100 {
        cx.run_until_parked();
        let done = window
            .read_with(cx, |_, cx| {
                !book.read(cx).is_resumed_widget_replay_pending()
            })
            .unwrap();
        if status_calls.load(Ordering::SeqCst) >= 5 && done {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    cx.update_window(window.into(), |_, w, cx| {
        assert_eq!(status_calls.load(Ordering::SeqCst), 5);
        assert!(book.read(cx).reconnect.recovery_error().is_none());
        assert!(!book.read(cx).is_resumed_widget_replay_pending());
        assert_eq!(
            transport.delivered(),
            vec![("w_big".to_owned(), serde_json::json!(1))]
        );
        w.render_frame(cx);
        assert!(w.try_find("retry-status-recovery").is_none());

        book.update(cx, |book, _| {
            let _ = book
                .connection
                .as_ref()
                .unwrap()
                .client()
                .call(Request::Stop { force: true });
            book.connection.take();
        });
    })
    .unwrap();
    let _ = server.join();
}

#[gpui_kit::test]
fn clear_outputs_hides_failed_run_summary_and_status_across_events_and_reopen(
    cx: &mut TestAppContext,
) {
    cx.update(gpui_kit::init);
    let window = cx.add_window(|w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        let mut snap = state(1, "import torch");
        snap.id = "sess-clear-failed".into();
        snap.cells[0].result_revision = Some(1);
        snap.cells[0].result_actor = Some(sample_actor("mac-actor"));
        book.receive(snap, w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            book.cell_outputs.insert(
                "cell".into(),
                OutputRange {
                    owner: OutputOwner::Cell {
                        id: "cell".into(),
                        generation: 1,
                    },
                    count: 1,
                },
            );
            let mut failed_run = sample_run_state("run-failed", "cell", 1, Some(0));
            failed_run.outcome = Some(turbobook::protocol::Outcome::Failed);
            book.upsert_run(failed_run, false);
            assert!(book.latest_visible_run_for_cell("cell").is_some());
            assert_eq!(book.result_status("cell"), "Error");

            // 1. Single-cell ClearOutputs hides both output range and Failed summary.
            let mut cleared = sample_cell_state("cell", 1, "import torch");
            cleared.result_revision = None;
            cleared.result_actor = None;
            cleared.outputs = OutputRange {
                owner: OutputOwner::Cell {
                    id: "cell".into(),
                    generation: 2,
                },
                count: 0,
            };
            book.apply(
                SessionChange {
                    cursor: Cursor {
                        session: "sess-clear-failed".into(),
                        sequence: 2,
                    },
                    kind: "outputs_cleared".into(),
                    actor: None,
                    state: None,
                    cell: Some(CellChange::Upsert {
                        index: 0,
                        cell: cleared,
                    }),
                    run: None,
                    edit: None,
                },
                w,
                cx,
            );
            assert!(book.latest_visible_run_for_cell("cell").is_none());
            assert_eq!(book.current_cell_output_range("cell"), None);
            assert_eq!(book.result_status("cell"), "No output");

            // 2. Reopening / fresh Projection on the cleared cell still hides the historical failed run.
            let mut reopened_cell = sample_cell_state("cell", 1, "import torch");
            reopened_cell.result_revision = None;
            reopened_cell.result_actor = None;
            reopened_cell.outputs.count = 0;
            let mut failed_run = sample_run_state("run-failed", "cell", 1, Some(0));
            failed_run.outcome = Some(turbobook::protocol::Outcome::Failed);
            let mut reopened =
                sample_projection("sess-clear-failed-reopened", 3, vec![reopened_cell]);
            reopened.runs.push(failed_run);
            book.project_with_reconnect_at_epoch(reopened, false, 1, w, cx);
            assert!(book.latest_visible_run_for_cell("cell").is_none());
            assert_eq!(book.result_status("cell"), "No output");
        })
        .unwrap();
}

#[gpui_kit::test]
fn inline_view_change_hides_mac_edits_and_shows_external_edits(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let window = cx.add_window(|w, cx| {
        let mut book = Notebook::unconnected(None, cx);
        book.receive(state(1, "import torch"), w, cx);
        book
    });
    cx.run_until_parked();

    window
        .update(cx, |book, w, cx| {
            // 1. User's own Mac app edit must NOT show inline "View change".
            book.record_edit(turbobook::protocol::EditRef {
                id: "edit-mac-1".into(),
                cell: "cell".into(),
                actor: turbobook::protocol::Actor {
                    id: "mac-editor".into(),
                    kind: turbobook::protocol::ActorKind::Mac,
                },
                kind: turbobook::protocol::EditKind::Add,
                before_revision: None,
                after_revision: Some(1),
            });
            assert!(book.render_edits("cell", w, cx).is_none());

            // 2. External/agent edit shows inline "View change".
            book.record_edit(turbobook::protocol::EditRef {
                id: "edit-agent-2".into(),
                cell: "cell".into(),
                actor: turbobook::protocol::Actor {
                    id: "agent:codex@codex".into(),
                    kind: turbobook::protocol::ActorKind::Cli,
                },
                kind: turbobook::protocol::EditKind::Edit,
                before_revision: Some(1),
                after_revision: Some(2),
            });
            assert!(book.render_edits("cell", w, cx).is_some());

            // 3. Subsequent Mac edit supersedes the agent edit and hides inline "View change".
            book.record_edit(turbobook::protocol::EditRef {
                id: "edit-mac-3".into(),
                cell: "cell".into(),
                actor: turbobook::protocol::Actor {
                    id: "mac-editor".into(),
                    kind: turbobook::protocol::ActorKind::Mac,
                },
                kind: turbobook::protocol::EditKind::Edit,
                before_revision: Some(2),
                after_revision: Some(3),
            });
            assert!(book.render_edits("cell", w, cx).is_none());
        })
        .unwrap();
}
