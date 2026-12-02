mod agent_runtime;
mod agent_ui;
mod appearance;
mod connection;
mod notebook;
mod output;
mod preferences;
#[cfg(target_os = "macos")]
mod presentation;
mod transcript;
mod view;

use std::path::{Path, PathBuf};

use gpui_kit::component::input::{Copy, Cut, Paste, Redo, SelectAll, Undo};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Global, KeyBinding, Menu, MenuItem, OsAction,
    QuitMode, WindowBounds, WindowOptions, actions, px, size,
};
use notebook::Notebook;
use url::Url;

actions!(
    turbobook,
    [
        OpenNotebook,
        SaveNotebook,
        SaveNotebookAs,
        NewNotebook,
        CloseNotebook,
        OpenSettings,
        OpenProject,
        AskActiveAgent,
        ShowProjectAgents,
        ToggleRightPane,
        ShowSessionDetails,
        RunAllCells,
        RestartKernel,
        ClearAllOutputs,
        Quit
    ]
);

#[derive(Clone, Debug, PartialEq, gpui_kit::Action)]
#[action(namespace = turbobook, no_json)]
struct OpenRecent(PathBuf);

#[derive(Default)]
struct Documents {
    windows: Vec<(AnyWindowHandle, Option<PathBuf>)>,
    recent: Vec<PathBuf>,
}

impl Global for Documents {}

pub(crate) fn notebook_windows(cx: &App) -> impl Iterator<Item = (AnyWindowHandle, Option<&Path>)> {
    cx.try_global::<Documents>()
        .into_iter()
        .flat_map(|documents| {
            documents
                .windows
                .iter()
                .map(|(handle, path)| (*handle, path.as_deref()))
        })
}

pub(crate) fn focus_notebook(handle: AnyWindowHandle, cx: &mut App) {
    if let Some(path) = cx
        .try_global::<Documents>()
        .and_then(|documents| {
            documents
                .windows
                .iter()
                .find(|(window, _)| *window == handle)
                .and_then(|(_, path)| path.clone())
        })
        .filter(|path| path.is_file())
    {
        if let Err(error) = turbobook::client::record_recent(&path) {
            eprintln!("Turbobook recent notebooks: {error:#}");
        }
        refresh_recent(cx);
    }
    cx.defer(move |cx| {
        if handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
        {
            cx.activate(true);
        }
    });
}

pub(crate) fn notebook_path_changed(handle: AnyWindowHandle, path: Option<&Path>, cx: &mut App) {
    let Some(documents) = cx.try_global::<Documents>() else {
        return;
    };
    let Some(index) = documents
        .windows
        .iter()
        .position(|(window, _)| *window == handle)
    else {
        return;
    };
    if documents.windows[index].1.as_deref() != path {
        cx.global_mut::<Documents>().windows[index].1 = path.map(ToOwned::to_owned);
        cx.refresh_windows();
    }
    refresh_recent(cx);
}

fn open(path: Option<PathBuf>, cx: &mut App) {
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(1100.), px(760.)),
            cx,
        ))),
        window_min_size: Some(size(px(570.), px(360.))),
        ..gpui_kit::component::TitleBar::window_options()
    };
    match appearance::open_window(options, cx, |window, cx| {
        cx.new(|cx| Notebook::new(path.clone(), window, cx))
    }) {
        Ok(handle) => {
            cx.global_mut::<Documents>().windows.push((handle, path));
            cx.refresh_windows();
            cx.activate(true);
        }
        Err(error) => eprintln!("Turbobook: {error:#}"),
    }
}

fn open_notebook(path: PathBuf, cx: &mut App) {
    let path = match turbobook::absolute(&path) {
        Ok(path) => path,
        Err(error) => {
            show_file_error(
                connection::explain(turbobook::feedback::Action::Open, &error),
                cx,
            );
            return;
        }
    };
    let existing = cx
        .global::<Documents>()
        .windows
        .iter()
        .find(|(_, document)| document.as_ref() == Some(&path))
        .map(|(handle, _)| *handle);
    if let Some(handle) = existing {
        focus_notebook(handle, cx);
    } else {
        open(Some(path), cx);
    }
}

