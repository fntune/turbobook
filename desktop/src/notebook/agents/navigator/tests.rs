use super::*;
use crate::{ShowProjectAgents, ToggleRightPane, preferences::AdapterConfig};
use gpui_kit::{
    KeyBinding, Modifiers, TestAppContext, VisualTestContext, WindowHandle,
    base::test_support::{find, snapshots},
    size,
};
use std::{cell::Cell as Counter, rc::Rc};

fn live_turn(id: &str, prompt: &str) -> LiveTurn {
    LiveTurn::new(
        id.into(),
        prompt.into(),
        crate::agent_runtime::TurnContext::default(),
    )
}

fn live_permissions(live: &mut LiveTurn) -> &mut Vec<crate::agent_ui::Permission> {
    match &mut live.state {
        crate::agent_ui::HostedTurnState::Running { permissions, .. } => permissions,
        crate::agent_ui::HostedTurnState::Finished { .. } => {
            panic!("finished turns cannot hold permission requests")
        }
    }
}

fn thread(index: usize) -> AgentThread {
    AgentThread {
        id: format!("thread-{index}"),
        title: format!("Thread {index}"),
        title_custom: false,
        agent: AdapterConfig {
            cli: None,
            executable: "/bin/false".into(),
            arguments: Vec::new(),
        },
        turns: Vec::new(),
        session: None,
        updated: 0,
    }
}

fn book(
    width: f32,
    name: &'static str,
    project: Entity<Project>,
    cx: &mut TestAppContext,
) -> WindowHandle<Notebook> {
    cx.open_window(size(px(width), px(620.)), move |window, cx| {
        let path = project.read(cx).root.join(name);
        let mut notebook = Notebook::unconnected(Some(path.clone()), cx);
        let mut state = crate::notebook::tests::state(1, "x = 1");
        state.path = Some(path);
        let mut second = state.cells[0].clone();
        second.id = "second".into();
        state.cells.push(second);
        notebook.receive(state, window, cx);
        notebook.enter_now("cell", false, false, window, cx);
        notebook.set_agent_project(Some(project), window, cx);
        notebook.agents.bound_path = notebook.path.clone();
        notebook.agents.binding_attempted = true;
        notebook
    })
}

fn init(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        cx.bind_keys([
            KeyBinding::new("cmd-shift-j", ShowProjectAgents, None),
            KeyBinding::new("cmd-alt-b", ToggleRightPane, None),
            KeyBinding::new("cmd-k", crate::AskActiveAgent, None),
        ]);
    });
}

#[gpui_kit::test]
fn project_picker_builds_rows_for_the_viewport_and_exposes_selection(cx: &mut TestAppContext) {
    init(cx);
    let project = cx.update(|cx| {
        cx.new(|_| Project::with_threads("/project".into(), (0..10_000).map(thread).collect()))
    });
    let window = book(1180., "wide.tb", project, cx);
    cx.run_until_parked();
    window
        .update(cx, |notebook, _, _| {
            assert!(!notebook.project_picker_open());
            assert!(!notebook.shell.pane_open);
            assert!(notebook.agents.navigator.catalog.rows.is_empty());
        })
        .unwrap();
    cx.simulate_keystrokes(*window, "cmd-shift-j");
    window
        .update(cx, |notebook, window, _| {
            assert_eq!(notebook.agents.navigator.catalog.positions.len(), 10_000);
            let rows = snapshots(window)
                .into_iter()
                .filter(|entry| entry.role() == Some(Role::ListBoxOption))
                .count();
            if option_env!("TURBOBOOK_BENCH_EAGER").is_none() {
                assert!((8..30).contains(&rows), "row elements: {rows}");
            }
            let pane = find(window, &[], &"project-navigator".into()).unwrap();
            assert_eq!(pane.bounds().size.width, px(WIDTH));
            let list = find(window, &[], &"project-agent-list-focus".into()).unwrap();
            assert_eq!(list.role(), Some(Role::ListBox));
            assert_eq!(list.label(), Some("Project agents"));
        })
        .unwrap();

    cx.simulate_keystrokes(*window, "end enter");
    window
        .update(cx, |notebook, window, _| {
            assert_eq!(notebook.active, "cell");
            assert_eq!(
                notebook.agents.selected,
                Some(ThreadId("thread-9999".into()))
            );
            let selection = find(window, &[], &"project-agent-thread-thread-9999".into()).unwrap();
            assert_eq!(selection.role(), Some(Role::ListBoxOption));
            assert_eq!(selection.selected(), Some(true));
            assert_eq!(selection.label(), Some("Thread 9999 · Project thread"));
            assert_eq!(selection.description(), Some("History"));
            assert!(selection.visible());
        })
        .unwrap();

    cx.simulate_keystrokes(*window, "cmd-shift-j cmd-shift-j home");
    let mut visual = VisualTestContext::from_window(*window, cx);
    let point = visual.update(|window, _| {
        find(window, &[], &"project-agent-thread-thread-0".into())
            .unwrap()
            .bounds()
            .center()
    });
    visual.simulate_click(point, Modifiers::none());
    window
        .update(cx, |notebook, _, _| {
            assert_eq!(notebook.agents.selected, Some(ThreadId("thread-0".into())));
            assert_eq!(notebook.active, "cell");
        })
        .unwrap();
}

