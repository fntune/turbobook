//! Exercise local Python and the Mac UI with a real session server.
use super::*;
use crate::workspace::Workspace;
use gpui_kit::{Modifiers, TestAppContext, VisualTestContext, base::test_support::snapshots};
use turbobook::{
    protocol::{Lifetime, Outcome},
    storage::Notebook as ExportNotebook,
};

struct Server(Client);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.call(Request::Stop { force: true });
    }
}

#[track_caller]
fn wait_for(cx: &mut TestAppContext, book: &Entity<Notebook>, check: impl Fn(&Notebook) -> bool) {
    wait_until(cx, book, |book| {
        assert!(book.message.is_none(), "{:?}", book.message);
        if let Some(dialog) = &book.branches.dialog {
            assert!(dialog.error.is_none(), "{:?}", dialog.error);
        }
        check(book)
    });
}

#[track_caller]
fn wait_until(cx: &mut TestAppContext, book: &Entity<Notebook>, check: impl Fn(&Notebook) -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(12);
    loop {
        cx.executor().advance_clock(Duration::from_millis(40));
        cx.run_until_parked();
        if book.read_with(cx, |book, _| check(book)) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Timed out waiting for live notebook. State {:#?}",
            book.read_with(cx, |book, _| (
                book.cell_count(),
                book.branches.catalog.clone()
            ))
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[gpui_kit::test]
#[ignore = "Requires TURBOBOOK_TEST_BINARY, TURBOBOOK_TEST_PYTHON and isolated runtime and state directories"]
fn live_branch_round_trip(cx: &mut TestAppContext) {
    // The session subscription runs on a real OS thread.
    cx.executor().allow_parking();
    let executable = PathBuf::from(std::env::var_os("TURBOBOOK_TEST_BINARY").unwrap());
    let python = PathBuf::from(std::env::var_os("TURBOBOOK_TEST_PYTHON").unwrap());
    assert!(
        std::env::var_os("TURBOBOOK_RUNTIME_DIR").is_some()
            && std::env::var_os("TURBOBOOK_STATE_DIR").is_some()
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.tb");
    let mut doc = ExportNotebook {
        cells: vec![StoredCell::new("score = 4\nworker = lambda: score".into())],
        ..Default::default()
    };
    turbobook::storage::write_notebook(&path, &mut doc).unwrap();
    let server = Server(
        Client::open_with_executable(Some(&path), Lifetime::Headless, Some(&python), &executable)
            .unwrap(),
    );
    let (connection, frames) = Connection::from_client(server.0.clone()).unwrap();
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::preferences::load(dir.path().join("preferences.json"), cx).unwrap();
        crate::appearance::init(cx);
        crate::menu(cx);
    });
    let window = cx.open_window(gpui_kit::size(px(1040.), px(700.)), |window, cx| {
        Workspace::new_offline(Some(path), window, cx)
    });
    let parent = window
        .update(cx, |ws, w, cx| {
            let book = ws.active_notebook();
            book.update(cx, |book, cx| {
                book.connection = Some(connection);
                book.subscribe(frames, w, cx);
            });
            book
        })
        .unwrap();
    wait_for(cx, &parent, |b| !b.branches.catalog.current.is_empty());
    cx.simulate_keystrokes(
        *window,
        "cmd-shift-p s a v e c h e c k p o i n t a f t e r enter",
    );
    cx.run_until_parked();
    parent.read_with(cx, |b, _| {
        assert!(matches!(
            b.branches.dialog.as_ref().map(|d| &d.page),
            Some(Page::Form(Form::Mark(_), _))
        ))
    });
    cx.simulate_keystrokes(*window, "s c o r e enter");
    wait_for(cx, &parent, |b| !b.branches.catalog.marks.is_empty());
    cx.simulate_keystrokes(*window, "escape");
    let run = "test-run";
    let Reply::Run(sent) = request(
        &server.0,
        Request::Run {
            cell: doc.cells[0].id.clone(),
            revision: 1,
            request_id: run.into(),
        },
    )
    .unwrap() else {
        panic!("Expected a run")
    };
    let (result, _) = turbobook::client::wait_for_run(&server.0, &sent.id).unwrap();
    assert_eq!(result.outcome, Some(Outcome::Succeeded), "{result:?}");
    wait_for(cx, &parent, |b| !b.branches.catalog.checkpoints.is_empty());
    cx.simulate_keystrokes(
        *window,
        "cmd-shift-p s a v e c h e c k p o i n t n o w enter",
    );
    wait_for(cx, &parent, |book| {
        book.branches
            .dialog
            .as_ref()
            .is_some_and(|d| d.variables.is_some())
    });
    {
        let mut visual = VisualTestContext::from_window(*window, cx);
        visual.update(|window, _| {
            let unsupported = snapshots(window)
                .into_iter()
                .find(|entry| entry.label() == Some("Select worker"))
                .expect("Show the unsupported function");
            assert_eq!(unsupported.disabled(), Some(true));
        });
        for label in ["Select score", "Remove score", "Select score"] {
            let point = visual.update(|window, _| {
                snapshots(window)
                    .into_iter()
                    .find(|entry| entry.label() == Some(label))
                    .unwrap_or_else(|| panic!("Missing control {label}"))
                    .bounds()
                    .center()
            });
            visual.simulate_click(point, Modifiers::none());
        }
    }
    cx.simulate_keystrokes(*window, "enter");
    wait_for(cx, &parent, |b| b.branches.catalog.checkpoints.len() == 2);
    window
        .update(cx, |_, window, cx| {
            parent.update(cx, |b, cx| {
                let checkpoint = &b.branches.catalog.checkpoints[0];
                assert_eq!(checkpoint.names, ["score"]);
                assert_eq!(b.checkpoint_badge(&b.active), Some("Fork…"));
                b.branch_form(Form::Fork(checkpoint.id.clone()), window, cx);
            })
        })
        .unwrap();
    cx.simulate_keystrokes(*window, "t r i a l enter");
    wait_for(cx, &parent, |b| b.branches.catalog.branches.len() == 2);
    let child = window
        .update(cx, |ws, _, cx| {
            assert_eq!(ws.tab_count(), 2);
            let saved = ws.snapshot_state(cx);
            assert_eq!(saved.open_tabs.len(), 1);
            assert_eq!(saved.active_tab_path, None);
            assert_eq!(saved.active_remote, None);
            ws.active_notebook()
        })
        .unwrap();
    wait_for(cx, &child, |b| !b.branches.catalog.current.is_empty());
    let (child_id, own, session) = child.read_with(cx, |b, _| {
        assert_eq!(b.tab_title(), "trial");
        assert!(b.source_readonly(&doc.cells[0].id));
        assert_eq!(b.row(&b.active), 1);
        (
            b.branch_id().unwrap().to_owned(),
            b.active.clone(),
            Server(b.connection_client().unwrap()),
        )
    });
    let run = "branch-run";
    let Reply::Run(sent) = request(
        &session.0,
        Request::Edit {
            cell: own.clone(),
            revision: 1,
            source: "score + 2".into(),
            run: Some(run.into()),
        },
    )
    .unwrap() else {
        panic!("Expected a run")
    };
    let (result, _) = turbobook::client::wait_for_run(&session.0, &sent.id).unwrap();
    assert_eq!(result.outcome, Some(Outcome::Succeeded), "{result:?}");
    assert!(
        result.outputs.iter().any(|o| o.text.as_deref() == Some("6")
            || o.data.get("text/plain").map(String::as_str) == Some("6")),
        "{:?}",
        result.outputs
    );
    let branch_request = |action| {
        let Reply::Branch(state) = request(&server.0, Request::Branch { action }).unwrap() else {
            panic!("Expected branch details")
        };
        *state
    };
    // The child remains active. A second client changes the catalog in the parent
    // process without opening the branch dialog or changing tabs.
    let checkpoint = branch_request(Action::CreateCheckpoint {
        names: vec!["score".into()],
    })
    .checkpoints
    .pop()
    .unwrap();
    wait_for(cx, &parent, |b| b.branches.catalog.checkpoints.len() == 3);
    let sibling = branch_request(Action::CreateBranch {
        checkpoint: checkpoint.id,
        name: "sibling".into(),
    })
    .opened
    .unwrap();
    for book in [&child, &parent] {
        wait_for(cx, book, |b| b.branches.catalog.branches.len() == 3);
    }
    branch_request(Action::DeleteBranch {
        branch: sibling.id,
        confirm: true,
    });
    for book in [&child, &parent] {
        wait_for(cx, book, |b| b.branches.catalog.branches.len() == 2);
    }
    // A second client can reopen the same branch in a new session while this tab stays open.
    let mut active = session;
    for reopen_tab in [false, true] {
        branch_request(Action::CloseBranch {
            branch: child_id.clone(),
        });
        wait_until(cx, &child, |b| !b.connected());
        let path = child.read_with(cx, |b, _| b.path.clone().unwrap());
        window
            .update(cx, |_, w, cx| {
                child.update(cx, |b, cx| {
                    b.apply_cell_text_replacement(&own, "score + 7".into(), w, cx);
                    assert!(b.has_draft());
                    b.connect(None, w, cx);
                })
            })
            .unwrap();
        wait_until(cx, &child, |b| !b.connecting);
        assert!(Client::for_notebook(&path).unwrap().is_none());
        child.read_with(cx, |b, _| {
            assert!(!b.connected() && b.has_draft());
            assert!(b.message.as_deref().unwrap().contains("parent notebook"));
        });
        let mut unrelated = child.read_with(cx, |b, _| b.branches.attached.clone().unwrap());
        unrelated.path = parent.read_with(cx, |b, _| b.path.clone());
        assert!(Connection::open_branch(&unrelated, None).is_err());

        let reopened = branch_request(Action::OpenBranch {
            branch: child_id.clone(),
        })
        .opened
        .unwrap();
        assert_eq!(reopened.path.as_ref(), Some(&path));
        assert_ne!(reopened.session.as_deref(), Some(active.0.id()));
        active = Server(Client::for_notebook(&path).unwrap().unwrap());
        window
            .update(cx, |ws, w, cx| {
                if reopen_tab {
                    ws.open_branch_tab(reopened, None, None, w, cx);
                    assert_eq!(ws.tab_count(), 2);
                    assert_eq!(ws.active_notebook(), child);
                } else {
                    child.update(cx, |b, cx| b.connect(None, w, cx));
                }
            })
            .unwrap();
        wait_for(cx, &child, |b| {
            b.state.as_ref().is_some_and(|s| s.id == active.0.id()) && b.draft_saved.is_some()
        });
        window
            .update(cx, |_, w, cx| {
                child.update(cx, |b, cx| {
                    assert_eq!(b.branch_session(), Some(active.0.id()));
                    assert_eq!(b.active, own);
                    assert_eq!(
                        b.pending_draft.as_ref().unwrap().source.to_string(),
                        "score + 7"
                    );
                    assert_eq!(b.cell(&own).unwrap().source, "score + 2");
                    b.apply_cell_text_replacement(&own, "score + 2".into(), w, cx);
                });
            })
            .unwrap();
        wait_for(cx, &child, |b| {
            !b.has_draft() && b.draft_saved.is_none() && !b.publishing
        });
    }
    window
        .update(cx, |ws, w, cx| {
            ws.select_tab(1, w, cx);
            parent.update(cx, |b, cx| {
                b.branch_page(Page::Library, w, cx);
                b.send_branch(
                    Action::CompareBranches {
                        branch: child_id.clone(),
                    },
                    w,
                    cx,
                );
            });
        })
        .unwrap();
    wait_for(cx, &parent, |b| {
        matches!(
            b.branches.dialog.as_ref().map(|d| &d.page),
            Some(Page::Compare(_))
        )
    });
    cx.simulate_keystrokes(*window, "space cmd-enter");
    wait_for(
        cx,
        &parent,
        |b| matches!(b.branches.dialog.as_ref().map(|d|&d.page),Some(Page::Compare(review)) if review.data.token.is_some() && review.data.selected==[own.clone()]),
    );
    cx.simulate_keystrokes(*window, "cmd-enter");
    wait_for(cx, &parent, |b| b.cell_count() == 2 && !b.branches.busy);
    parent.read_with(cx, |b, _| {
        let cell = &b.state.as_ref().unwrap().cells[1];
        assert_eq!(cell.source, "score + 2");
        assert_eq!(cell.exec_count, None);
        assert!(
            b.branches
                .dialog
                .as_ref()
                .unwrap()
                .success
                .as_deref()
                .unwrap()
                .contains("without running")
        );
    });
    cx.simulate_keystrokes(*window, "escape");
    window
        .update(cx, |_, w, cx| {
            parent.update(cx, |b, cx| {
                assert!(b.focus.is_focused(w));
                b.send_branch(Action::CloseBranch { branch: child_id }, w, cx);
            })
        })
        .unwrap();
    wait_for(cx, &parent, |b| !b.branches.busy);
    window
        .update(cx, |ws, _, _| assert_eq!(ws.tab_count(), 1))
        .unwrap();
}