fn notebook_url(value: &str) -> Option<PathBuf> {
    let url = Url::parse(value).ok()?;
    if url.scheme() != "file" || url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    let path = url.to_file_path().ok()?;
    path.extension()?.eq_ignore_ascii_case("tb").then_some(path)
}

fn show_file_error(detail: String, cx: &mut App) {
    // AppKit can send the first document URL before the startup window exists.
    cx.defer(move |cx| {
        let handle = cx.active_window().or_else(|| cx.windows().first().copied());
        if let Some(handle) = handle {
            let _ = handle.update(cx, |_, window, cx| {
                drop(window.prompt(
                    gpui_kit::PromptLevel::Warning,
                    "Could not open notebook",
                    Some(&detail),
                    &["OK"],
                    cx,
                ));
            });
        } else {
            eprintln!("Turbobook: {detail}");
        }
    });
}

fn pick_notebook(cx: &mut App) {
    let result = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some("Open Notebook".into()),
    });
    cx.spawn(async move |cx| match result.await {
        Ok(Ok(Some(paths))) => {
            if let Some(path) = paths.into_iter().next() {
                cx.update(|cx| open_notebook(path, cx));
            }
        }
        Ok(Err(error)) => cx.update(|cx| {
            show_file_error(
                connection::explain(turbobook::feedback::Action::ChooseFile, &error),
                cx,
            )
        }),
        _ => {}
    })
    .detach();
}

fn close_all_windows(cx: &mut App) {
    for handle in cx.windows() {
        let _ = handle.update(cx, |_, window, cx| {
            window.dispatch_action(Box::new(CloseNotebook), cx)
        });
    }
}

fn menu(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-,", OpenSettings, None),
        KeyBinding::new("cmd-k", AskActiveAgent, None),
        KeyBinding::new("cmd-shift-j", ShowProjectAgents, None),
        KeyBinding::new("cmd-alt-b", ToggleRightPane, None),
        KeyBinding::new("cmd-n", NewNotebook, None),
        KeyBinding::new("cmd-o", OpenNotebook, None),
        KeyBinding::new("cmd-s", SaveNotebook, None),
        KeyBinding::new("cmd-shift-s", SaveNotebookAs, None),
        KeyBinding::new("cmd-w", CloseNotebook, None),
        KeyBinding::new("cmd-q", Quit, None),
    ]);
    cx.on_action(|_: &OpenSettings, cx| appearance::open_settings(cx));
    cx.on_action(|_: &NewNotebook, cx| open(None, cx));
    cx.on_action(|_: &OpenNotebook, cx| pick_notebook(cx));
    cx.on_action(|_: &Quit, cx| {
        if cx.windows().is_empty() {
            cx.quit();
        } else {
            close_all_windows(cx);
        }
    });
    cx.on_action(|action: &OpenRecent, cx| {
        let path = &action.0;
        if cx
            .global::<Documents>()
            .windows
            .iter()
            .any(|(_, open)| open.as_ref() == Some(path))
            || path.is_file()
        {
            open_notebook(path.clone(), cx);
        } else {
            let detail = format!(
                "{} is unavailable. Use Open Notebook to choose its current location.",
                path.display()
            );
            show_file_error(detail, cx);
        }
    });
    cx.on_window_closed(|cx, id| {
        if let Some(index) = cx
            .global::<Documents>()
            .windows
            .iter()
            .position(|(window, _)| window.window_id() == id)
        {
            cx.global_mut::<Documents>().windows.remove(index);
            cx.refresh_windows();
        }
    })
    .detach();
    cx.on_app_lifecycle(|phase, cx| {
        if phase == gpui_kit::AppLifecyclePhase::Active {
            refresh_recent(cx);
        }
    })
    .detach();
    let recent = turbobook::client::recent().unwrap_or_else(|error| {
        eprintln!("Turbobook recent notebooks: {error:#}");
        Vec::new()
    });
    cx.set_global(Documents {
        recent,
        ..Default::default()
    });
    install_menus(cx);
}

fn refresh_recent(cx: &mut App) {
    let Some(documents) = cx.try_global::<Documents>() else {
        return;
    };
    match turbobook::client::recent() {
        Ok(recent) if recent != documents.recent => {
            cx.global_mut::<Documents>().recent = recent;
            install_menus(cx);
        }
        Err(error) => eprintln!("Turbobook recent notebooks: {error:#}"),
        _ => {}
    }
}