#[gpui_kit::test]
fn picker_restores_source_focus_and_selection_stays_in_its_window(cx: &mut TestAppContext) {
    init(cx);
    let inline = ThreadId("thread-1".into());
    let project =
        cx.update(|cx| {
            cx.new(|_| {
                let mut cell_thread = thread(1);
                cell_thread.turns.push(serde_json::from_value(serde_json::json!({
                "id": "inline", "actor": "agent", "prompt": "Review this cell", "response": "",
                "inline": true, "status": "Running", "links": [], "activity": [],
                "context": { "notebook": "/project/other.tb", "cell": "second",
                             "session": "test", "revision": 1, "attachments": [{
                                 "uri": "file:///project/other.tb#cell=second&revision=1",
                                 "title": "other.tb · Cell 2 · r1", "text": "x = 1"
                             }] }
            })).unwrap());
                let mut project =
                    Project::with_threads("/project".into(), vec![thread(0), cell_thread]);
                let mut awaiting = live_turn("inline", "Review this cell");
                live_permissions(&mut awaiting).push(crate::agent_ui::Permission {
                    id: "grant".into(),
                    title: "Allow work?".into(),
                    choices: vec![],
                });
                project.live.insert(inline.clone(), awaiting);
                project
            })
        });
    let narrow = book(850., "main.tb", project.clone(), cx);
    let other = book(1180., "other.tb", project.clone(), cx);
    cx.run_until_parked();
    narrow
        .update(cx, |notebook, _, _| {
            assert!(!notebook.project_picker_open());
            assert!(!notebook.shell.pane_open);
        })
        .unwrap();

    cx.simulate_keystrokes(*narrow, "cmd-shift-j");
    narrow
        .update(cx, |notebook, window, _| {
            assert!(notebook.project_picker_open());
            assert!(
                find(window, &[], &"project-agent-list-focus".into())
                    .unwrap()
                    .focused()
                    .unwrap()
            );
            let target = find(window, &[], &"project-agent-thread-thread-1".into()).unwrap();
            assert_eq!(target.description(), Some("Needs attention"));
            assert_eq!(target.label(), Some("Review this cell · other.tb · Cell 2"));
        })
        .unwrap();
    cx.simulate_keystrokes(*narrow, "escape");
    narrow
        .update(cx, |notebook, window, cx| {
            assert!(!notebook.project_picker_open());
            assert!(
                notebook.fields["cell"]
                    .input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
            );
        })
        .unwrap();

    cx.simulate_keystrokes(*narrow, "cmd-shift-j down enter");
    narrow
        .update(cx, |notebook, window, _| {
            assert_eq!(notebook.agents.selected, Some(inline.clone()));
            assert_eq!(notebook.active, "cell");
            assert!(notebook.shell.tab == PaneTab::Threads);
            assert!(notebook.shell.pane_open);
            assert!(!notebook.project_picker_open());
            assert!(
                notebook.agents.conversations[&inline]
                    .focus
                    .is_focused(window)
            );
        })
        .unwrap();
    other
        .update(cx, |notebook, _, _| {
            assert_eq!(notebook.agents.selected, None);
            assert_eq!(notebook.active, "cell");
        })
        .unwrap();

    let owner = other.window_id();
    cx.update(|cx| {
        project.update(cx, |_, cx| {
            cx.emit(ProjectEvent::Created {
                id: "thread-0".into(),
                window: owner,
            });
        })
    });
    other
        .update(cx, |notebook, window, cx| {
            assert_eq!(notebook.agents.selected, Some(ThreadId("thread-0".into())));
            assert!(
                notebook
                    .agents
                    .thread_prompt
                    .as_ref()
                    .unwrap()
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
            );
            notebook.follow_link(
                NotebookLink {
                    notebook: notebook.path.clone(),
                    session: "test".into(),
                    cell: Some("second".into()),
                    revision: Some(1),
                    edit: None,
                    run: None,
                    interactive_chart: None,
                },
                window,
                cx,
            );
            assert_eq!(notebook.active, "second");
            assert!(notebook.shell.tab == PaneTab::Threads);
        })
        .unwrap();
    narrow
        .update(cx, |notebook, _, _| {
            assert_eq!(notebook.agents.selected, Some(inline));
            assert_eq!(notebook.active, "cell");
        })
        .unwrap();

    cx.simulate_window_resize(*other, size(px(960.), px(620.)));
    cx.run_until_parked();
    other
        .update(cx, |notebook, _, _| {
            assert!(!notebook.project_picker_open());
            assert!(notebook.shell.pane_open);
        })
        .unwrap();
    cx.simulate_keystrokes(*other, "cmd-shift-j");
    other
        .update(cx, |notebook, _, _| {
            assert!(notebook.project_picker_open());
        })
        .unwrap();
    cx.simulate_window_resize(*other, size(px(1180.), px(620.)));
    cx.run_until_parked();
    other
        .update(cx, |notebook, _, _| {
            assert!(notebook.project_picker_open());
            assert!(notebook.agents.navigator.open);
        })
        .unwrap();
    cx.simulate_window_resize(*other, size(px(850.), px(620.)));
    cx.run_until_parked();
    other
        .update(cx, |notebook, _, _| {
            assert!(notebook.project_picker_open());
        })
        .unwrap();
    cx.simulate_keystrokes(*other, "escape");
    other
        .update(cx, |notebook, window, cx| {
            assert!(!notebook.project_picker_open());
            assert!(
                notebook.fields["second"]
                    .input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn search_filters_threads_and_enter_opens_the_match(cx: &mut TestAppContext) {
    init(cx);
    let project = cx.update(|cx| {
        cx.new(|_| {
            let mut named = thread(1);
            named.title = "Numerical results".into();
            named.title_custom = true;
            Project::with_threads("/project".into(), vec![thread(0), named, thread(2)])
        })
    });
    let window = book(850., "book.tb", project, cx);
    cx.simulate_keystrokes(*window, "cmd-shift-j");
    window
        .update(cx, |notebook, window, cx| {
            notebook
                .agents
                .navigator
                .search
                .as_ref()
                .unwrap()
                .read(cx)
                .focus_handle(cx)
                .focus(window, cx);
        })
        .unwrap();
    cx.simulate_input(*window, "RESULTS");
    cx.run_until_parked();
    let target = ThreadId("thread-1".into());
    window
        .update(cx, |notebook, _, _| {
            let positions = &notebook.agents.navigator.catalog.positions;
            assert_eq!(positions.len(), 1);
            assert!(positions.contains_key(&target));
        })
        .unwrap();
    cx.simulate_keystrokes(*window, "enter");
    window
        .update(cx, |notebook, _, _| {
            assert_eq!(notebook.agents.selected.as_ref(), Some(&target));
        })
        .unwrap();
}

#[gpui_kit::test]
fn thread_text_updates_only_the_visible_agent_detail(cx: &mut TestAppContext) {
    init(cx);
    let visible = ThreadId("thread-0".into());
    let hidden = ThreadId("thread-1".into());
    let project = cx.update(|cx| {
        cx.new(|_| {
            let mut project = Project::with_threads("/project".into(), vec![thread(0), thread(1)]);
            project
                .live
                .insert(visible.clone(), live_turn("visible", "Visible prompt"));
            project
                .live
                .insert(hidden.clone(), live_turn("hidden", "Hidden prompt"));
            project
        })
    });
    let window = book(1180., "book.tb", project.clone(), cx);
    window
        .update(cx, |notebook, window, cx| {
            notebook.select_agent(visible.clone(), window, cx);
        })
        .unwrap();
    cx.run_until_parked();

    let notifications = Rc::new(Counter::new([0; 3]));
    let _observers = window
        .update(cx, |notebook, _, cx| {
            let increment = |index| {
                let notifications = notifications.clone();
                move || {
                    let mut counts = notifications.get();
                    counts[index] += 1;
                    notifications.set(counts);
                }
            };
            let shell = increment(0);
            let cells = increment(1);
            let detail = increment(2);
            let entity = cx.entity();
            [
                App::observe(cx, &entity, move |_, _| shell()),
                App::observe(cx, notebook.content_view.as_ref().unwrap(), move |_, _| {
                    cells()
                }),
                App::observe(cx, notebook.agents.detail.as_ref().unwrap(), move |_, _| {
                    detail()
                }),
            ]
        })
        .unwrap();
    cx.run_until_parked();

    let stream = |target: &ThreadId, cx: &TestAppContext| {
        cx.update(|cx| {
            project.update(cx, |project, cx| {
                project
                    .live
                    .get_mut(target)
                    .unwrap()
                    .text
                    .push_str("More text");
                project.turn_changed(target, false, cx);
            })
        });
        cx.run_until_parked();
    };
    stream(&visible, cx);
    assert_eq!(notifications.get(), [0, 0, 1], "visible thread");
    notifications.set([0; 3]);
    stream(&hidden, cx);
    assert_eq!(notifications.get(), [0, 0, 0], "hidden thread");
}

#[gpui_kit::test]
fn choosing_a_different_thread_restores_source_focus_and_preserves_draft(cx: &mut TestAppContext) {
    init(cx);
    let project = cx.update(|cx| {
        cx.new(|_| Project::with_threads("/project".into(), vec![thread(0), thread(1)]))
    });
    for width in [960., 1180.] {
        let window = book(width, "book.tb", project.clone(), cx);
        cx.run_until_parked();
        cx.simulate_keystrokes(*window, "l l");
        let caret = window
            .update(cx, |notebook, window, cx| {
                let caret = notebook.fields["cell"].input.read(cx).cursor();
                assert!(caret > 0);
                notebook.select_agent(ThreadId("thread-0".into()), window, cx);
                notebook.focus_thread_composer("thread-0", window, cx);
                caret
            })
            .unwrap();
        cx.simulate_input(*window, "draft");
        let (draft, draft_caret) = window
            .update(cx, |notebook, _, cx| {
                let input = notebook.agents.thread_prompt.as_ref().unwrap().clone();
                assert_eq!(input.read(cx).value().as_ref(), "draft");
                let caret = input.read(cx).cursor();
                (input, caret)
            })
            .unwrap();

        cx.simulate_keystrokes(*window, "cmd-shift-j down enter");
        if width >= 1100. {
            cx.simulate_keystrokes(*window, "cmd-shift-j");
        }
        window
            .update(cx, |notebook, window, cx| {
                assert_eq!(notebook.agents.selected, Some(ThreadId("thread-1".into())));
                assert_eq!(notebook.active, "cell");
                let input = notebook.fields["cell"].input.read(cx);
                assert!(
                    notebook
                        .agents
                        .thread_prompt
                        .as_ref()
                        .unwrap()
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(window)
                );
                assert_eq!(input.cursor(), caret);
            })
            .unwrap();

        cx.simulate_keystrokes(*window, "cmd-shift-j up enter");
        window
            .update(cx, |notebook, window, cx| {
                assert_eq!(notebook.agents.selected, Some(ThreadId("thread-0".into())));
                assert_eq!(notebook.agents.thread_prompt.as_ref(), Some(&draft));
                notebook.focus_thread_composer("thread-0", window, cx);
            })
            .unwrap();
        if width >= 1100. {
            cx.simulate_keystrokes(*window, "cmd-shift-j");
        }
        cx.simulate_keystrokes(*window, "cmd-shift-j escape");
        window
            .update(cx, |_, window, cx| {
                let input = draft.read(cx);
                assert_eq!(input.value().as_ref(), "draft");
                assert_eq!(input.cursor(), draft_caret);
                assert!(input.focus_handle(cx).is_focused(window));
            })
            .unwrap();
    }
}

fn click(window: WindowHandle<Notebook>, id: &'static str, cx: &TestAppContext) {
    let mut visual = VisualTestContext::from_window(*window, cx);
    let point = visual.update(|w, _| find(w, &[], &id.into()).unwrap().bounds().center());
    visual.simulate_click(point, Modifiers::none());
}

#[gpui_kit::test]
fn compact_agent_pane_keeps_permission_choices_and_header_controls_reachable(
    cx: &mut TestAppContext,
) {
    use gpui_kit::{ScrollDelta, ScrollEvent, point};

    init(cx);
    let directory = tempfile::tempdir().unwrap();
    cx.update(|cx| {
        crate::preferences::load(directory.path().join("settings.json"), cx).unwrap();
        crate::appearance::init(cx);
        crate::menu(cx);
    });
    let target = ThreadId("thread-0".into());
    let decisions = [
        "Allow once",
        "Allow always",
        "Reject once",
        "Reject always",
        "Dismiss",
    ];
    let project = cx.new(|_| Project::with_threads(directory.path().into(), vec![thread(0)]));
    let window = book(620., "compact.tb", project.clone(), cx);
    let notebook = window
        .update(cx, |_, w, cx| {
            let notebook = cx.entity();
            w.replace_root(cx, |w, cx| Root::new(notebook.clone(), w, cx));
            notebook
        })
        .unwrap();
    cx.simulate_window_resize(*window, size(px(620.), px(380.)));
    cx.update(|cx| {
        project.update(cx, |project, cx| {
            let mut live = live_turn("turn", "Inspect the notebook");
            live_permissions(&mut live).push(crate::agent_ui::Permission {
                id: "request".into(),
                title: "Allow reading this notebook file?".into(),
                choices: decisions[..4]
                    .iter()
                    .map(|label| (label.to_string(), label.to_string()))
                    .collect(),
            });
            project.live.insert(target.clone(), live);
            project.turn_changed(&target, true, cx);
        });
    });
    cx.run_until_parked();
    click(window, "attention", cx);
    cx.run_until_parked();
    let mut visual = VisualTestContext::from_window(*window, cx);
    let mut original_heights = None;
    for font_size in [13, 24] {
        if font_size == 24 {
            for _ in 13..24 {
                cx.simulate_keystrokes(*window, "cmd-=");
            }
        }
        cx.update(|cx| {
            assert_eq!(
                crate::preferences::FontSize::current(cx).points(),
                font_size
            );
        });
        cx.run_until_parked();
        let transcript = visual.update(|w, _| {
            let panel = find(w, &[], &"right-panel".into()).unwrap().bounds();
            let transcript = find(w, &[], &"agent-transcript".into()).unwrap().bounds();
            assert!(transcript.size.height >= px(56.));
            let items = snapshots(w);
            for label in [
                "Agent",
                "Data",
                "Explore",
                "Live",
                "Python technical details",
                "Close Turbobook Agent & Activity",
                "Project thread message",
                "Stop",
            ] {
                let item = items
                    .iter()
                    .find(|item| item.label() == Some(label))
                    .unwrap();
                assert!(
                    item.visible()
                        && panel.contains(&item.bounds().origin)
                        && panel.contains(&item.bounds().bottom_right()),
                    "{font_size}px: {label} {item:?} falls outside {panel:?}"
                );
            }
            let height = |label| {
                items
                    .iter()
                    .find(|item| item.label() == Some(label))
                    .unwrap()
                    .bounds()
                    .size
                    .height
            };
            let heights = (height("Activity"), height("Explore"));
            if let Some((tabs, modes)) = original_heights {
                assert!(heights.0 > tabs && heights.1 > modes);
            } else {
                original_heights = Some(heights);
            }
            eprintln!("{font_size}px: pane {panel:?}, transcript {transcript:?}, text {heights:?}");
            transcript
        });

        visual.update(|w, cx| {
            notebook.read(cx).agents.conversations[&target]
                .focus
                .clone()
                .focus(w, cx);
        });
        cx.simulate_keystrokes(*window, "end");
        visual.run_until_parked();
        let mut visible = std::collections::HashSet::new();
        for _ in 0..16 {
            visual.update(|w, _| {
                for item in snapshots(w) {
                    if let Some(label) = item.label()
                        && let Some(decision) =
                            decisions.iter().find(|decision| **decision == label)
                        && item.visible()
                        && transcript.contains(&item.bounds().origin)
                        && transcript.contains(&item.bounds().bottom_right())
                    {
                        visible.insert(*decision);
                    }
                }
            });
            if visible.len() == decisions.len() {
                break;
            }
            visual.simulate_event(ScrollEvent {
                position: transcript.center(),
                delta: ScrollDelta::Pixels(point(px(0.), px(24.))),
                ..Default::default()
            });
            visual.run_until_parked();
        }
        assert_eq!(visible.len(), decisions.len(), "{font_size}px: {visible:?}");
        let mut keyboard = std::collections::HashSet::new();
        visual.update(|w, cx| {
            notebook.read(cx).agents.conversations[&target]
                .focus
                .clone()
                .focus(w, cx);
        });
        cx.simulate_keystrokes(*window, "end");
        for _ in 0..20 {
            cx.simulate_keystrokes(*window, "tab");
            visual.run_until_parked();
            visual.update(|w, _| {
                for item in snapshots(w) {
                    if let Some(label) = item.label()
                        && let Some(decision) =
                            decisions.iter().find(|decision| **decision == label)
                        && item.focused() == Some(true)
                    {
                        assert!(
                            item.visible()
                                && transcript.contains(&item.bounds().origin)
                                && transcript.contains(&item.bounds().bottom_right()),
                            "{font_size}px: keyboard focus on {label}, {item:?}, outside {transcript:?}"
                        );
                        keyboard.insert(*decision);
                    }
                }
            });
            if keyboard.len() == decisions.len() {
                break;
            }
        }
        assert_eq!(
            keyboard.len(),
            decisions.len(),
            "{font_size}px: {keyboard:?}"
        );
    }
    let close = visual.update(|w, _| {
        snapshots(w)
            .iter()
            .find(|item| item.label() == Some("Close Turbobook Agent & Activity"))
            .unwrap()
            .bounds()
            .center()
    });
    visual.simulate_click(close, Modifiers::none());
    cx.update(|cx| assert!(!notebook.read(cx).shell.pane_open));
}

#[gpui_kit::test]
fn compact_explore_review_exposes_the_request_and_full_preview(cx: &mut TestAppContext) {
    use turbobook::guided::{Action, Mode, Policy, Review, Submission};

    init(cx);
    let directory = tempfile::tempdir().unwrap();
    cx.update(|cx| {
        crate::preferences::load(directory.path().join("settings.json"), cx).unwrap();
        crate::appearance::init(cx);
        crate::menu(cx);
    });
    let target = ThreadId("thread-0".into());
    let project = cx.new(|_| Project::with_threads(directory.path().into(), vec![thread(0)]));
    let window = book(620., "approval.tb", project.clone(), cx);
    cx.simulate_window_resize(*window, size(px(620.), px(380.)));
    cx.update(|cx| {
        project.update(cx, |project, cx| {
            project.live.insert(
                target.clone(),
                live_turn("live-turn", "Inspect the notebook in Explore"),
            );
            project.turn_changed(&target, false, cx);
        });
    });
    let source = (1..=20)
        .map(|row| format!("value_{row} = {row} * 3"))
        .collect::<Vec<_>>()
        .join("\n");
    let reviews = [
        (
            "Copy into Explore",
            "prediction, features",
            Action::Import {
                exploration: "analysis".into(),
                names: vec!["prediction".into(), "features".into()],
            },
        ),
        (
            "Run in Explore",
            source.as_str(),
            Action::Experiment {
                exploration: "analysis".into(),
                source: source.clone(),
            },
        ),
    ];
    for _ in 13..24 {
        cx.simulate_keystrokes(*window, "cmd-=");
    }
    cx.update(|cx| assert_eq!(crate::preferences::FontSize::current(cx).points(), 24));
    for (title, preview, action) in reviews {
        window
            .update(cx, |notebook, w, cx| {
                notebook.activate_agent(target.clone(), w, cx);
                notebook.agents.pending_reviews = vec![Review {
                    id: "explore".into(),
                    actor: "agent".into(),
                    item: Submission {
                        turn: "live-turn".into(),
                        request_id: "request".into(),
                        policy: Policy {
                            mode: Mode::Explore,
                            ..Policy::default()
                        },
                        anchor: Some(("cell".into(), 1)),
                        action,
                    },
                    decision: None,
                    runs: vec![],
                    cells: vec![],
                }];
                notebook.agents.review_preview = None;
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        let mut visual = VisualTestContext::from_window(*window, cx);
        let preview_center = visual.update(|w, _| {
            let panel = find(w, &[], &"right-panel".into()).unwrap().bounds();
            let items = snapshots(w);
            for (label, role) in [
                (title, Role::Heading),
                ("Cell 1", Role::Label),
                (preview, Role::Label),
                ("Allow once", Role::Button),
                ("Reject", Role::Button),
            ] {
                let item = items
                    .iter()
                    .find(|item| {
                        item.role() == Some(role) && item.label() == Some(label) && item.visible()
                    })
                    .unwrap_or_else(|| panic!("No visible {role:?} with label {label:?}"));
                assert!(
                    panel.contains(&item.bounds().origin)
                        && panel.contains(&item.bounds().bottom_right()),
                    "{label} {item:?} falls outside {panel:?}"
                );
            }
            find(w, &[], &"panel-source-explore".into())
                .unwrap()
                .bounds()
                .center()
        });
        if title == "Run in Explore" {
            visual.simulate_click(preview_center, Modifiers::none());
            visual.simulate_keystrokes("end");
            visual.run_until_parked();
            visual.update(|w, _| {
                let preview = find(w, &[], &"panel-source-explore".into()).unwrap();
                assert_eq!(preview.focused(), Some(true));
            });
        }
    }
}

#[gpui_kit::test]
fn panels_keep_the_source_width_when_overlaid_and_restore_the_editor(cx: &mut TestAppContext) {
    init(cx);
    let project = cx.update(|cx| cx.new(|_| Project::with_threads("/project".into(), vec![])));
    for width in [850., 960., 1180.] {
        let window = book(width, "panels.ipynb", project.clone(), cx);
        cx.run_until_parked();
        let page = |cx: &mut TestAppContext| {
            window
                .update(cx, |_, w, _| {
                    find(w, &[], &"notebook-page".into())
                        .unwrap()
                        .bounds()
                        .size
                        .width
                })
                .unwrap()
        };
        let full_width = page(cx);
        cx.simulate_keystrokes(*window, "cmd-shift-j");
        assert_eq!(
            full_width - page(cx),
            if width >= 1100. { px(WIDTH) } else { px(0.) }
        );
        cx.simulate_keystrokes(*window, "escape cmd-alt-b");
        let right_width = window
            .update(cx, |_, w, _| {
                find(w, &[], &"right-panel".into())
                    .unwrap()
                    .bounds()
                    .size
                    .width
            })
            .unwrap();
        assert_eq!(
            full_width - page(cx),
            if width >= 900. { right_width } else { px(0.) }
        );
        if width >= 1100. {
            cx.simulate_keystrokes(*window, "cmd-shift-j");
            assert_eq!(full_width - page(cx), right_width + px(WIDTH));
            cx.simulate_keystrokes(*window, "escape");
        }
        cx.simulate_keystrokes(*window, if width < 900. { "escape" } else { "cmd-alt-b" });
        assert_eq!(page(cx), full_width);
        window
            .update(cx, |n, w, cx| {
                assert!(!n.project_picker_open());
                assert!(!n.shell.pane_open);
                assert!(
                    n.fields["cell"]
                        .input
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(w)
                );
            })
            .unwrap();
    }
}

#[gpui_kit::test]
fn closed_panels_expose_permission_and_scratch_decisions(cx: &mut TestAppContext) {
    use turbobook::protocol::{Pause, PauseReason};
    init(cx);
    let project =
        cx.update(|cx| cx.new(|_| Project::with_threads("/project".into(), vec![thread(0)])));
    let window = book(850., "attention.ipynb", project.clone(), cx);
    cx.run_until_parked();
    let target = ThreadId("thread-0".into());
    cx.update(|cx| {
        project.update(cx, |project, cx| {
            let mut live = live_turn("turn", "Inspect the notebook");
            live_permissions(&mut live).push(crate::agent_ui::Permission {
                id: "ask".into(),
                title: "Read the file?".into(),
                choices: vec![],
            });
            project.live.insert(target.clone(), live);
            project.turn_changed(&target, true, cx);
        })
    });
    cx.run_until_parked();
    click(window, "attention", cx);
    window
        .update(cx, |n, _, _| {
            assert!(n.shell.pane_open);
            assert!(n.shell.tab == PaneTab::Threads);
            assert_eq!(n.agents.selected.as_ref(), Some(&target));
        })
        .unwrap();
    cx.simulate_keystrokes(*window, "escape");
    window
        .update(cx, |n, w, cx| {
            assert!(!n.shell.pane_open);
            assert!(
                n.fields["cell"]
                    .input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(w)
            );
        })
        .unwrap();
    cx.update(|cx| {
        project.update(cx, |p, cx| {
            live_permissions(p.live.get_mut(&target).unwrap()).clear();
            p.turn_changed(&target, true, cx);
        })
    });
    window
        .update(cx, |n, _, cx| {
            let run = turbobook::protocol::RunState {
                outcome: Some(turbobook::protocol::Outcome::Failed),
                ..crate::notebook::tests::scratch("scratch")
            };
            n.state.as_mut().unwrap().pause = Some(Pause {
                id: "pause".into(),
                run: run.id.clone(),
                reason: PauseReason::RunFailed,
                submitted_revision: None,
                current_revision: None,
            });
            n.upsert_run(run, true);
            cx.notify();
        })
        .unwrap();
    cx.run_until_parked();
    click(window, "attention", cx);
    window
        .update(cx, |n, w, _| {
            assert!(n.shell.pane_open);
            assert!(n.shell.tab == PaneTab::Activity);
            assert_eq!(n.shell.selected_run.as_deref(), Some("scratch"));
            assert!(find(w, &[], &"resume-activity".into()).is_some());
        })
        .unwrap();
    cx.simulate_keystrokes(*window, "escape");
    window
        .update(cx, |n, w, cx| {
            assert!(!n.shell.pane_open);
            assert!(
                n.fields["cell"]
                    .input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(w)
            );
        })
        .unwrap();
}

#[gpui_kit::test]
fn attention_reveals_a_paused_cell_outside_the_viewport_without_changing_the_draft(
    cx: &mut TestAppContext,
) {
    init(cx);
    let project = cx.update(|cx| cx.new(|_| Project::with_threads("/project".into(), vec![])));
    let window = book(850., "offscreen.ipynb", project, cx);
    window
        .update(cx, |n, w, cx| {
            let mut state = n.state.clone().unwrap();
            let source = state.cells[0].clone();
            for index in 2..100 {
                let mut cell = source.clone();
                cell.id = format!("cell-{index}");
                state.cells.push(cell);
            }
            let paused = "cell-99";
            let run = turbobook::protocol::RunState {
                cell: Some(paused.into()),
                revision: Some(1),
                started: false,
                outcome: None,
                ..crate::notebook::tests::scratch("queued")
            };
            state.pause = Some(turbobook::protocol::Pause {
                id: "pause".into(),
                run: run.id.clone(),
                reason: turbobook::protocol::PauseReason::SourceChanged,
                submitted_revision: Some(1),
                current_revision: Some(2),
            });
            n.receive(state, w, cx);
            n.upsert_run(run, true);
            cx.notify();
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |n, _, _| assert!(!n.row_visible(99)))
        .unwrap();
    click(window, "attention", cx);
    window
        .update(cx, |n, w, _| {
            assert!(!n.shell.pane_open);
            assert_eq!(n.active, "cell");
            assert!(n.row_visible(99));
            assert!(find(w, &[], &"run-current".into()).unwrap().visible());
        })
        .unwrap();
}

#[test]
fn outline_extracts_markdown_headings_and_skips_code_and_fences() {
    use crate::notebook::outline::{OutlineHeading, extract_outline_from_cells};

    let cells = vec![
        (
            "c1".into(),
            CellKind::Markdown,
            "# Overview\nIntro text\n```python\n# not a heading\n```\n## Data Prep ##".into(),
        ),
        (
            "c2".into(),
            CellKind::Code,
            "# python comment\nx = 1".into(),
        ),
        (
            "c3".into(),
            CellKind::Markdown,
            "### Model Evaluation\n~~~bash\n## skipped fence\n~~~\n#no-space".into(),
        ),
    ];
    let headings = extract_outline_from_cells(&cells);
    assert_eq!(
        headings,
        vec![
            OutlineHeading {
                cell_id: "c1".into(),
                cell_index: 0,
                level: 1,
                title: "Overview".into(),
            },
            OutlineHeading {
                cell_id: "c1".into(),
                cell_index: 0,
                level: 2,
                title: "Data Prep".into(),
            },
            OutlineHeading {
                cell_id: "c3".into(),
                cell_index: 2,
                level: 3,
                title: "Model Evaluation".into(),
            },
        ]
    );
}

#[gpui_kit::test]
fn outline_tab_shows_live_headings_and_sidebar_handles_resize_widths(cx: &mut TestAppContext) {
    use gpui_kit::{MouseButton, point, test::TestEventExt as _};

    init(cx);
    let project = cx.update(|cx| cx.new(|_| Project::with_threads("/project".into(), vec![])));
    let window = book(1200., "outline.tb", project, cx);
    window
        .update(cx, |n, w, cx| {
            let mut state = n.state.clone().unwrap();
            state.event += 1;
            state.cells[0].kind = CellKind::Markdown;
            state.cells[0].source = "# Intro".into();
            state.cells[0].revision = 2;
            state.cells[1].kind = CellKind::Markdown;
            state.cells[1].source = "## Results".into();
            state.cells[1].revision = 2;
            n.receive(state, w, cx);
            n.show_outline(w, cx);
            n.open_pane(w, cx);
        })
        .unwrap();
    cx.run_until_parked();

    window
        .update(cx, |n, w, cx| {
            assert_eq!(n.shell.navigator_tab, NavigatorTab::Outline);
            assert_eq!(n.outline_headings(cx).len(), 2);
            // Jumping to heading cell activates it.
            n.jump_to_cell("second", w, cx);
            assert_eq!(n.active, "second");
            assert_eq!(n.shell.left_width, 248.);
            assert_eq!(
                n.shell.right_width,
                crate::workspace_state::DEFAULT_RIGHT_WIDTH
            );
        })
        .unwrap();

    // Drag left resize handle (4px) to x=340, then clamp to min=180.
    let mut visual = VisualTestContext::from_window(*window, cx);
    let left_center = visual.update(|w, _| {
        let handle = find(w, &[], &"left-sidebar-resize-handle".into()).unwrap();
        assert_eq!(handle.bounds().size.width, px(4.));
        handle.bounds().center()
    });
    visual.update(|w, cx| {
        w.pointer_move(left_center, None, cx);
        w.pointer_down(left_center, MouseButton::Left, cx);
    });
    visual.refresh().unwrap();
    visual.update(|w, cx| {
        w.pointer_move(point(px(340.), left_center.y), Some(MouseButton::Left), cx);
    });
    window
        .update(cx, |n, _, _| assert_eq!(n.shell.left_width, 340.))
        .unwrap();
    visual.update(|w, cx| {
        w.pointer_move(point(px(40.), left_center.y), Some(MouseButton::Left), cx);
        w.pointer_up(point(px(40.), left_center.y), MouseButton::Left, cx);
    });
    window
        .update(cx, |n, _, _| {
            assert_eq!(n.shell.left_width, 180.);
            assert_eq!(n.shell.resizing, None);
        })
        .unwrap();

    // Drag right resize handle (4px) on 1200px window to x=750 (width=450), then clamp to min=260.
    visual.refresh().unwrap();
    let right_center = visual.update(|w, _| {
        let handle = find(w, &[], &"right-sidebar-resize-handle".into()).unwrap();
        assert_eq!(handle.bounds().size.width, px(4.));
        handle.bounds().center()
    });
    visual.update(|w, cx| {
        w.pointer_move(right_center, None, cx);
        w.pointer_down(right_center, MouseButton::Left, cx);
    });
    visual.refresh().unwrap();
    visual.update(|w, cx| {
        w.pointer_move(point(px(750.), right_center.y), Some(MouseButton::Left), cx);
    });
    window
        .update(cx, |n, _, _| assert_eq!(n.shell.right_width, 450.))
        .unwrap();
    visual.update(|w, cx| {
        w.pointer_move(
            point(px(1140.), right_center.y),
            Some(MouseButton::Left),
            cx,
        );
        w.pointer_up(point(px(1140.), right_center.y), MouseButton::Left, cx);
    });
    window
        .update(cx, |n, _, _| {
            assert_eq!(n.shell.right_width, 260.);
            assert_eq!(n.shell.resizing, None);
        })
        .unwrap();
}

#[gpui_kit::test]
fn quick_prompt_floats_over_the_page_and_dismisses_without_a_turn(cx: &mut TestAppContext) {
    init(cx);
    let project = cx.update(|cx| cx.new(|_| Project::with_threads("/project".into(), vec![])));
    let window = book(1220., "quick.tb", project.clone(), cx);
    cx.run_until_parked();
    let page = window
        .update(cx, |_, w, _| {
            find(w, &[], &"notebook-page".into()).unwrap().bounds()
        })
        .unwrap();
    for dismiss in ["escape", "cmd-k", "outside"] {
        cx.simulate_keystrokes(*window, "cmd-k");
        cx.simulate_input(*window, "Explain this");
        window
            .update(cx, |n, w, cx| {
                let prompt = find(w, &[], &"agent-prompt".into()).unwrap().bounds();
                assert_eq!(
                    page,
                    find(w, &[], &"notebook-page".into()).unwrap().bounds()
                );
                assert_eq!(prompt.center().x, page.center().x);
                assert!(prompt.top() > page.top() && prompt.bottom() < page.bottom());
                assert_eq!(
                    n.agents
                        .inline
                        .as_ref()
                        .unwrap()
                        .prompt
                        .read(cx)
                        .value()
                        .as_ref(),
                    "Explain this"
                );
            })
            .unwrap();
        if dismiss == "outside" {
            let mut visual = VisualTestContext::from_window(*window, cx);
            visual.simulate_click(
                gpui_kit::point(page.left() + px(8.), page.top() + px(8.)),
                Modifiers::none(),
            );
        } else {
            cx.simulate_keystrokes(*window, dismiss);
        }
        window
            .update(cx, |n, w, cx| {
                assert!(n.agents.inline.is_none());
                assert!(find(w, &[], &"agent-prompt".into()).is_none());
                assert!(project.read(cx).threads().is_empty());
                assert_eq!(n.active, "cell");
            })
            .unwrap();
    }
}

#[gpui_kit::test]
fn agent_and_project_panels_mirror_with_their_resize_handles(cx: &mut TestAppContext) {
    use crate::preferences::{AgentSide, Preferences};
    use gpui_kit::{MouseButton, point, test::TestEventExt as _};
    init(cx);
    let project =
        cx.update(|cx| cx.new(|_| Project::with_threads("/project".into(), vec![thread(0)])));
    for width in [850., 1200.] {
        cx.update(|cx| {
            cx.set_global(Preferences {
                agent_side: AgentSide::Left,
                ..Default::default()
            })
        });
        let window = book(width, "mirror.tb", project.clone(), cx);
        cx.run_until_parked();
        cx.simulate_keystrokes(*window, "cmd-alt-b");
        let mut visual = VisualTestContext::from_window(*window, cx);
        let handle = visual.update(|w, _| {
            let pane = find(w, &[], &"right-panel".into()).unwrap().bounds();
            assert_eq!(pane.left(), px(0.));
            let handle = find(w, &[], &"right-sidebar-resize-handle".into())
                .unwrap()
                .bounds();
            assert_eq!(handle.right(), pane.right() - px(1.));
            handle.center()
        });
        visual.update(|w, cx| {
            w.pointer_move(handle, None, cx);
            w.pointer_down(handle, MouseButton::Left, cx);
            let end = point(px(398.), handle.y);
            w.pointer_move(end, Some(MouseButton::Left), cx);
            w.pointer_up(end, MouseButton::Left, cx);
        });
        window
            .update(cx, |n, _, _| assert_eq!(n.shell.right_width, 398.))
            .unwrap();
        cx.simulate_keystrokes(*window, "cmd-shift-j");
        visual.update(|w, _| {
            let nav = find(w, &[], &"project-navigator".into()).unwrap().bounds();
            assert_eq!(nav.right(), px(width));
            let handle = find(w, &[], &"left-sidebar-resize-handle".into())
                .unwrap()
                .bounds();
            assert_eq!(handle.left(), nav.left() + px(1.));
        });
    }
}

#[gpui_kit::test]
fn first_message_keeps_its_draft_on_failure_and_opens_the_saved_conversation(
    cx: &mut TestAppContext,
) {
    init(cx);
    let mut saved = thread(0);
    saved.turns.push(
        serde_json::from_value(serde_json::json!({
            "id": "thread-0", "actor": "agent", "prompt": "Explain", "response": "Saved response",
            "inline": true, "activity": [], "links": [], "status": "Complete",
            "context": {"session": "test", "attachments": []}
        }))
        .unwrap(),
    );
    let project = cx.new(|_| Project::with_threads("/project".into(), vec![saved]));
    let window = book(1200., "first.tb", project.clone(), cx);
    cx.run_until_parked();
    cx.simulate_keystrokes(*window, "cmd-alt-b");
    window
        .update(cx, |n, w, cx| {
            let draft = n
                .agents
                .draft
                .clone()
                .expect("can type without creating a conversation");
            draft.update(cx, |input, cx| input.set_value("Explain", w, cx));
            for error in [Some("Unavailable".to_owned()), None] {
                let failed = error.is_some();
                n.agents.pending_draft = Some("thread-0".into());
                n.on_project_event(
                    &project,
                    &ProjectEvent::InlineSubmitted {
                        id: "thread-0".into(),
                        error,
                    },
                    w,
                    cx,
                );
                assert!(n.agents.pending_draft.is_none());
                if failed {
                    assert_eq!(
                        n.agents.draft.as_ref().unwrap().read(cx).value().as_ref(),
                        "Explain"
                    );
                    assert!(n.agents.selected.is_none());
                }
            }
            assert!(n.agents.draft.is_none());
            assert_eq!(n.agents.selected, Some(ThreadId("thread-0".into())));
        })
        .unwrap();
}

#[gpui_kit::test]
fn agent_menu_preserves_the_prompt_and_existing_thread_identity(cx: &mut TestAppContext) {
    use turbobook::agent_runtime::CliAgent;
    init(cx);
    let project = cx.new(|_| {
        let mut p = Project::with_threads("/project".into(), vec![thread(0)]);
        p.available_agents = CliAgent::ALL
            .into_iter()
            .map(|cli| AdapterConfig {
                cli: Some(cli),
                executable: PathBuf::from("/opt/bin").join(cli.program()),
                arguments: vec![],
            })
            .collect();
        p
    });
    let window = book(1200., "choose.tb", project.clone(), cx);
    cx.run_until_parked();
    cx.simulate_keystrokes(*window, "cmd-k");
    cx.simulate_input(*window, "Compare checkpoints");
    click(window, "inline-agent", cx);
    cx.run_until_parked();
    let mut visual = VisualTestContext::from_window(*window, cx);
    let point = visual.update(|w, _| {
        let items = snapshots(w);
        for name in ["Codex", "Claude Code", "Antigravity", "Grok Build"] {
            assert!(
                items.iter().any(|item| item.label() == Some(name)),
                "Missing {name}"
            );
        }
        items
            .iter()
            .find(|item| item.label() == Some("Claude Code"))
            .unwrap()
            .bounds()
            .center()
    });
    visual.simulate_click(point, Modifiers::none());
    window
        .update(cx, |n, _, cx| {
            assert_eq!(n.agent_config(cx).unwrap().cli, Some(CliAgent::Claude));
            let prompt = &n.agents.inline.as_ref().unwrap().prompt;
            assert_eq!(prompt.read(cx).value().as_ref(), "Compare checkpoints");
            assert_eq!(project.read(cx).threads()[0].agent, thread(0).agent);
        })
        .unwrap();
}

#[gpui_kit::test]
fn composer_keeps_independent_permissions_and_fits_narrow_panes(cx: &mut TestAppContext) {
    use turbobook::guided::Mode;
    init(cx);
    let dir = tempfile::tempdir().unwrap();
    cx.update(|cx| crate::preferences::load(dir.path().join("settings.json"), cx).unwrap());
    let project = cx.new(|_| Project::with_threads(dir.path().into(), vec![]));
    let window = book(1200., "modes.tb", project, cx);
    window
        .update(cx, |n, _, cx| {
            n.shell.right_width = 260.;
            n.agents.choice = Some(AdapterConfig {
                cli: None,
                executable: "/opt/bin/claude".into(),
                arguments: vec![],
            });
            cx.notify();
        })
        .unwrap();
    cx.run_until_parked();
    cx.simulate_keystrokes(*window, "cmd-alt-b");
    let press = |label: &str, cx: &mut TestAppContext| {
        let mut visual = VisualTestContext::from_window(*window, cx);
        let center = visual.update(|w, _| {
            snapshots(w)
                .into_iter()
                .find(|el| el.label() == Some(label))
                .unwrap_or_else(|| panic!("missing {label}"))
                .bounds()
                .center()
        });
        visual.simulate_click(center, Modifiers::none());
        cx.run_until_parked();
    };
    let policy =
        |cx: &mut TestAppContext| window.update(cx, |n, _, cx| n.agent_policy(cx)).unwrap();
    assert_eq!(policy(cx).mode, Mode::Ask);
    press("Explore", cx);
    assert_eq!(policy(cx).mode, Mode::Explore);
    assert!(!policy(cx).turbo());
    press("Explore Turbo", cx);
    assert!(policy(cx).turbo());
    press("Live", cx);
    assert!(!policy(cx).turbo());
    press("Live Turbo", cx);
    assert!(policy(cx).turbo());
    press("Explore", cx);
    assert!(policy(cx).turbo());
    press("Explore Turbo", cx);
    assert!(!policy(cx).explore_turbo && policy(cx).live_turbo);
    press("Live", cx);
    for width in [260., 350., 430.] {
        window
            .update(cx, |n, _, cx| {
                n.shell.right_width = width;
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        VisualTestContext::from_window(*window, cx).update(|w, _| {
            let dock = find(w, &[], &"agent-composer".into()).unwrap().bounds();
            let items = snapshots(w);
            let bounds = |label: &str| {
                items
                    .iter()
                    .find(|el| el.label() == Some(label))
                    .unwrap_or_else(|| panic!("missing {label}"))
                    .bounds()
            };
            for line in [
                &["Ask", "Explore", "Live", "Live Turbo"][..],
                &["Choose notebook agent", "Runtime context", "Send"],
            ] {
                let mut edge = dock.left();
                for label in line {
                    let rect = bounds(label);
                    assert!(
                        rect.left() >= edge && rect.right() <= dock.right(),
                        "{label} at {width}: {rect:?} in {dock:?}"
                    );
                    assert!((rect.center().y - bounds(line[0]).center().y).abs() <= px(1.));
                    edge = rect.right();
                }
            }
        });
    }
    press("Ask", cx);
    assert!(!policy(cx).turbo());
    VisualTestContext::from_window(*window, cx).update(|w, _| {
        assert!(
            !snapshots(w)
                .iter()
                .any(|item| matches!(item.label(), Some("Live Turbo" | "Explore Turbo")))
        );
    });
}

#[gpui_kit::test]
fn composer_grows_with_the_message_and_preserves_it_across_cell_prompt(cx: &mut TestAppContext) {
    init(cx);
    let project = cx.new(|_| Project::with_threads("/project".into(), vec![]));
    let window = book(1200., "message.tb", project, cx);
    window
        .update(cx, |n, _, _| n.agents.choice = Some(thread(0).agent))
        .unwrap();
    cx.run_until_parked();
    cx.simulate_keystrokes(*window, "cmd-alt-b");
    let draft = window
        .update(cx, |n, _, _| n.agents.draft.clone().unwrap())
        .unwrap();
    let change = |text: &'static str, cx: &mut TestAppContext| {
        window
            .update(cx, |_, w, cx| {
                draft.update(cx, |input, cx| input.set_value(text, w, cx))
            })
            .unwrap();
        cx.run_until_parked();
        VisualTestContext::from_window(*window, cx).update(|w, _| {
            let send = find(w, &[], &"draft-send".into()).unwrap();
            assert_eq!(send.disabled().unwrap_or(false), text.trim().is_empty());
            find(w, &[], &"agent-composer".into())
                .unwrap()
                .bounds()
                .size
                .height
        })
    };
    let empty = change("   ", cx);
    let normal = change("One\nTwo\nThree", cx);
    assert!(normal > empty);
    let capped = change("1\n2\n3\n4\n5\n6", cx);
    assert!(capped > normal);
    assert_eq!(capped, change("1\n2\n3\n4\n5\n6\n7\n8", cx));
    const QUESTION: &str = "Which checkpoint should I keep?";
    assert_eq!(empty, change(QUESTION, cx));
    click(window, "status-ask", cx);
    cx.run_until_parked();
    cx.simulate_input(*window, "Another question");
    cx.simulate_keystrokes(*window, "escape");
    window
        .update(cx, |n, _, cx| {
            assert!(n.agents.inline.is_none());
            assert_eq!(
                n.agents.draft.as_ref().unwrap().read(cx).value().as_ref(),
                QUESTION
            );
        })
        .unwrap();
    assert_eq!(empty, change("", cx));
}

#[gpui_kit::test]
fn cell_prompt_stays_usable_between_wide_sidebars(cx: &mut TestAppContext) {
    init(cx);
    let project = cx.new(|_| Project::with_threads("/project".into(), vec![]));
    let window = book(1100., "narrow.tb", project, cx);
    window
        .update(cx, |n, _, cx| {
            n.shell.left_width = crate::workspace_state::MAX_LEFT_WIDTH;
            n.shell.right_width = crate::workspace_state::MAX_RIGHT_WIDTH;
            n.set_project_picker_open(true);
            n.shell.pane_open = true;
            cx.notify();
        })
        .unwrap();
    cx.run_until_parked();
    cx.simulate_keystrokes(*window, "cmd-k");
    VisualTestContext::from_window(*window, cx).update(|w, _| {
        let page = find(w, &[], &"notebook-page".into()).unwrap().bounds();
        let prompt = find(w, &[], &"agent-prompt".into()).unwrap().bounds();
        assert_eq!(page.size.width, px(160.));
        assert_eq!(prompt.size.width, px(560.));
        assert_eq!(prompt.center().x, px(550.));
    });
    cx.simulate_keystrokes(*window, "escape");
    window
        .update(cx, |n, _, _| {
            assert!(n.agents.inline.is_none());
            assert!(n.project_picker_open() && n.shell.pane_open);
        })
        .unwrap();
}