fn install_menus(cx: &mut App) {
    let paths = &cx.global::<Documents>().recent;
    let mut counts = std::collections::HashMap::new();
    for file_name in paths.iter().filter_map(|path| path.file_name()) {
        *counts.entry(file_name).or_insert(0_usize) += 1;
    }
    let recent = Menu::new("Open Recent")
        .disabled(paths.is_empty())
        .items(paths.iter().map(|path| {
            let label = path
                .file_name()
                .filter(|name| counts.get(name) == Some(&1))
                .map_or_else(
                    || path.display().to_string(),
                    |name| name.to_string_lossy().into_owned(),
                );
            MenuItem::action(label, OpenRecent(path.clone()))
        }));
    cx.set_menus([
        Menu::new("Turbobook").items([
            MenuItem::action("Settings…", OpenSettings),
            MenuItem::separator(),
            MenuItem::action("Quit Turbobook", Quit),
        ]),
        Menu::new("File").items([
            MenuItem::action("New Notebook", NewNotebook),
            MenuItem::action("Open Notebook…", OpenNotebook),
            MenuItem::submenu(recent),
            MenuItem::action("Open Project Folder…", OpenProject),
            MenuItem::separator(),
            MenuItem::action("Save", SaveNotebook),
            MenuItem::action("Save As…", SaveNotebookAs),
            MenuItem::separator(),
            MenuItem::action("Close Notebook", CloseNotebook),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", Undo, OsAction::Undo),
            MenuItem::os_action("Redo", Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", Cut, OsAction::Cut),
            MenuItem::os_action("Copy", Copy, OsAction::Copy),
            MenuItem::os_action("Paste", Paste, OsAction::Paste),
            MenuItem::os_action("Select All", SelectAll, OsAction::SelectAll),
        ]),
        Menu::new("Kernel").items([
            MenuItem::action("Run All Cells", RunAllCells),
            MenuItem::action("Restart Kernel", RestartKernel),
            MenuItem::action("Clear All Outputs", ClearAllOutputs),
        ]),
        Menu::new("View").items([
            MenuItem::action("Project Navigator", ShowProjectAgents),
            MenuItem::action("Activity & Threads", ToggleRightPane),
            MenuItem::action("Python technical details…", ShowSessionDetails),
        ]),
        // AppKit maintains its window list in the menu registered with this name.
        Menu::new("Window"),
    ]);
}

fn run() -> anyhow::Result<()> {
    if turbobook::client::serve_if_requested()? {
        return Ok(());
    }
    let path = std::env::args_os().nth(1).map(PathBuf::from);
    let app = gpui_kit::application().with_assets(gpui_kit::assets::Assets);
    let (open_requests, requests) = async_channel::unbounded();
    app.on_open_urls(move |urls| {
        for path in urls.iter().filter_map(|url| notebook_url(url)) {
            let _ = open_requests.try_send(path);
        }
    });
    app.on_reopen(|cx| {
        if cx.windows().is_empty() {
            open(None, cx);
        }
    });
    app.run(move |cx| {
        gpui_kit::init(cx);
        if let Err(error) = preferences::init(cx) {
            eprintln!("Turbobook settings: {error:#}");
        }
        appearance::init(cx);
        cx.set_quit_mode(QuitMode::LastWindowClosed);
        menu(cx);
        #[cfg(target_os = "macos")]
        {
            let app = cx.to_async();
            gpui_macos::MacPlatform::on_should_terminate(move || {
                app.update(|cx| {
                    if cx.windows().is_empty() {
                        return true;
                    }
                    close_all_windows(cx);
                    false
                })
            });
        }
        cx.spawn(async move |cx| {
            cx.update(|cx| {
                if let Some(path) = path {
                    open_notebook(path, cx);
                }
                // AppKit can deliver document URLs before the launch callback.
                while let Ok(path) = requests.try_recv() {
                    open_notebook(path, cx);
                }
                if cx.windows().is_empty() {
                    open(None, cx);
                }
            });
            while let Ok(path) = requests.recv().await {
                cx.update(|cx| open_notebook(path, cx));
            }
        })
        .detach();
    });
    Ok(())
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Turbobook: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    static STATE_DIR_LOCK: Mutex<()> = Mutex::new(());

    struct StateDirGuard {
        _lock: MutexGuard<'static, ()>,
        previous: Option<std::ffi::OsString>,
    }

    impl StateDirGuard {
        fn new(dir: &Path) -> Self {
            let lock = STATE_DIR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let previous = std::env::var_os("TURBOBOOK_STATE_DIR");
            // SAFETY: serialized by STATE_DIR_LOCK across unit tests in this module.
            unsafe { std::env::set_var("TURBOBOOK_STATE_DIR", dir) };
            Self {
                _lock: lock,
                previous,
            }
        }
    }

    impl Drop for StateDirGuard {
        fn drop(&mut self) {
            // SAFETY: serialized by STATE_DIR_LOCK across unit tests in this module.
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var("TURBOBOOK_STATE_DIR", value),
                    None => std::env::remove_var("TURBOBOOK_STATE_DIR"),
                }
            }
        }
    }

    #[gpui_kit::test]
    fn opening_a_path_alias_raises_the_existing_document(cx: &mut gpui_kit::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let _state = StateDirGuard::new(&directory.path().join("state"));
        let path = directory.path().join("First.tb");
        std::fs::write(&path, b"").unwrap();
        let alias = directory.path().join("Alias.tb");
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        cx.update(gpui_kit::init);
        let window = cx.add_window(|_, _| gpui_kit::Empty);
        cx.update(|cx| {
            cx.set_global(Documents {
                windows: vec![(window.into(), Some(path.canonicalize().unwrap()))],
                ..Default::default()
            });
            open_notebook(alias, cx);
        });
        assert_eq!(cx.windows(), vec![window.into()]);
    }

    #[gpui_kit::test]
    fn reusing_an_open_notebook_window_moves_it_to_top_of_open_recent(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let _state = StateDirGuard::new(&directory.path().join("state"));
        let first = directory.path().join("First.tb");
        let second = directory.path().join("Second.tb");
        std::fs::write(&first, b"").unwrap();
        std::fs::write(&second, b"").unwrap();
        let first = turbobook::absolute(&first).unwrap();
        let second = turbobook::absolute(&second).unwrap();
        turbobook::client::record_recent(&first).unwrap();
        turbobook::client::record_recent(&second).unwrap();
        assert_eq!(
            turbobook::client::recent().unwrap(),
            vec![second.clone(), first.clone()]
        );

        cx.update(gpui_kit::init);
        let first_window = cx.add_window(|_, _| gpui_kit::Empty);
        let second_window = cx.add_window(|_, _| gpui_kit::Empty);
        cx.update(|cx| {
            cx.set_global(Documents {
                windows: vec![
                    (first_window.into(), Some(first.clone())),
                    (second_window.into(), Some(second.clone())),
                ],
                recent: vec![second.clone(), first.clone()],
            });
            open_notebook(first.clone(), cx);
            assert_eq!(
                cx.global::<Documents>().recent,
                vec![first.clone(), second.clone()]
            );
        });
        assert_eq!(
            turbobook::client::recent().unwrap(),
            vec![first.clone(), second.clone()]
        );
        assert_eq!(cx.windows().len(), 2);

        cx.update(|cx| {
            focus_notebook(second_window.into(), cx);
            assert_eq!(
                cx.global::<Documents>().recent,
                vec![second.clone(), first.clone()]
            );
        });
    }

    #[test]
    fn document_urls_decode_file_names_and_accept_only_notebooks() {
        assert_eq!(
            notebook_url("file:///tmp/space%20%E6%97%A5%E6%9C%AC%23100%25.tb"),
            Some(PathBuf::from("/tmp/space 日本#100%.tb")),
        );
        assert_eq!(
            notebook_url("file://localhost/tmp/ANALYSIS.TB"),
            Some(PathBuf::from("/tmp/ANALYSIS.TB")),
        );
        assert_eq!(notebook_url("file://remote/tmp/example.tb"), None);
        assert_eq!(notebook_url("https://example.org/example.tb"), None);
        assert_eq!(notebook_url("file:///tmp/example.txt"), None);
    }
}
