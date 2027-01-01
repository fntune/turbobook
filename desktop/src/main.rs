mod agent_runtime;
mod agent_ui;
mod appearance;
mod bookmarks;
mod chart;
mod colab_forms;
mod command_palette;
mod completion;
mod connection;
mod drive_ui;
mod find_bar;
mod notebook;
mod output;
mod preferences;
#[cfg(target_os = "macos")]
mod presentation;
mod schema_panel;
mod transcript;
mod variables_panel;
mod view;
mod widgets;
mod workspace;
mod workspace_state;

use std::path::{Path, PathBuf};

use gpui_kit::component::input::{Copy, Cut, Paste, Redo, SelectAll, Undo};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Global, KeyBinding, Menu, MenuItem, OsAction,
    QuitMode, WindowBounds, WindowOptions, actions, point, px, size,
};
use notebook::{ExportFormat, Notebook};
use url::Url;
use workspace::Workspace;

actions!(
    turbobook,
    [
        About,
        OpenNotebook,
        SaveNotebook,
        SaveNotebookAs,
        SaveNotebookClean,
        ExportAsIpynb,
        ExportAsPy,
        ExportAsMd,
        ExportAsHtml,
        NewNotebook,
        NewTab,
        NewCell,
        CloseNotebook,
        CloseWindow,
        NextTab,
        PreviousTab,
        OpenSettings,
        OpenProject,
        OpenCommandPalette,
        OpenQuickOpen,
        OpenFind,
        OpenFindReplace,
        FindNext,
        FindPrevious,
        SplitCellAtCursor,
        MergeCellBelow,
        ToggleOutline,
        AskActiveAgent,
        ShowProjectAgents,
        ToggleRightPane,
        ShowSessionDetails,
        RunAllCells,
        RestartKernel,
        RestartAndRunAll,
        ClearAllOutputs,
        SwitchInterpreter,
        OpenFromDrive,
        OpenColabUrl,
        PushToDrive,
        SyncWithDrive,
        ConnectColabDefault,
        SwitchLocalPython,
        OpenColabSettings,
        MountColabDrive,
        UploadToColab,
        DownloadFromColab,
        ZoomIn,
        ZoomOut,
        ResetZoom,
        Hide,
        HideOthers,
        ShowAll,
        MinimizeWindow,
        ZoomWindow,
        ToggleFullScreen,
        Quit
    ]
);

#[derive(Clone, Debug, PartialEq, gpui_kit::Action)]
#[action(namespace = turbobook, no_json)]
struct SelectTab(usize);

#[derive(Clone, Debug, PartialEq, gpui_kit::Action)]
#[action(namespace = turbobook, no_json)]
struct OpenRecent(PathBuf);

#[derive(Clone, Debug, PartialEq, gpui_kit::Action)]
#[action(namespace = turbobook, no_json)]
struct OpenUrl(&'static str);

#[derive(Default)]
pub(crate) struct Quitting(pub(crate) bool);
impl Global for Quitting {}

pub(crate) fn cancel_quit(cx: &mut App) {
    if cx.has_global::<Quitting>() {
        cx.global_mut::<Quitting>().0 = false;
    }
}

#[derive(Default)]
struct Documents {
    windows: Vec<(AnyWindowHandle, Option<PathBuf>)>,
    recent: Vec<PathBuf>,
    recent_overrides: std::collections::HashMap<PathBuf, PathBuf>,
    pending_recent_replacements: Vec<(PathBuf, PathBuf)>,
    #[cfg(test)]
    last_file_error: Option<String>,
}

impl Global for Documents {}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct StoredRecentEntry {
    path: PathBuf,
    opened_at: String,
}

pub(crate) fn saved_recent_notebooks(cx: &App) -> Vec<PathBuf> {
    let mut paths = turbobook::client::recent().unwrap_or_default();
    if let Some(docs) = cx.try_global::<Documents>() {
        for path in &docs.recent {
            if !paths.iter().any(|existing| existing == path) {
                paths.push(path.clone());
            }
        }
    }
    paths
}

fn rewrite_stored_recent_notebooks(replacements: &[(PathBuf, PathBuf)]) -> anyhow::Result<bool> {
    use std::{
        collections::{HashMap, HashSet},
        fs::{self, OpenOptions},
        os::unix::fs::OpenOptionsExt as _,
    };

    if replacements.is_empty() {
        return Ok(false);
    }
    let map: HashMap<&Path, &Path> = replacements
        .iter()
        .map(|(old, new)| (old.as_path(), new.as_path()))
        .collect();
    let state = turbobook::storage::state_dir()?;
    let index = state.join("native-recent.json");
    if !index.exists() {
        // Materialize legacy recent list if present before rewriting.
        let _ = turbobook::client::recent();
        if !index.exists() {
            return Ok(false);
        }
    }
    fs::create_dir_all(&state)?;
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(state.join("native-recent.lock"))?;
    let lock_deadline = std::time::Instant::now() + std::time::Duration::from_millis(50);
    loop {
        match lock_file.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= lock_deadline {
                    anyhow::bail!("native-recent.lock is busy");
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
    let raw = fs::read(&index)?;
    let entries: Vec<StoredRecentEntry> = serde_json::from_slice(&raw)?;
    let mut changed = false;
    let mut seen: HashSet<PathBuf> = HashSet::with_capacity(entries.len());
    let mut updated: Vec<StoredRecentEntry> = Vec::with_capacity(entries.len());
    for mut entry in entries {
        if let Some(&replacement) = map.get(entry.path.as_path())
            && replacement != entry.path
        {
            entry.path = replacement.to_path_buf();
            changed = true;
        }
        if seen.insert(entry.path.clone()) {
            updated.push(entry);
        } else {
            changed = true;
        }
    }
    if changed {
        updated.truncate(20);
        let mut bytes = serde_json::to_vec_pretty(&updated)?;
        bytes.push(b'\n');
        turbobook::storage::write_atomic(&index, &bytes)?;
    }
    Ok(changed)
}

pub(crate) fn replace_recent_notebooks(
    persisted_replacements: &[(PathBuf, PathBuf)],
    in_memory_overrides: &[(PathBuf, PathBuf)],
    cx: &mut App,
) -> Vec<PathBuf> {
    let mut overrides: Vec<(PathBuf, PathBuf)> = in_memory_overrides.to_vec();
    let (persisted_ok, vacated_paths) = if persisted_replacements.is_empty() {
        (true, Vec::new())
    } else {
        match rewrite_stored_recent_notebooks(persisted_replacements) {
            Ok(_) => (
                true,
                persisted_replacements
                    .iter()
                    .map(|(old, _)| old.clone())
                    .collect(),
            ),
            Err(error) => {
                eprintln!("Turbobook recent notebooks migration: {error:#}");
                overrides.extend(persisted_replacements.iter().cloned());
                (false, Vec::new())
            }
        }
    };
    if cx.has_global::<Documents>() {
        let map: std::collections::HashMap<&Path, &Path> = persisted_replacements
            .iter()
            .map(|(old, new)| (old.as_path(), new.as_path()))
            .collect();
        let disk_recent = turbobook::client::recent().ok();
        let docs = cx.global_mut::<Documents>();
        if persisted_ok {
            for (old, _) in persisted_replacements {
                docs.recent_overrides.remove(old);
                docs.pending_recent_replacements.retain(|(p, _)| p != old);
            }
        } else {
            for pair in persisted_replacements {
                if !docs
                    .pending_recent_replacements
                    .iter()
                    .any(|(old, _)| old == &pair.0)
                {
                    docs.pending_recent_replacements.push(pair.clone());
                }
            }
        }
        for (old, new) in overrides {
            docs.recent_overrides.insert(old, new);
        }
        if let Some(recent) = disk_recent {
            docs.recent = recent;
        } else if persisted_ok && !persisted_replacements.is_empty() {
            let mut seen = std::collections::HashSet::new();
            let mut next = Vec::with_capacity(docs.recent.len());
            for path in std::mem::take(&mut docs.recent) {
                let mapped = map
                    .get(path.as_path())
                    .map(|p| p.to_path_buf())
                    .unwrap_or(path);
                if seen.insert(mapped.clone()) {
                    next.push(mapped);
                }
            }
            docs.recent = next;
        }
        install_menus(cx);
    }
    vacated_paths
}

pub(crate) fn retry_pending_recent_migrations(cx: &mut App) -> bool {
    let mut migrated_any = false;
    for _ in 0..8 {
        let pending = cx
            .try_global::<Documents>()
            .map(|docs| docs.pending_recent_replacements.clone())
            .unwrap_or_default();
        if pending.is_empty() {
            break;
        }
        let eligible: Vec<(PathBuf, PathBuf)> = pending
            .into_iter()
            .filter(|(_, new)| bookmarks::has_persisted_bookmark(new, cx))
            .collect();
        if eligible.is_empty() {
            break;
        }
        let vacated = replace_recent_notebooks(&eligible, &[], cx);
        if vacated.is_empty() {
            break;
        }
        migrated_any = true;
        let committed_phase2 = bookmarks::finalize_vacated_bookmark_keys(&vacated, cx);
        if !committed_phase2 {
            break;
        }
        // Promote any chained `recent_overrides` whose destination now has a persisted bookmark.
        if let Some(docs) = cx.try_global::<Documents>() {
            let mut newly_ready = Vec::new();
            for (old, new) in &docs.recent_overrides {
                if !docs
                    .pending_recent_replacements
                    .iter()
                    .any(|(p, _)| p == old)
                    && bookmarks::has_persisted_bookmark(new, cx)
                {
                    newly_ready.push((old.clone(), new.clone()));
                }
            }
            if !newly_ready.is_empty() {
                cx.global_mut::<Documents>()
                    .pending_recent_replacements
                    .extend(newly_ready);
            }
        }
    }
    migrated_any
}

fn open_recent_notebook(raw_path: &Path, cx: &mut App) {
    let target = cx
        .try_global::<Documents>()
        .and_then(|docs| docs.recent_overrides.get(raw_path).cloned())
        .unwrap_or_else(|| raw_path.to_path_buf());
    let (path, guard) = match bookmarks::acquire_recent(&target, cx) {
        bookmarks::RecentBookmarkLookup::Ready { path, scope } => (path, scope),
        bookmarks::RecentBookmarkLookup::Unavailable(unavailable_path) => {
            let detail = format!(
                "{} is unavailable. Use Open Notebook to choose its current location.",
                unavailable_path.display()
            );
            show_file_error(detail, cx);
            return;
        }
    };
    if cx
        .global::<Documents>()
        .windows
        .iter()
        .any(|(_, open)| open.as_ref() == Some(&path))
        || path.is_file()
    {
        open_notebook_then_inner(path, false, guard, None, cx);
    } else {
        let detail = format!(
            "{} is unavailable. Use Open Notebook to choose its current location.",
            path.display()
        );
        show_file_error(detail, cx);
    }
}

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

pub(crate) fn record_recent_notebook(path: &Path, cx: &App) {
    let persistable = bookmarks::persistable_path(path, cx);
    if !bookmarks::has_persisted_bookmark(&persistable, cx) {
        return;
    }
    if let Ok(state) = turbobook::storage::state_dir() {
        let lock_path = state.join("native-recent.lock");
        if lock_path.exists()
            && let Ok(lock_file) = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&lock_path)
            && matches!(lock_file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
        {
            eprintln!(
                "Turbobook recent notebooks: native-recent.lock is busy; skipping recent write"
            );
            return;
        }
    }
    if let Err(error) = turbobook::client::record_recent(&persistable) {
        eprintln!("Turbobook recent notebooks: {error:#}");
    }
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
        record_recent_notebook(&path, cx);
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

fn workspace_window_options(cx: &mut App) -> WindowOptions {
    let mut base = gpui_kit::component::TitleBar::window_options();
    if let Some(titlebar) = base.titlebar.as_mut() {
        titlebar.traffic_light_position = Some(point(px(14.), px(14.)));
    }
    // Use a 16:10 Store window when the screen has room for the menu bar and Dock.
    let initial_size = if cfg!(feature = "mac-app-store")
        && cx.primary_display().is_some_and(|display| {
            let screen = display.bounds().size;
            screen.width >= px(1340.) && screen.height >= px(900.)
        }) {
        size(px(1280.), px(800.))
    } else {
        size(px(1220.), px(780.))
    };
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            initial_size,
            cx,
        ))),
        window_min_size: Some(size(px(620.), px(380.))),
        ..base
    }
}

fn open(path: Option<PathBuf>, cx: &mut App) {
    open_with_launch(
        path.map(|path| workspace::LaunchPath {
            path,
            scope: None,
            explicit: false,
            deferred_cold_launch: false,
        }),
        cx,
    );
}

fn open_with_launch(launch: Option<workspace::LaunchPath>, cx: &mut App) {
    let recorded_path = launch.as_ref().map(|item| item.path.clone());
    let options = workspace_window_options(cx);
    match appearance::open_window(options, cx, |window, cx| {
        cx.new(|cx| Workspace::new_with_launch(launch, window, cx))
    }) {
        Ok(handle) => {
            cx.global_mut::<Documents>()
                .windows
                .push((handle, recorded_path));
            cx.refresh_windows();
            cx.activate(true);
        }
        Err(error) => eprintln!("Turbobook: {error:#}"),
    }
}

fn open_restored_with_paths(launch_paths: Vec<PathBuf>, cx: &mut App) {
    let _ = open_restored_with_paths_mode(launch_paths, false, cx);
}

fn open_restored_with_paths_mode(
    launch_paths: Vec<PathBuf>,
    offline: bool,
    cx: &mut App,
) -> Option<AnyWindowHandle> {
    let state = workspace_state::WorkspaceState::current(cx);
    let pending_launch: Vec<workspace::LaunchPath> = launch_paths
        .into_iter()
        .map(workspace::LaunchPath::cold_launch)
        .collect();
    let options = workspace_window_options(cx);
    let mut outcome = workspace::ColdLaunchOutcome::default();
    let mut active_path: Option<PathBuf> = None;
    let opened = appearance::open_window(options, cx, |window, cx| {
        cx.new(|cx| {
            let (ws, launch_outcome) = if offline {
                #[cfg(test)]
                {
                    Workspace::new_restored_offline_with_cold_launch(
                        state,
                        pending_launch,
                        window,
                        cx,
                    )
                }
                #[cfg(not(test))]
                {
                    Workspace::new_restored_with_cold_launch(state, pending_launch, window, cx)
                }
            } else {
                Workspace::new_restored_with_cold_launch(state, pending_launch, window, cx)
            };
            outcome = launch_outcome;
            active_path = ws.active_local_path(cx);
            ws
        })
    });
    for abs in &outcome.opened_launch_paths {
        if abs.is_file() {
            record_recent_notebook(abs, cx);
        }
    }
    if !outcome.opened_launch_paths.is_empty() {
        refresh_recent(cx);
    }
    for detail in outcome.errors {
        show_file_error(detail, cx);
    }
    match opened {
        Ok(handle) => {
            cx.global_mut::<Documents>()
                .windows
                .push((handle, active_path));
            cx.refresh_windows();
            cx.activate(true);
            Some(handle)
        }
        Err(error) => {
            eprintln!("Turbobook: {error:#}");
            None
        }
    }
}

#[cfg_attr(feature = "mac-app-store", allow(dead_code))]
pub(crate) fn open_remote_notebook(
    connection: turbobook::hosting::SshConnection,
    path: Option<PathBuf>,
    cx: &mut App,
) {
    open_remote_notebook_then(connection, path, None, cx);
}

pub(crate) fn open_remote_notebook_then(
    connection: turbobook::hosting::SshConnection,
    path: Option<PathBuf>,
    then: Option<OpenNotebookCallback>,
    cx: &mut App,
) {
    if cx
        .try_global::<Documents>()
        .is_some_and(|docs| docs.windows.is_empty())
    {
        open(None, cx);
    }
    let target = cx
        .active_window()
        .into_iter()
        .chain(cx.windows().into_iter().rev())
        .find(|handle| {
            handle
                .downcast::<gpui_kit::base::Root>()
                .and_then(|root| root.read(cx).ok())
                .and_then(|root| root.view().clone().downcast::<Workspace>().ok())
                .is_some()
        });
    if let Some(handle) = target {
        let mut then = then;
        cx.defer(move |cx| {
            let _ = handle.update(cx, |root, window, cx| {
                if let Ok(root) = root.downcast::<gpui_kit::base::Root>()
                    && let Ok(workspace) = root.read(cx).view().clone().downcast::<Workspace>()
                {
                    let book = workspace.update(cx, |ws, cx| {
                        ws.open_remote_notebook_tab(connection, path, window, cx)
                    });
                    if let Some(callback) = then.take() {
                        callback(book, window, cx);
                    }
                    window.activate_window();
                }
            });
        });
    }
}

#[cfg(test)]
fn open_notebook(path: PathBuf, cx: &mut App) {
    open_notebook_then(path, None, cx);
}

fn open_explicit_notebook(path: PathBuf, cx: &mut App) {
    open_notebook_then_inner(path, true, None, None, cx);
}

type OpenNotebookCallback =
    Box<dyn FnOnce(gpui_kit::Entity<Notebook>, &mut gpui_kit::Window, &mut App)>;

fn workspace_in_window(handle: AnyWindowHandle, cx: &App) -> Option<gpui_kit::Entity<Workspace>> {
    let root = handle.downcast::<gpui_kit::base::Root>()?.read(cx).ok()?;
    root.view().clone().downcast::<Workspace>().ok()
}

pub(crate) fn open_notebook_then(path: PathBuf, then: Option<OpenNotebookCallback>, cx: &mut App) {
    open_notebook_then_inner(path, false, None, then, cx);
}

fn open_notebook_then_inner(
    path: PathBuf,
    explicit: bool,
    preacquired_guard: Option<bookmarks::ScopeGuard>,
    then: Option<OpenNotebookCallback>,
    cx: &mut App,
) {
    let (path, scope_guard) = if let Some(guard) = preacquired_guard {
        (path, Some(guard))
    } else if explicit {
        bookmarks::record(&path, cx);
        bookmarks::acquire_explicit(&path, cx)
    } else {
        bookmarks::acquire(&path, cx)
    };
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
    let (path, scope_guard) = if explicit {
        bookmarks::record(&path, cx);
        if scope_guard.is_none() {
            bookmarks::acquire_explicit(&path, cx)
        } else {
            (path, scope_guard)
        }
    } else {
        (path, scope_guard)
    };
    // A workspace can outlive its original tab. Only live tabs identify its documents.
    let mut target_workspace = None;
    let mut matched = false;
    for handle in cx
        .active_window()
        .into_iter()
        .chain(cx.windows().into_iter().rev())
    {
        let Some(workspace) = workspace_in_window(handle, cx) else {
            continue;
        };
        target_workspace.get_or_insert(handle);
        if workspace
            .read(cx)
            .find_notebook_by_path(&path, cx)
            .is_some()
        {
            target_workspace = Some(handle);
            matched = true;
            break;
        }
    }
    let standalone = notebook_windows(cx)
        .find(|(handle, document)| {
            !matched
                && *document == Some(path.as_path())
                && workspace_in_window(*handle, cx).is_none()
        })
        .map(|(handle, _)| handle);
    if let Some(handle) = standalone {
        focus_notebook(handle, cx);
        if let Some(callback) = then {
            cx.defer(move |cx| {
                let _guard = scope_guard;
                let _ = handle.update(cx, |root, window, cx| {
                    if let Ok(root) = root.downcast::<gpui_kit::base::Root>()
                        && let Ok(book) = root.read(cx).view().clone().downcast::<Notebook>()
                        && workspace::same_notebook_path(book.read(cx).path.as_deref(), &path)
                    {
                        callback(book, window, cx);
                    }
                });
            });
        }
        return;
    }
    if let Some(handle) = target_workspace {
        if path.is_file() {
            record_recent_notebook(&path, cx);
            refresh_recent(cx);
        }
        let mut then = then;
        cx.defer(move |cx| {
            let mut scope_guard = scope_guard;
            let _ = handle.update(cx, |root, window, cx| {
                if let Ok(root) = root.downcast::<gpui_kit::base::Root>()
                    && let Ok(workspace) = root.read(cx).view().clone().downcast::<Workspace>()
                {
                    let guard = scope_guard.take();
                    workspace.update(cx, |ws, cx| {
                        ws.open_path_in_tab_with_scope(
                            path.clone(),
                            None,
                            guard,
                            explicit,
                            window,
                            cx,
                        )
                    });
                    if let Some(callback) = then.take()
                        && let Some(book) = workspace.read(cx).find_notebook_by_path(&path, cx)
                    {
                        callback(book, window, cx);
                    }
                }
                window.activate_window();
            });
            cx.activate(true);
        });
        return;
    }
    if path.is_file() {
        record_recent_notebook(&path, cx);
        refresh_recent(cx);
    }
    open_with_launch(
        Some(workspace::LaunchPath {
            path: path.clone(),
            scope: scope_guard,
            explicit,
            deferred_cold_launch: false,
        }),
        cx,
    );
    if let Some(callback) = then {
        let mut then = Some(callback);
        cx.defer(move |cx| {
            for handle in cx.windows() {
                let done = handle
                    .update(cx, |root, window, cx| {
                        let Ok(root) = root.downcast::<gpui_kit::base::Root>() else {
                            return false;
                        };
                        let view = root.read(cx).view().clone();
                        let book = if let Ok(workspace) = view.clone().downcast::<Workspace>() {
                            workspace.read(cx).find_notebook_by_path(&path, cx)
                        } else {
                            view.downcast::<Notebook>().ok().filter(|b| {
                                workspace::same_notebook_path(b.read(cx).path.as_deref(), &path)
                            })
                        };
                        let Some(book) = book else {
                            return false;
                        };
                        if let Some(callback) = then.take() {
                            callback(book, window, cx);
                        }
                        true
                    })
                    .unwrap_or(false);
                if done {
                    break;
                }
            }
        });
    }
}

fn notebook_url(value: &str) -> Option<PathBuf> {
    let url = Url::parse(value).ok()?;
    if url.scheme() != "file" || url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    let path = url.to_file_path().ok()?;
    let ext = path.extension()?;
    (ext.eq_ignore_ascii_case("tb") || ext.eq_ignore_ascii_case("ipynb")).then_some(path)
}

pub(crate) fn open_new_window(cx: &mut App) {
    cx.defer(|cx| open(None, cx));
}

pub(crate) fn pick_notebook_dialog(cx: &mut App) {
    pick_notebook(cx);
}

fn show_file_error(detail: String, cx: &mut App) {
    #[cfg(test)]
    if cx.has_global::<Documents>() {
        cx.global_mut::<Documents>().last_file_error = Some(detail.clone());
    }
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
                cx.update(|cx| {
                    bookmarks::record(&path, cx);
                    open_explicit_notebook(path, cx);
                });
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

fn close_window_handle(handle: AnyWindowHandle, cx: &mut App) {
    // Defer so actions triggered inside an active window's keystroke dispatch
    // (such as Cmd+Q / Cmd+W) never hit a re-entrant window borrow failure.
    cx.defer(move |cx| {
        let _ = handle.update(cx, |root, window, cx| {
            match root.downcast::<gpui_kit::base::Root>() {
                Ok(root) => {
                    let view = root.read(cx).view().clone();
                    if let Ok(workspace) = view.clone().downcast::<Workspace>() {
                        if workspace.update(cx, |ws, cx| ws.ask_close_window(window, cx)) {
                            window.remove_window();
                        }
                    } else if let Ok(notebook) = view.downcast::<Notebook>() {
                        if notebook.update(cx, |book, cx| book.ask_close(window, cx)) {
                            window.remove_window();
                        }
                    } else {
                        window.remove_window();
                    }
                }
                Err(root) => match root.downcast::<Notebook>() {
                    Ok(notebook) => {
                        if notebook.update(cx, |book, cx| book.ask_close(window, cx)) {
                            window.remove_window();
                        }
                    }
                    Err(_) => window.remove_window(),
                },
            }
        });
    });
}

fn close_active_tab_or_window(handle: AnyWindowHandle, cx: &mut App) {
    cx.defer(move |cx| {
        let _ = handle.update(cx, |root, window, cx| {
            match root.downcast::<gpui_kit::base::Root>() {
                Ok(root) => {
                    let view = root.read(cx).view().clone();
                    if let Ok(workspace) = view.clone().downcast::<Workspace>() {
                        workspace.update(cx, |ws, cx| ws.close_active_tab(window, cx));
                    } else if let Ok(notebook) = view.downcast::<Notebook>() {
                        if notebook.update(cx, |book, cx| book.ask_close(window, cx)) {
                            window.remove_window();
                        }
                    } else {
                        window.remove_window();
                    }
                }
                Err(root) => match root.downcast::<Notebook>() {
                    Ok(notebook) => {
                        if notebook.update(cx, |book, cx| book.ask_close(window, cx)) {
                            window.remove_window();
                        }
                    }
                    Err(_) => window.remove_window(),
                },
            }
        });
    });
}

fn close_all_windows(cx: &mut App) {
    for handle in cx.windows() {
        close_window_handle(handle, cx);
    }
}

fn with_active_workspace(
    cx: &mut App,
    action: impl FnOnce(&mut Workspace, &mut gpui_kit::Window, &mut gpui_kit::Context<Workspace>)
    + 'static,
) {
    let handle = cx
        .active_window()
        .or_else(|| {
            cx.try_global::<Documents>()
                .and_then(|docs| docs.windows.last().map(|(handle, _)| *handle))
        })
        .or_else(|| cx.windows().last().copied());
    let Some(handle) = handle else {
        return;
    };
    let mut action = Some(action);
    cx.defer(move |cx| {
        let _ = handle.update(cx, |root, window, cx| {
            if let Ok(root) = root.downcast::<gpui_kit::base::Root>()
                && let Ok(workspace) = root.read(cx).view().clone().downcast::<Workspace>()
                && let Some(f) = action.take()
            {
                workspace.update(cx, |ws, cx| f(ws, window, cx));
            }
        });
    });
}

fn with_active_notebook(
    cx: &mut App,
    action: impl FnOnce(&mut Notebook, &mut gpui_kit::Window, &mut gpui_kit::Context<Notebook>)
    + 'static,
) {
    let handle = cx
        .active_window()
        .or_else(|| {
            cx.try_global::<Documents>()
                .and_then(|docs| docs.windows.last().map(|(handle, _)| *handle))
        })
        .or_else(|| cx.windows().last().copied());
    let Some(handle) = handle else {
        return;
    };
    let mut action = Some(action);
    cx.defer(move |cx| {
        let _ = handle.update(cx, |root, window, cx| {
            let notebook = match root.downcast::<gpui_kit::base::Root>() {
                Ok(root) => {
                    let view = root.read(cx).view().clone();
                    if let Ok(workspace) = view.clone().downcast::<Workspace>() {
                        Some(workspace.read(cx).active_notebook())
                    } else {
                        view.downcast::<Notebook>().ok()
                    }
                }
                Err(root) => root.downcast::<Notebook>().ok(),
            };
            if let Some(notebook) = notebook {
                let f = action.take().unwrap();
                notebook.update(cx, |book, cx| f(book, window, cx));
            }
        });
    });
}

fn with_active_window(
    cx: &mut App,
    action: impl FnOnce(&mut gpui_kit::Window, &mut App) + 'static,
) {
    let Some(handle) = cx.active_window().or_else(|| cx.windows().last().copied()) else {
        return;
    };
    let mut action = Some(action);
    cx.defer(move |cx| {
        let _ = handle.update(cx, |_, window, cx| {
            if let Some(f) = action.take() {
                f(window, cx);
            }
        });
    });
}

pub(crate) fn adjust_font_size(delta: Option<i8>, cx: &mut App) {
    let next = match delta {
        Some(step) => preferences::FontSize::current(cx).stepped(step),
        None => preferences::FontSize::default(),
    };
    let mut prefs = preferences::Preferences::current(cx);
    let stored = (next.points() != preferences::DEFAULT_FONT_SIZE).then_some(next);
    if prefs.font_size == stored {
        return;
    }
    prefs.font_size = stored;
    match prefs.save(cx) {
        Ok(outcome) => {
            if let Some(warning) = outcome.durability_warning() {
                eprintln!("Turbobook font size warning: {warning}");
            }
        }
        Err(error) => {
            eprintln!("Turbobook font size: {error:#}");
        }
    }
}

fn show_about(cx: &mut App) {
    let detail = format!(
        "Version {}\nNative Python notebook for terminal, Mac, and coding agents.",
        env!("CARGO_PKG_VERSION")
    );
    with_active_window(cx, move |window, cx| {
        drop(window.prompt(
            gpui_kit::PromptLevel::Info,
            "Turbobook",
            Some(&detail),
            &["OK"],
            cx,
        ));
    });
}

fn request_quit(cx: &mut App) {
    if cx.windows().is_empty() {
        cx.quit();
        return;
    }
    cx.set_global(Quitting(true));
    close_all_windows(cx);
}

fn menu(cx: &mut App) {
    cx.set_global(Quitting(false));
    cx.bind_keys([
        KeyBinding::new("cmd-,", OpenSettings, None),
        KeyBinding::new("cmd-shift-p", OpenCommandPalette, None),
        KeyBinding::new("cmd-p", OpenQuickOpen, None),
        KeyBinding::new("cmd-f", OpenFind, None),
        KeyBinding::new("cmd-alt-f", OpenFindReplace, None),
        KeyBinding::new("cmd-g", FindNext, None),
        KeyBinding::new("cmd-shift-g", FindPrevious, None),
        KeyBinding::new("cmd-shift--", SplitCellAtCursor, None),
        KeyBinding::new("cmd-shift-_", SplitCellAtCursor, None),
        KeyBinding::new("cmd-shift-m", MergeCellBelow, None),
        KeyBinding::new("cmd-k", AskActiveAgent, None),
        KeyBinding::new("cmd-b", ShowProjectAgents, None),
        KeyBinding::new("cmd-shift-j", ShowProjectAgents, None),
        KeyBinding::new("cmd-alt-b", ToggleRightPane, None),
        KeyBinding::new("cmd-t", NewTab, None),
        KeyBinding::new("cmd-n", NewNotebook, None),
        KeyBinding::new("cmd-o", OpenNotebook, None),
        KeyBinding::new("cmd-shift-o", OpenProject, None),
        KeyBinding::new("cmd-s", SaveNotebook, None),
        KeyBinding::new("cmd-shift-s", SaveNotebookAs, None),
        KeyBinding::new("cmd-w", CloseNotebook, None),
        KeyBinding::new("cmd-shift-w", CloseWindow, None),
        KeyBinding::new("ctrl-tab", NextTab, None),
        KeyBinding::new("cmd-shift-]", NextTab, None),
        KeyBinding::new("ctrl-shift-tab", PreviousTab, None),
        KeyBinding::new("cmd-shift-[", PreviousTab, None),
        KeyBinding::new("cmd-1", SelectTab(0), None),
        KeyBinding::new("cmd-2", SelectTab(1), None),
        KeyBinding::new("cmd-3", SelectTab(2), None),
        KeyBinding::new("cmd-4", SelectTab(3), None),
        KeyBinding::new("cmd-5", SelectTab(4), None),
        KeyBinding::new("cmd-6", SelectTab(5), None),
        KeyBinding::new("cmd-7", SelectTab(6), None),
        KeyBinding::new("cmd-8", SelectTab(7), None),
        KeyBinding::new("cmd-9", SelectTab(8), None),
        KeyBinding::new("cmd-alt-r", RunAllCells, None),
        KeyBinding::new("cmd-shift-alt-r", RestartAndRunAll, None),
        KeyBinding::new("cmd-=", ZoomIn, None),
        KeyBinding::new("cmd-+", ZoomIn, None),
        KeyBinding::new("cmd--", ZoomOut, None),
        KeyBinding::new("cmd-0", ResetZoom, None),
        KeyBinding::new("cmd-h", Hide, None),
        KeyBinding::new("cmd-alt-h", HideOthers, None),
        KeyBinding::new("cmd-m", MinimizeWindow, None),
        KeyBinding::new("ctrl-cmd-f", ToggleFullScreen, None),
        KeyBinding::new("cmd-q", Quit, None),
    ]);
    cx.on_action(|_: &About, cx| show_about(cx));
    cx.on_action(|_: &OpenSettings, cx| cx.defer(appearance::open_settings));
    cx.on_action(|_: &NewNotebook, cx| cx.defer(|cx| open(None, cx)));
    cx.on_action(|_: &NewTab, cx| {
        if cx.windows().is_empty() {
            cx.defer(|cx| open(None, cx));
        } else {
            with_active_workspace(cx, |ws, window, cx| ws.new_tab(None, None, window, cx));
        }
    });
    cx.on_action(|_: &NextTab, cx| {
        with_active_workspace(cx, |ws, window, cx| ws.cycle_visible_tab(1, window, cx));
    });
    cx.on_action(|_: &PreviousTab, cx| {
        with_active_workspace(cx, |ws, window, cx| ws.cycle_visible_tab(-1, window, cx));
    });
    cx.on_action(|action: &SelectTab, cx| {
        let index = action.0;
        with_active_workspace(cx, move |ws, window, cx| {
            ws.select_visible_tab_index(index, window, cx)
        });
    });
    cx.on_action(|_: &OpenNotebook, cx| pick_notebook(cx));
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.on_action(|_: &MinimizeWindow, cx| {
        with_active_window(cx, |window, _| window.minimize_window());
    });
    cx.on_action(|_: &ZoomWindow, cx| {
        with_active_window(cx, |window, _| window.zoom_window());
    });
    cx.on_action(|_: &ToggleFullScreen, cx| {
        with_active_window(cx, |window, _| window.toggle_fullscreen());
    });
    cx.on_action(|_: &ZoomIn, cx| adjust_font_size(Some(1), cx));
    cx.on_action(|_: &ZoomOut, cx| adjust_font_size(Some(-1), cx));
    cx.on_action(|_: &ResetZoom, cx| adjust_font_size(None, cx));
    cx.on_action(|action: &OpenUrl, cx| cx.open_url(action.0));
    cx.on_action(|_: &CloseNotebook, cx| {
        if let Some(handle) = cx.active_window().or_else(|| cx.windows().last().copied()) {
            close_active_tab_or_window(handle, cx);
        }
    });
    cx.on_action(|_: &CloseWindow, cx| {
        if let Some(handle) = cx.active_window().or_else(|| cx.windows().last().copied()) {
            close_window_handle(handle, cx);
        }
    });
    cx.on_action(|_: &NewCell, cx| {
        with_active_notebook(cx, |book, window, cx| book.add_cell(None, window, cx));
    });
    cx.on_action(|_: &SaveNotebook, cx| {
        with_active_notebook(cx, |book, window, cx| book.save(false, false, window, cx));
    });
    cx.on_action(|_: &SaveNotebookAs, cx| {
        with_active_notebook(cx, |book, window, cx| book.save(true, false, window, cx));
    });
    cx.on_action(|_: &SaveNotebookClean, cx| {
        with_active_notebook(cx, |book, window, cx| book.save_clean(window, cx));
    });
    cx.on_action(|_: &ExportAsIpynb, cx| {
        with_active_notebook(cx, |book, window, cx| {
            book.export_as(ExportFormat::Ipynb, window, cx)
        });
    });
    cx.on_action(|_: &ExportAsPy, cx| {
        with_active_notebook(cx, |book, window, cx| {
            book.export_as(ExportFormat::Py, window, cx)
        });
    });
    cx.on_action(|_: &ExportAsMd, cx| {
        with_active_notebook(cx, |book, window, cx| {
            book.export_as(ExportFormat::Md, window, cx)
        });
    });
    cx.on_action(|_: &ExportAsHtml, cx| {
        with_active_notebook(cx, |book, window, cx| {
            book.export_as(ExportFormat::Html, window, cx)
        });
    });
    cx.on_action(|_: &OpenCommandPalette, cx| {
        with_active_notebook(cx, |book, window, cx| {
            book.open_palette(command_palette::PaletteMode::Commands, window, cx)
        });
    });
    cx.on_action(|_: &OpenQuickOpen, cx| {
        with_active_notebook(cx, |book, window, cx| {
            book.open_palette(command_palette::PaletteMode::QuickOpen, window, cx)
        });
    });
    cx.on_action(|_: &OpenFind, cx| {
        with_active_notebook(cx, |book, window, cx| book.open_find_bar(false, window, cx));
    });
    cx.on_action(|_: &OpenFindReplace, cx| {
        with_active_notebook(cx, |book, window, cx| book.open_find_bar(true, window, cx));
    });
    cx.on_action(|_: &FindNext, cx| {
        with_active_notebook(cx, |book, window, cx| book.find_next(window, cx));
    });
    cx.on_action(|_: &FindPrevious, cx| {
        with_active_notebook(cx, |book, window, cx| book.find_prev(window, cx));
    });
    cx.on_action(|_: &SplitCellAtCursor, cx| {
        with_active_notebook(cx, |book, window, cx| book.split_active_cell(window, cx));
    });
    cx.on_action(|_: &MergeCellBelow, cx| {
        with_active_notebook(cx, |book, window, cx| {
            book.merge_active_cell_below(window, cx)
        });
    });
    cx.on_action(|_: &ToggleOutline, cx| {
        with_active_notebook(cx, |book, window, cx| book.show_outline(window, cx));
    });
    cx.on_action(|_: &OpenProject, cx| {
        with_active_notebook(cx, |book, window, cx| book.pick_project(window, cx));
    });
    cx.on_action(|_: &ShowProjectAgents, cx| {
        with_active_notebook(cx, |book, window, cx| book.show_project_picker(window, cx));
    });
    cx.on_action(|_: &ToggleRightPane, cx| {
        with_active_notebook(cx, |book, window, cx| book.toggle_pane(window, cx));
    });
    cx.on_action(|_: &ShowSessionDetails, cx| {
        with_active_notebook(cx, |book, window, cx| book.session_details(window, cx));
    });
    cx.on_action(|_: &RunAllCells, cx| {
        with_active_notebook(cx, |book, window, cx| {
            book.run_range(turbobook::protocol::RunScope::All, None, window, cx)
        });
    });
    cx.on_action(|_: &RestartKernel, cx| {
        with_active_notebook(cx, |book, window, cx| book.restart_kernel(None, window, cx));
    });
    cx.on_action(|_: &RestartAndRunAll, cx| {
        with_active_notebook(cx, |book, window, cx| book.restart_and_run_all(window, cx));
    });
    cx.on_action(|_: &ClearAllOutputs, cx| {
        with_active_notebook(cx, |book, window, cx| book.clear_outputs(None, window, cx));
    });
    cx.on_action(|_: &SwitchInterpreter, cx| {
        with_active_notebook(cx, |book, window, cx| book.switch_interpreter(window, cx));
    });
    cx.on_action(|_: &OpenFromDrive, cx| {
        with_active_notebook(cx, |book, window, cx| {
            book.open_drive_modal(false, window, cx)
        });
    });
    cx.on_action(|_: &OpenColabUrl, cx| {
        with_active_notebook(cx, |book, window, cx| {
            book.open_drive_modal(true, window, cx)
        });
    });
    cx.on_action(|_: &PushToDrive, cx| {
        with_active_notebook(cx, |book, window, cx| {
            book.push_notebook_to_drive(window, cx)
        });
    });
    cx.on_action(|_: &SyncWithDrive, cx| {
        with_active_notebook(cx, |book, window, cx| {
            book.sync_notebook_with_drive(false, false, window, cx)
        });
    });
    cx.on_action(|_: &ConnectColabDefault, cx| {
        with_active_notebook(cx, |book, window, cx| {
            book.connect_colab_default(window, cx)
        });
    });
    cx.on_action(|_: &SwitchLocalPython, cx| {
        with_active_notebook(cx, |book, window, cx| {
            book.switch_backend(
                turbobook::colab::KernelTarget::Local { python: None },
                window,
                cx,
            )
        });
    });
    cx.on_action(|_: &OpenColabSettings, cx| cx.defer(appearance::open_colab_settings));
    cx.on_action(|_: &MountColabDrive, cx| {
        with_active_notebook(cx, |book, window, cx| {
            book.insert_mount_drive_cell(window, cx)
        });
    });
    cx.on_action(|_: &UploadToColab, cx| {
        with_active_notebook(cx, |book, window, cx| book.upload_file_to_colab(window, cx));
    });
    cx.on_action(|_: &DownloadFromColab, cx| {
        with_active_notebook(cx, |book, window, cx| {
            book.open_colab_download_modal(window, cx)
        });
    });
    cx.on_action(|_: &AskActiveAgent, cx| {
        with_active_notebook(cx, |book, window, cx| book.ask_active_agent(window, cx));
    });
    cx.on_action(|_: &Quit, cx| request_quit(cx));
    cx.on_action(|action: &OpenRecent, cx| {
        open_recent_notebook(&action.0, cx);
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
        if cx.try_global::<Quitting>().is_some_and(|q| q.0) && cx.windows().is_empty() {
            cx.quit();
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
    if cx
        .try_global::<Documents>()
        .is_some_and(|docs| !docs.pending_recent_replacements.is_empty())
    {
        retry_pending_recent_migrations(cx);
    }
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
    let export = Menu::new("Export As").items([
        MenuItem::action("Jupyter (.ipynb)…", ExportAsIpynb),
        MenuItem::action("Python (.py)…", ExportAsPy),
        MenuItem::action("Markdown (.md)…", ExportAsMd),
        MenuItem::action("HTML (.html)…", ExportAsHtml),
    ]);
    cx.set_menus([
        Menu::new("Turbobook").items([
            MenuItem::action("About Turbobook", About),
            MenuItem::separator(),
            MenuItem::action("Settings…", OpenSettings),
            MenuItem::separator(),
            MenuItem::action("Hide Turbobook", Hide),
            MenuItem::action("Hide Others", HideOthers),
            MenuItem::action("Show All", ShowAll),
            MenuItem::separator(),
            MenuItem::action("Quit Turbobook", Quit),
        ]),
        Menu::new("File").items([
            MenuItem::action("New Tab", NewTab),
            MenuItem::action("New Window", NewNotebook),
            MenuItem::action("New Cell", NewCell),
            MenuItem::separator(),
            MenuItem::action("Open Notebook…", OpenNotebook),
            MenuItem::action("Open from Google Drive…", OpenFromDrive),
            MenuItem::action("Open Colab URL…", OpenColabUrl),
            MenuItem::submenu(recent),
            MenuItem::action("Open Project Folder…", OpenProject),
            MenuItem::separator(),
            MenuItem::action("Save", SaveNotebook),
            MenuItem::action("Save As…", SaveNotebookAs),
            MenuItem::action("Save Clean", SaveNotebookClean),
            MenuItem::action("Push to Google Drive…", PushToDrive),
            MenuItem::action("Sync with Google Drive", SyncWithDrive),
            MenuItem::submenu(export),
            MenuItem::separator(),
            MenuItem::action("Close Tab", CloseNotebook),
            MenuItem::action("Close Window", CloseWindow),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", Undo, OsAction::Undo),
            MenuItem::os_action("Redo", Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", Cut, OsAction::Cut),
            MenuItem::os_action("Copy", Copy, OsAction::Copy),
            MenuItem::os_action("Paste", Paste, OsAction::Paste),
            MenuItem::os_action("Select All", SelectAll, OsAction::SelectAll),
            MenuItem::separator(),
            MenuItem::action("Find…", OpenFind),
            MenuItem::action("Find and Replace…", OpenFindReplace),
            MenuItem::action("Find Next", FindNext),
            MenuItem::action("Find Previous", FindPrevious),
        ]),
        Menu::new("Kernel").items({
            #[allow(unused_mut)]
            let mut items = vec![
                MenuItem::action("Run All Cells", RunAllCells),
                MenuItem::action("Restart Kernel", RestartKernel),
                MenuItem::action("Restart & Run All", RestartAndRunAll),
                MenuItem::action("Clear All Outputs", ClearAllOutputs),
                MenuItem::separator(),
                MenuItem::action("Connect Google Colab", ConnectColabDefault),
                MenuItem::action("Switch to Local Python", SwitchLocalPython),
                MenuItem::action("Mount Google Drive Cell", MountColabDrive),
                MenuItem::action("Upload File to Colab…", UploadToColab),
                MenuItem::action("Download from Colab…", DownloadFromColab),
                MenuItem::action("Colab Settings…", OpenColabSettings),
            ];
            #[cfg(not(feature = "mac-app-store"))]
            {
                items.push(MenuItem::separator());
                items.push(MenuItem::action("Switch Interpreter…", SwitchInterpreter));
            }
            items
        }),
        Menu::new("View").items([
            MenuItem::action("Command Palette…", OpenCommandPalette),
            MenuItem::action("Quick Open…", OpenQuickOpen),
            MenuItem::separator(),
            MenuItem::action("Toggle Project Navigator", ShowProjectAgents),
            MenuItem::action("Toggle Outline", ToggleOutline),
            MenuItem::action("Toggle Turbobook Agent & Activity", ToggleRightPane),
            MenuItem::separator(),
            MenuItem::action("Zoom In", ZoomIn),
            MenuItem::action("Zoom Out", ZoomOut),
            MenuItem::action("Actual Size", ResetZoom),
            MenuItem::separator(),
            MenuItem::action("Python Session Details…", ShowSessionDetails),
            MenuItem::action("Toggle Full Screen", ToggleFullScreen),
        ]),
        // AppKit maintains its window list in the menu registered with this name.
        Menu::new("Window").items([
            MenuItem::action("Minimize", MinimizeWindow),
            MenuItem::action("Zoom", ZoomWindow),
            MenuItem::separator(),
            MenuItem::action("Show Previous Tab", PreviousTab),
            MenuItem::action("Show Next Tab", NextTab),
        ]),
        Menu::new("Help").items([
            MenuItem::action(
                "Turbobook on GitHub",
                OpenUrl("https://github.com/fntune/turbobook"),
            ),
            MenuItem::action(
                "Report an Issue…",
                OpenUrl("https://github.com/fntune/turbobook/issues/new"),
            ),
        ]),
    ]);
}

fn run() -> anyhow::Result<()> {
    if turbobook::client::serve_if_requested()? {
        return Ok(());
    }
    let path = std::env::args_os().nth(1).map(PathBuf::from);
    let app = gpui_kit::application().with_assets(gpui_kit::assets::AllAssets);
    let (open_requests, requests) = async_channel::unbounded();
    app.on_open_urls(move |urls| {
        for path in urls.iter().filter_map(|url| notebook_url(url)) {
            let _ = open_requests.try_send(path);
        }
    });
    app.on_reopen(|cx| {
        if cx.windows().is_empty() {
            open(None, cx);
        } else {
            cx.activate(true);
        }
    });
    app.run(move |cx| {
        gpui_kit::init(cx);
        if let Err(error) = preferences::init(cx) {
            eprintln!("Turbobook settings: {error:#}");
        }
        bookmarks::init(cx);
        if let Err(error) = workspace_state::init(cx) {
            eprintln!("Turbobook workspace state: {error:#}");
        }
        appearance::init(cx);
        cx.set_quit_mode(QuitMode::Default);
        menu(cx);
        #[cfg(target_os = "macos")]
        {
            let app = cx.to_async();
            gpui_macos::MacPlatform::on_should_terminate(move || {
                app.update(|cx| {
                    if cx.windows().is_empty() {
                        return true;
                    }
                    cx.set_global(Quitting(true));
                    close_all_windows(cx);
                    false
                })
            });
        }
        cx.spawn(async move |cx| {
            cx.update(|cx| {
                let mut launch_paths = Vec::new();
                if let Some(path) = path {
                    launch_paths.push(path);
                }
                // AppKit can deliver document URLs before the launch callback.
                while let Ok(path) = requests.try_recv() {
                    launch_paths.push(path);
                }
                if cx.windows().is_empty() {
                    open_restored_with_paths(launch_paths, cx);
                } else {
                    for path in launch_paths {
                        open_explicit_notebook(path, cx);
                    }
                }
            });
            while let Ok(path) = requests.recv().await {
                cx.update(|cx| open_explicit_notebook(path, cx));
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
    fn reopen_parent_after_its_tab_closed_in_a_branch_window(cx: &mut gpui_kit::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let _state = StateDirGuard::new(&dir.path().join("state"));
        let parent = dir.path().join("parent.tb");
        let branch = dir.path().join("branch.tb");
        for file in [&parent, &branch] {
            std::fs::write(file, b"{}").unwrap();
        }
        let parent = parent.canonicalize().unwrap();
        let branch = branch.canonicalize().unwrap();
        let handle = cx.update(|cx| {
            gpui_kit::init(cx);
            preferences::load(dir.path().join("prefs.json"), cx).unwrap();
            appearance::init(cx);
            menu(cx);
            let handle = appearance::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Workspace::new_offline(Some(parent.clone()), window, cx))
            })
            .unwrap();
            cx.global_mut::<Documents>()
                .windows
                .push((handle, Some(parent.clone())));
            handle
        });
        cx.update_window(handle, |root, window, cx| {
            let root = root.downcast::<gpui_kit::base::Root>().unwrap();
            let workspace = root
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            workspace.update(cx, |ws, cx| {
                let original = ws.active_notebook();
                ws.open_path_in_tab(branch.clone(), None, window, cx);
                ws.finish_tab_closed(&original, window, cx);
                assert_eq!(ws.tab_count(), 1);
            });
        })
        .unwrap();
        for _ in 0..2 {
            cx.update(|cx| open_notebook(parent.clone(), cx));
            cx.run_until_parked();
            cx.update(|cx| {
                let workspace = workspace_in_window(handle, cx).unwrap();
                let ws = workspace.read(cx);
                assert_eq!(ws.tab_count(), 2);
                assert_eq!(ws.active_notebook().read(cx).path.as_ref(), Some(&parent));
                assert!(ws.find_notebook_by_path(&branch, cx).is_some());
            });
        }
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
                ..Default::default()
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
        assert_eq!(
            notebook_url("file:///tmp/demo.ipynb"),
            Some(PathBuf::from("/tmp/demo.ipynb")),
        );
        assert_eq!(
            notebook_url("file://localhost/tmp/EXPERIMENT.IPYNB"),
            Some(PathBuf::from("/tmp/EXPERIMENT.IPYNB")),
        );
        assert_eq!(notebook_url("file://remote/tmp/example.tb"), None);
        assert_eq!(notebook_url("https://example.org/example.tb"), None);
        assert_eq!(notebook_url("file:///tmp/example.txt"), None);
    }

    #[gpui_kit::test]
    fn close_all_windows_closes_unfocused_root_notebook_and_settings_windows(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let _state = StateDirGuard::new(&dir.path().join("state"));
        let prefs_path = dir.path().join("settings.json");
        cx.update(|cx| {
            gpui_kit::init(cx);
            preferences::load(prefs_path, cx).unwrap();
            appearance::init(cx);
            menu(cx);
            appearance::open_window(WindowOptions::default(), cx, |_, cx| {
                cx.new(|cx| Notebook::unconnected(None, cx))
            })
            .unwrap();
            appearance::open_settings(cx);
            assert_eq!(cx.windows().len(), 2);
            // Neither window has a focused child element; Quit/Cmd+Q must still close both.
            close_all_windows(cx);
        });
        cx.run_until_parked();
        assert!(cx.update(|cx| cx.windows().is_empty()));
    }

    #[gpui_kit::test]
    fn cmd_q_and_cmd_b_work_from_window_keyboard_dispatch(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::test::TestWindowExt as _;

        let dir = tempfile::tempdir().unwrap();
        let _state = StateDirGuard::new(&dir.path().join("state"));
        let prefs_path = dir.path().join("settings.json");
        let handle = cx.update(|cx| {
            gpui_kit::init(cx);
            preferences::load(prefs_path, cx).unwrap();
            appearance::init(cx);
            menu(cx);
            appearance::open_window(WindowOptions::default(), cx, |_, cx| {
                cx.new(|cx| Notebook::unconnected(None, cx))
            })
            .unwrap()
        });
        // Toggle left navigator with Cmd+B even when no child inside Notebook was clicked.
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.press("cmd-b", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |root, _, cx| {
            let root = root.downcast::<gpui_kit::base::Root>().unwrap();
            let book = root.read(cx).view().clone().downcast::<Notebook>().unwrap();
            assert!(book.read(cx).project_picker_open());
        })
        .unwrap();

        // Cmd+, opens Settings; pressing Cmd+, again inside Settings reuses it instead of duplicating.
        cx.update_window(handle, |_, window, cx| {
            window.press("cmd-,", cx);
        })
        .unwrap();
        cx.run_until_parked();
        let settings_handle = cx.update(|cx| {
            assert_eq!(cx.windows().len(), 2);
            cx.windows()
                .into_iter()
                .find(|window| *window != handle)
                .unwrap()
        });
        cx.update_window(settings_handle, |_, window, cx| {
            window.render_frame(cx);
            window.press("cmd-,", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows().len()), 2);

        // Cmd+W closes Settings without closing the notebook window.
        cx.update_window(settings_handle, |_, window, cx| {
            window.press("cmd-w", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);

        // Cmd+Q closes the window and triggers quit cleanly.
        cx.update_window(handle, |_, window, cx| {
            window.press("cmd-q", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(cx.update(|cx| cx.windows().is_empty()));
    }

    #[gpui_kit::test]
    fn zoom_actions_adjust_and_reset_font_size(cx: &mut gpui_kit::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let prefs_path = dir.path().join("settings.json");
        cx.update(|cx| {
            gpui_kit::init(cx);
            preferences::load(prefs_path, cx).unwrap();
            appearance::init(cx);
            assert_eq!(
                preferences::FontSize::current(cx).points(),
                preferences::DEFAULT_FONT_SIZE
            );
            adjust_font_size(Some(1), cx);
            assert_eq!(
                preferences::FontSize::current(cx).points(),
                preferences::DEFAULT_FONT_SIZE + 1
            );
            adjust_font_size(Some(-2), cx);
            assert_eq!(
                preferences::FontSize::current(cx).points(),
                preferences::DEFAULT_FONT_SIZE - 1
            );
            adjust_font_size(None, cx);
            assert_eq!(
                preferences::FontSize::current(cx).points(),
                preferences::DEFAULT_FONT_SIZE
            );
        });
    }

    #[gpui_kit::test]
    fn workspace_tabs_projects_and_sidebar_toggle_positions(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::test::TestWindowExt as _;

        let dir = tempfile::tempdir().unwrap();
        let _state = StateDirGuard::new(&dir.path().join("state"));
        let prefs_path = dir.path().join("settings.json");
        let proj_a = dir.path().join("project_a");
        let proj_b = dir.path().join("project_b");
        std::fs::create_dir_all(&proj_a).unwrap();
        std::fs::create_dir_all(&proj_b).unwrap();
        let alpha = proj_a.join("alpha.tb");
        let beta = proj_a.join("beta.tb");
        let gamma = proj_b.join("gamma.tb");
        std::fs::write(&alpha, b"").unwrap();
        std::fs::write(&beta, b"").unwrap();
        std::fs::write(&gamma, b"").unwrap();

        let handle = cx.update(|cx| {
            gpui_kit::init(cx);
            preferences::load(prefs_path, cx).unwrap();
            appearance::init(cx);
            menu(cx);
            appearance::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(0.), px(0.)),
                        size(px(1200.), px(760.)),
                    ))),
                    ..WindowOptions::default()
                },
                cx,
                |window, cx| cx.new(|cx| Workspace::new_offline(None, window, cx)),
            )
            .unwrap()
        });

        // Verify left sidebar toggle is on the LEFT, right sidebar toggle is on the RIGHT,
        // and the tab sits cleanly between them.
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let left = window.find("project-picker-toggle").bounds();
            let right = window.find("toggle-sidebar").bounds();
            let new_tab = window.find("new-tab").bounds();
            assert!(
                left.origin.x < px(140.),
                "expected left sidebar toggle on left, got {:?}",
                left.origin.x
            );
            assert!(
                right.origin.x > px(1100.),
                "expected right sidebar toggle on right, got {:?}",
                right.origin.x
            );
            assert!(
                new_tab.origin.x > left.right() && new_tab.right() < right.origin.x,
                "expected tab strip between sidebar toggles: left={left:?}, new_tab={new_tab:?}, right={right:?}"
            );
        })
        .unwrap();

        // Add Project A & open a second tab with Cmd+T; add Project B and verify per-project tab scoping.
        cx.update_window(handle, |root, window, cx| {
            let root = root.downcast::<gpui_kit::base::Root>().unwrap();
            let ws = root
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            ws.update(cx, |ws, cx| {
                ws.add_project_folder(proj_a.clone(), window, cx);
                ws.open_path_in_tab(
                    beta.clone(),
                    Some(proj_a.canonicalize().unwrap()),
                    window,
                    cx,
                );
            });
            assert_eq!(ws.read(cx).visible_tabs(cx).len(), 2);
            ws.update(cx, |ws, cx| {
                ws.add_project_folder(proj_b.clone(), window, cx);
            });
            // Project B has its own tab (gamma.tb).
            let b_tabs = ws.read(cx).visible_tabs(cx);
            assert_eq!(b_tabs.len(), 1);
            assert_eq!(b_tabs[0].title, "gamma.tb");

            // Switch back to Project A and see its 2 tabs restored.
            ws.update(cx, |ws, cx| {
                ws.select_project(Some(proj_a.canonicalize().unwrap()), window, cx);
            });
            assert_eq!(ws.read(cx).visible_tabs(cx).len(), 2);
        })
        .unwrap();

        // Cmd+T adds a 3rd tab in Project A; Cmd+W closes one tab without closing the window.
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.press("cmd-t", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |root, _, cx| {
            let root = root.downcast::<gpui_kit::base::Root>().unwrap();
            let ws = root
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            assert_eq!(ws.read(cx).visible_tabs(cx).len(), 3);
            assert_eq!(ws.read(cx).tab_count(), 4);
        })
        .unwrap();

        cx.update_window(handle, |_, window, cx| {
            window.press("cmd-w", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
        cx.update_window(handle, |root, _, cx| {
            let root = root.downcast::<gpui_kit::base::Root>().unwrap();
            let ws = root
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            assert_eq!(ws.read(cx).tab_count(), 3);
        })
        .unwrap();

        // Cmd+Q closes all tabs and the window cleanly.
        cx.update_window(handle, |_, window, cx| {
            window.press("cmd-q", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(cx.update(|cx| cx.windows().is_empty()));
    }

    #[gpui_kit::test]
    fn projects_discover_ipynb_and_support_rename_duplicate_delete(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let _state = StateDirGuard::new(&dir.path().join("state"));
        let prefs_path = dir.path().join("settings.json");
        let proj = dir.path().join("ml_proj");
        std::fs::create_dir_all(&proj).unwrap();
        let tb = proj.join("train.tb");
        let ipynb = proj.join("eval.ipynb");
        std::fs::write(&tb, b"{}").unwrap();
        std::fs::write(&ipynb, b"{\"nbformat\":4,\"cells\":[]}").unwrap();

        let handle = cx.update(|cx| {
            gpui_kit::init(cx);
            preferences::load(prefs_path, cx).unwrap();
            appearance::init(cx);
            menu(cx);
            appearance::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(0.), px(0.)),
                        size(px(1200.), px(760.)),
                    ))),
                    ..WindowOptions::default()
                },
                cx,
                |window, cx| cx.new(|cx| Workspace::new_offline(None, window, cx)),
            )
            .unwrap()
        });

        cx.update_window(handle, |root, window, cx| {
            let root = root.downcast::<gpui_kit::base::Root>().unwrap();
            let ws = root
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            let proj_canon = proj.canonicalize().unwrap();
            let discovered = ws.update(cx, |ws, cx| {
                ws.add_project_folder(proj.clone(), window, cx);
                ws.project_notebooks(&proj_canon)
            });
            assert_eq!(discovered.len(), 2);
            assert!(
                discovered
                    .iter()
                    .any(|p| p.file_name().unwrap() == "train.tb")
            );
            assert!(
                discovered
                    .iter()
                    .any(|p| p.file_name().unwrap() == "eval.ipynb")
            );

            // Duplicate eval.ipynb -> eval copy.ipynb.
            let dup = ws.update(cx, |ws, cx| {
                ws.duplicate_notebook_file(
                    &proj_canon.join("eval.ipynb"),
                    Some(proj_canon.clone()),
                    window,
                    cx,
                )
                .unwrap()
            });
            assert!(dup.is_file());
            assert_eq!(dup.file_name().unwrap(), "eval copy.ipynb");

            // Rename eval copy.ipynb -> baseline (preserves .ipynb extension).
            let renamed = ws.update(cx, |ws, cx| {
                ws.rename_notebook_file(&dup, "baseline", window, cx)
                    .unwrap()
            });
            assert!(!dup.exists());
            assert!(renamed.is_file());
            assert_eq!(renamed.file_name().unwrap(), "baseline.ipynb");

            // Delete baseline.ipynb removes it from disk and updates workspace cleanly.
            ws.update(cx, |ws, cx| {
                ws.delete_notebook_file(&renamed, window, cx).unwrap()
            });
            assert!(!renamed.exists());
        })
        .unwrap();
    }

    #[cfg(not(all(target_os = "macos", feature = "mac-app-store")))]
    #[gpui_kit::test]
    fn explicit_open_selection_prioritizes_new_file_over_historical_relocation(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let _state = StateDirGuard::new(&dir.path().join("state"));
        let prefs_path = dir.path().join("settings.json");
        let old_dir = dir.path().join("old_dir");
        let new_dir = dir.path().join("new_dir");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&new_dir).unwrap();
        let relocated_file = new_dir.join("demo.tb");
        let new_file_at_old_path = old_dir.join("demo.tb");
        std::fs::write(&relocated_file, b"{}").unwrap();
        std::fs::write(&new_file_at_old_path, b"{}").unwrap();

        let handle = cx.update(|cx| {
            gpui_kit::init(cx);
            preferences::load(prefs_path, cx).unwrap();
            appearance::init(cx);
            menu(cx);
            let mut harness = bookmarks::TestBookmarkHarness::new();
            harness.register_bookmark(old_dir.clone(), new_dir.clone());
            // Trigger historical relocation old_dir -> new_dir.
            let (resolved, _) = harness.acquire_test(&old_dir.join("sibling.tb"));
            assert_eq!(resolved, new_dir.join("sibling.tb"));
            cx.set_global(harness);
            appearance::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(0.), px(0.)),
                        size(px(1200.), px(760.)),
                    ))),
                    ..WindowOptions::default()
                },
                cx,
                |window, cx| cx.new(|cx| Workspace::new_offline(None, window, cx)),
            )
            .unwrap()
        });

        // Explicit user selection of new_file_at_old_path MUST open old_dir/demo.tb,
        // NOT redirect to new_dir/demo.tb!
        cx.update(|cx| {
            open_explicit_notebook(new_file_at_old_path.clone(), cx);
        });
        cx.run_until_parked();

        cx.update_window(handle, |root, _, cx| {
            let root = root.downcast::<gpui_kit::base::Root>().unwrap();
            let ws = root
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            let opened_path = ws.read(cx).active_notebook().read(cx).path.clone();
            assert!(
                workspace::same_notebook_path(opened_path.as_deref(), &new_file_at_old_path),
                "expected explicit selection {new_file_at_old_path:?}, got {opened_path:?}"
            );
            assert!(
                !workspace::same_notebook_path(opened_path.as_deref(), &relocated_file),
                "explicit selection must not be redirected to historical relocation target"
            );
        })
        .unwrap();
    }

    #[cfg(not(all(target_os = "macos", feature = "mac-app-store")))]
    #[gpui_kit::test]
    fn open_recent_uses_persistable_path_and_never_persists_unbookmarked_migrated_path(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let _state = StateDirGuard::new(&root.join("state"));
        let prefs_path = root.join("settings.json");

        // Scenario A: single file renamed within an existing directory (`old_name.tb -> moved.tb`)
        // while bookmark renewal fails.
        let old_file = root.join("old_name.tb");
        let moved_file = root.join("moved.tb");
        std::fs::write(&moved_file, b"{}").unwrap();

        // Scenario B: directory renamed (`recent_old -> recent_new`) after `recent_old/dir_nb.tb`
        // was already recorded in Open Recent, while bookmark renewal fails.
        let old_dir = root.join("recent_old");
        let new_dir = root.join("recent_new");
        std::fs::create_dir_all(&old_dir).unwrap();
        let old_dir_file = old_dir.join("dir_nb.tb");
        std::fs::write(&old_dir_file, b"{}").unwrap();
        turbobook::client::record_recent(&old_dir_file).unwrap();
        std::fs::rename(&old_dir, &new_dir).unwrap();
        let moved_dir_file = new_dir.join("dir_nb.tb");

        let handle = cx.update(|cx| {
            gpui_kit::init(cx);
            preferences::load(prefs_path, cx).unwrap();
            appearance::init(cx);
            menu(cx);
            let mut harness = bookmarks::TestBookmarkHarness::new();
            harness.register_bookmark(old_file.clone(), moved_file.clone());
            harness.register_bookmark(old_dir.clone(), new_dir.clone());
            // Renewal fails so migrated paths live only in memory (`session_aliases`) with NO
            // persisted bookmark on disk; Open Recent must persist via `persistable_path`!
            harness.set_fail_all_renewals(true);
            cx.set_global(harness);
            appearance::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(0.), px(0.)),
                        size(px(1200.), px(760.)),
                    ))),
                    ..WindowOptions::default()
                },
                cx,
                |window, cx| cx.new(|cx| Workspace::new_offline(None, window, cx)),
            )
            .unwrap()
        });

        // 1. Opening moved file via OpenRecent opens `moved_file` in memory while persisting
        // `old_file` (NOT unbookmarked `moved_file`!) in Open Recent.
        cx.update(|cx| {
            let (resolved, guard) = bookmarks::acquire(&old_file, cx);
            assert_eq!(resolved, moved_file);
            open_notebook_then_inner(resolved, false, guard, None, cx);
        });
        cx.run_until_parked();

        let recent_after_file = turbobook::client::recent().unwrap();
        assert!(
            recent_after_file.contains(&old_file),
            "Open Recent must record persistable path {old_file:?}, got {recent_after_file:?}"
        );
        assert!(
            !recent_after_file.contains(&moved_file),
            "Open Recent must NEVER persist unbookmarked migrated path {moved_file:?}"
        );
        cx.update_window(handle, |root_view, _, cx| {
            let root_view = root_view.downcast::<gpui_kit::base::Root>().unwrap();
            let ws = root_view
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            let active_path = ws.read(cx).active_notebook().read(cx).path.clone();
            assert!(workspace::same_notebook_path(
                active_path.as_deref(),
                &moved_file
            ));
        })
        .unwrap();

        // 2. Opening file inside renamed directory via OpenRecent opens `moved_dir_file` while
        // keeping `old_dir_file` intact and NEVER persisting unbookmarked `moved_dir_file`!
        cx.update(|cx| {
            let (resolved, guard) = bookmarks::acquire(&old_dir_file, cx);
            assert_eq!(resolved, moved_dir_file);
            open_notebook_then_inner(resolved, false, guard, None, cx);
        });
        cx.run_until_parked();

        let recent_after_dir = turbobook::client::recent().unwrap();
        assert!(recent_after_dir.contains(&old_dir_file));
        assert!(
            !recent_after_dir.contains(&moved_dir_file),
            "Open Recent must NEVER persist unbookmarked renamed-dir path {moved_dir_file:?}"
        );

        // 3. Completely unbookmarked file is skipped cleanly.
        let unbookmarked_other = root.join("orphan.tb");
        std::fs::write(&unbookmarked_other, b"{}").unwrap();
        cx.update(|cx| {
            record_recent_notebook(&unbookmarked_other, cx);
        });
        let recent_final = turbobook::client::recent().unwrap();
        assert!(!recent_final.contains(&unbookmarked_other));
    }

    #[cfg(not(all(target_os = "macos", feature = "mac-app-store")))]
    #[gpui_kit::test]
    fn cold_launch_preserves_moved_store_tab_when_replacement_file_exists_at_old_path(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let _state = StateDirGuard::new(&root.join("state"));
        let prefs_path = root.join("settings.json");

        let path_p = root.join("demo.tb");
        let path_q = root.join("moved.tb");
        std::fs::write(&path_p, b"{}").unwrap();
        std::fs::write(&path_q, b"{}").unwrap();

        // Scenario 1: P -> Q moved when renewal previously failed, saved WorkspaceState still
        // references P, a replacement notebook was created at P, and Finder cold-launches P
        // after writes work again!
        let handle = cx.update(|cx| {
            gpui_kit::init(cx);
            preferences::load(prefs_path.clone(), cx).unwrap();
            appearance::init(cx);
            menu(cx);
            let mut harness = bookmarks::TestBookmarkHarness::new();
            harness.register_bookmark(path_p.clone(), path_q.clone());
            cx.set_global(harness);
            cx.set_global(workspace_state::WorkspaceState {
                open_tabs: vec![workspace_state::SavedTab {
                    path: Some(path_p.clone()),
                    project: None,
                    remote: None,
                }],
                active_tab_path: Some(path_p.clone()),
                ..workspace_state::WorkspaceState::default()
            });
            open_restored_with_paths_mode(vec![path_p.clone()], true, cx).unwrap()
        });
        cx.run_until_parked();

        cx.update_window(handle, |root_view, _, cx| {
            let root_view = root_view.downcast::<gpui_kit::base::Root>().unwrap();
            let ws = root_view
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            let ws = ws.read(cx);
            assert_eq!(
                ws.tab_count(),
                2,
                "cold launch at replacement path P must restore moved tab Q AND open replacement tab P"
            );
            assert!(ws.find_notebook_by_path(&path_q, cx).is_some());
            assert!(ws.find_notebook_by_path(&path_p, cx).is_some());
            assert!(workspace::same_notebook_path(
                ws.active_notebook().read(cx).path.as_deref(),
                &path_p
            ));
            let harness = cx.global::<bookmarks::TestBookmarkHarness>();
            assert!(
                harness.has_persisted_bookmark(&path_q),
                "moved tab Q must have its own persisted bookmark"
            );
            assert!(
                harness.has_persisted_bookmark(&path_p),
                "replacement launch path P must have its own persisted bookmark"
            );
            assert_eq!(harness.active_scope_count(), 2);
            let snap = ws.snapshot_state(cx);
            assert_eq!(snap.open_tabs.len(), 2);
            assert_eq!(snap.open_tabs[0].path, Some(path_q.clone()));
            assert_eq!(snap.open_tabs[1].path, Some(path_p.clone()));
        })
        .unwrap();
        let recents = turbobook::client::recent().unwrap();
        assert!(recents.contains(&path_p));

        // Scenario 2: Bookmark persistence FAILS during cold launch -> BOTH Q and P still open,
        // reverse relocation Q -> P is retained, and once persistence recovers both persist together!
        let handle2 = cx.update(|cx| {
            let mut harness = bookmarks::TestBookmarkHarness::new();
            harness.register_bookmark(path_p.clone(), path_q.clone());
            harness.set_fail_persist(true);
            cx.set_global(harness);
            cx.set_global(workspace_state::WorkspaceState {
                open_tabs: vec![workspace_state::SavedTab {
                    path: Some(path_p.clone()),
                    project: None,
                    remote: None,
                }],
                active_tab_path: Some(path_p.clone()),
                ..workspace_state::WorkspaceState::default()
            });
            open_restored_with_paths_mode(vec![path_p.clone()], true, cx).unwrap()
        });
        cx.run_until_parked();

        cx.update_window(handle2, |root_view, _, cx| {
            let root_view = root_view.downcast::<gpui_kit::base::Root>().unwrap();
            let ws = root_view
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            let ws = ws.read(cx);
            assert_eq!(ws.tab_count(), 2);
            assert!(ws.find_notebook_by_path(&path_q, cx).is_some());
            assert!(ws.find_notebook_by_path(&path_p, cx).is_some());
            {
                let harness = cx.global::<bookmarks::TestBookmarkHarness>();
                assert_eq!(
                    harness.unpersisted_reverse_for(&path_q),
                    Some(path_p.as_path()),
                    "failed persistence on cold launch must retain reverse relocation Q -> P"
                );
            }
            cx.global_mut::<bookmarks::TestBookmarkHarness>()
                .set_fail_persist(false);
            bookmarks::record(&path_p, cx);
            let harness = cx.global::<bookmarks::TestBookmarkHarness>();
            assert!(harness.has_persisted_bookmark(&path_q));
            assert!(harness.has_persisted_bookmark(&path_p));
        })
        .unwrap();
    }

    #[cfg(not(all(target_os = "macos", feature = "mac-app-store")))]
    #[gpui_kit::test]
    fn store_save_as_records_local_notebook_in_open_recent_and_skips_remote_or_branch(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let _state = StateDirGuard::new(&root.join("state"));
        let prefs_path = root.join("settings.json");

        let saved_as = root.join("saved_as.tb");
        let saved_then = root.join("saved_then.tb");
        let unpersisted = root.join("unpersisted.tb");
        let remote_path = root.join("remote.tb");
        std::fs::write(&saved_as, b"{}").unwrap();
        std::fs::write(&saved_then, b"{}").unwrap();
        std::fs::write(&unpersisted, b"{}").unwrap();
        std::fs::write(&remote_path, b"{}").unwrap();

        let window = cx.update(|cx| {
            gpui_kit::init(cx);
            preferences::load(prefs_path, cx).unwrap();
            appearance::init(cx);
            menu(cx);
            cx.set_global(bookmarks::TestBookmarkHarness::new());
            cx.open_window(WindowOptions::default(), |_, cx| {
                cx.new(|cx| Notebook::unconnected(None, cx))
            })
            .unwrap()
        });

        // 1. Local Save As (`Notebook::saved`): records Store bookmark, writes Open Recent, and
        // refreshes the Open Recent menu!
        window
            .update(cx, |book, w, cx| {
                book.saved(
                    Ok(turbobook::protocol::Reply::Saved {
                        revision: 1,
                        path: saved_as.clone(),
                        drafts: Vec::new(),
                    }),
                    None,
                    w,
                    cx,
                );
                assert!(bookmarks::has_persisted_bookmark(&saved_as, cx));
                assert!(cx.global::<Documents>().recent.contains(&saved_as));
            })
            .unwrap();
        assert!(turbobook::client::recent().unwrap().contains(&saved_as));

        // 2. Shared helper used by `save_then`: also records bookmark + Open Recent + refreshes menu.
        window
            .update(cx, |book, _, cx| {
                book.record_saved_notebook_bookmark_and_recent(&saved_then, cx);
                assert!(bookmarks::has_persisted_bookmark(&saved_then, cx));
                assert!(cx.global::<Documents>().recent.contains(&saved_then));
            })
            .unwrap();
        assert!(turbobook::client::recent().unwrap().contains(&saved_then));

        // 3. When Store bookmark persistence fails, Save As MUST NOT write unbookmarked path to Open Recent.
        window
            .update(cx, |book, w, cx| {
                cx.global_mut::<bookmarks::TestBookmarkHarness>()
                    .set_fail_persist(true);
                book.saved(
                    Ok(turbobook::protocol::Reply::Saved {
                        revision: 2,
                        path: unpersisted.clone(),
                        drafts: Vec::new(),
                    }),
                    None,
                    w,
                    cx,
                );
                cx.global_mut::<bookmarks::TestBookmarkHarness>()
                    .set_fail_persist(false);
            })
            .unwrap();
        assert!(!turbobook::client::recent().unwrap().contains(&unpersisted));

        // 4. Remote save MUST NOT record remote path in local Open Recent or local bookmarks!
        window
            .update(cx, |book, w, cx| {
                book.remote = Some(workspace_state::RemoteTab {
                    connection: turbobook::hosting::SshConnection {
                        destination: "gpu.example".into(),
                        executable: PathBuf::from("turbobook"),
                    },
                    session: Some("remote-sess".into()),
                });
                book.saved(
                    Ok(turbobook::protocol::Reply::Saved {
                        revision: 3,
                        path: remote_path.clone(),
                        drafts: Vec::new(),
                    }),
                    None,
                    w,
                    cx,
                );
                assert!(!bookmarks::has_persisted_bookmark(&remote_path, cx));
                book.remote = None;
            })
            .unwrap();
        assert!(!turbobook::client::recent().unwrap().contains(&remote_path));

        // 5. Branch save MUST NOT pollute Open Recent with a private branch notebook path!
        let branch_path = root.join("branch.tb");
        std::fs::write(&branch_path, b"{}").unwrap();
        window
            .update(cx, |book, w, cx| {
                book.set_attached_branch_for_test(Some(turbobook::branches::BranchInfo {
                    id: "branch-1".into(),
                    name: "exp-1".into(),
                    parent: Some("main".into()),
                    checkpoint: None,
                    inherited: 0,
                    path: Some(branch_path.clone()),
                    session: Some("branch-sess".into()),
                    available: true,
                    last_run: None,
                    compute: "local".into(),
                }));
                book.saved(
                    Ok(turbobook::protocol::Reply::Saved {
                        revision: 4,
                        path: branch_path.clone(),
                        drafts: Vec::new(),
                    }),
                    None,
                    w,
                    cx,
                );
                book.set_attached_branch_for_test(None);
            })
            .unwrap();
        assert!(!turbobook::client::recent().unwrap().contains(&branch_path));
    }

    #[gpui_kit::test]
    fn store_relaunch_rename_swap_with_recent_only_b_preserves_bookmarks_and_open_recent(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let _state = StateDirGuard::new(&root.join("state"));
        let prefs_path = root.join("settings.json");

        // Initial state before quit: A.tb is open in workspace, B.tb is ONLY in Open Recent!
        let path_a = root.join("A.tb");
        let path_b = root.join("B.tb");
        let path_c = root.join("C.tb");
        std::fs::write(&path_a, b"{\"cells\":[],\"meta\":\"A\"}").unwrap();
        std::fs::write(&path_b, b"{\"cells\":[],\"meta\":\"B\"}").unwrap();
        turbobook::client::record_recent(&path_b).unwrap();

        // Quit app, rename B -> C and A -> B on disk!
        std::fs::rename(&path_b, &path_c).unwrap();
        std::fs::rename(&path_a, &path_b).unwrap();
        assert_eq!(
            std::fs::read(&path_b).unwrap(),
            b"{\"cells\":[],\"meta\":\"A\"}"
        );
        assert_eq!(
            std::fs::read(&path_c).unwrap(),
            b"{\"cells\":[],\"meta\":\"B\"}"
        );

        // Relaunch Store app: saved WorkspaceState has ONLY A.tb; Open Recent has ONLY B.tb;
        // persisted bookmark table maps A.tb -> B.tb and B.tb -> C.tb!
        let handle = cx.update(|cx| {
            gpui_kit::init(cx);
            preferences::load(prefs_path.clone(), cx).unwrap();
            appearance::init(cx);
            menu(cx);
            let mut harness = bookmarks::TestBookmarkHarness::new();
            harness.register_bookmark(path_a.clone(), path_b.clone());
            harness.register_bookmark(path_b.clone(), path_c.clone());
            cx.set_global(harness);
            cx.set_global(workspace_state::WorkspaceState {
                open_tabs: vec![workspace_state::SavedTab {
                    path: Some(path_a.clone()),
                    project: None,
                    remote: None,
                }],
                active_tab_path: Some(path_a.clone()),
                ..workspace_state::WorkspaceState::default()
            });
            open_restored_with_paths_mode(Vec::new(), true, cx).unwrap()
        });
        cx.run_until_parked();

        // 1. Open tab A resolved to B.tb (former A), bookmark table atomically holds BOTH B.tb and
        //    C.tb (neither clobbered!), and Open Recent was updated to C.tb (former B)!
        cx.update_window(handle, |root_view, _, cx| {
            let root_view = root_view.downcast::<gpui_kit::base::Root>().unwrap();
            let ws = root_view
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            let ws = ws.read(cx);
            assert_eq!(ws.tab_count(), 1);
            assert!(
                workspace::same_notebook_path(
                    ws.active_notebook().read(cx).path.as_deref(),
                    &path_b
                ),
                "open tab A must resolve to B.tb"
            );
            let harness = cx.global::<bookmarks::TestBookmarkHarness>();
            assert_eq!(harness.persisted_entries().get(&path_b), Some(&path_b));
            assert_eq!(harness.persisted_entries().get(&path_c), Some(&path_c));
            assert!(!harness.persisted_entries().contains_key(&path_a));
            assert_eq!(
                harness.active_scope_count(),
                1,
                "unopened recent-only notebook must not hold an active security scope"
            );
            assert_eq!(
                cx.global::<Documents>().recent,
                vec![path_c.clone()],
                "Open Recent menu list must update B -> C before B's key is reused"
            );
        })
        .unwrap();
        assert_eq!(
            turbobook::client::recent().unwrap(),
            vec![path_c.clone()],
            "stored native-recent.json must update B -> C"
        );

        // 2. Clicking the Open Recent entry opens former B (at C.tb), NOT former A (at B.tb)!
        cx.update(|cx| {
            let recent_entry = cx.global::<Documents>().recent[0].clone();
            open_recent_notebook(&recent_entry, cx);
        });
        cx.run_until_parked();

        cx.update_window(handle, |root_view, _, cx| {
            let root_view = root_view.downcast::<gpui_kit::base::Root>().unwrap();
            let ws = root_view
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            let ws = ws.read(cx);
            assert_eq!(ws.tab_count(), 2);
            let opened_recent = ws.active_notebook().read(cx).path.clone().unwrap();
            assert!(
                workspace::same_notebook_path(Some(&opened_recent), &path_c),
                "Open Recent must open former B at C.tb, got {opened_recent:?}"
            );
            assert_eq!(
                std::fs::read(&opened_recent).unwrap(),
                b"{\"cells\":[],\"meta\":\"B\"}"
            );
            assert!(ws.find_notebook_by_path(&path_b, cx).is_some());
        })
        .unwrap();

        // 3. Unresolved destination bookmark at B.tb: relaunch MUST preserve B.tb's persisted
        //    bookmark untouched and keep A's persistable path at A.tb!
        drop(_state);
        let _state2 = StateDirGuard::new(&root.join("state2"));
        turbobook::client::record_recent(&path_b).unwrap();
        let handle2 = cx.update(|cx| {
            menu(cx);
            let mut harness = bookmarks::TestBookmarkHarness::new();
            harness.register_bookmark(path_a.clone(), path_b.clone());
            harness.register_bookmark(path_b.clone(), path_c.clone());
            harness.mark_unresolved(path_b.clone());
            cx.set_global(harness);
            cx.set_global(workspace_state::WorkspaceState {
                open_tabs: vec![workspace_state::SavedTab {
                    path: Some(path_a.clone()),
                    project: None,
                    remote: None,
                }],
                active_tab_path: Some(path_a.clone()),
                ..workspace_state::WorkspaceState::default()
            });
            open_restored_with_paths_mode(Vec::new(), true, cx).unwrap()
        });
        cx.run_until_parked();

        cx.update_window(handle2, |root_view, _, cx| {
            let root_view = root_view.downcast::<gpui_kit::base::Root>().unwrap();
            let ws = root_view
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            let harness = cx.global::<bookmarks::TestBookmarkHarness>();
            assert_eq!(
                harness.persisted_entries().get(&path_b),
                Some(&path_c),
                "unresolved destination B's bookmark MUST NOT be overwritten by A -> B"
            );
            assert_eq!(harness.persisted_entries().get(&path_a), Some(&path_b));
            assert_eq!(
                ws.read(cx).snapshot_state(cx).open_tabs[0].path,
                Some(path_a)
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn store_unresolved_recent_bookmark_stays_distinct_from_live_alias_and_survives_ordinary_save(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let _state = StateDirGuard::new(&root.join("state"));
        let prefs_path = root.join("settings.json");
        let store_path = root.join("bookmarks.json");

        // Setup: A moved to B, original B moved to C, and B's bookmark is temporarily unresolvable!
        let path_a = root.join("A.tb");
        let path_b = root.join("B.tb");
        let path_c = root.join("C.tb");
        std::fs::write(&path_a, b"{\"cells\":[],\"meta\":\"A\"}").unwrap();
        std::fs::write(&path_b, b"{\"cells\":[],\"meta\":\"B\"}").unwrap();
        turbobook::client::record_recent(&path_b).unwrap();
        std::fs::rename(&path_b, &path_c).unwrap();
        std::fs::rename(&path_a, &path_b).unwrap();

        let handle = cx.update(|cx| {
            gpui_kit::init(cx);
            preferences::load(prefs_path.clone(), cx).unwrap();
            appearance::init(cx);
            menu(cx);
            let mut harness = bookmarks::TestBookmarkHarness::with_storage_path(store_path.clone());
            harness.register_bookmark(path_a.clone(), path_b.clone());
            harness.register_bookmark(path_b.clone(), path_c.clone());
            harness.write_initial_storage();
            harness.mark_unresolved(path_b.clone());
            cx.set_global(harness);
            cx.set_global(workspace_state::WorkspaceState {
                open_tabs: vec![workspace_state::SavedTab {
                    path: Some(path_a.clone()),
                    project: None,
                    remote: None,
                }],
                active_tab_path: Some(path_a.clone()),
                ..workspace_state::WorkspaceState::default()
            });
            open_restored_with_paths_mode(Vec::new(), true, cx).unwrap()
        });
        cx.run_until_parked();

        // 1. Open Recent for unresolved B MUST report B unavailable and MUST NOT open/focus A!
        cx.update(|cx| {
            cx.global_mut::<Documents>().last_file_error = None;
            open_recent_notebook(&path_b, cx);
        });
        cx.run_until_parked();
        cx.update_window(handle, |root_view, _, cx| {
            let root_view = root_view.downcast::<gpui_kit::base::Root>().unwrap();
            let ws = root_view
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            assert_eq!(
                ws.read(cx).tab_count(),
                1,
                "Open Recent for unresolved B must NOT open A"
            );
            let err = cx.global::<Documents>().last_file_error.as_deref();
            assert!(
                err.is_some_and(|m| m.contains("B.tb") && m.contains("unavailable")),
                "Open Recent for unresolved B must report B unavailable, got {err:?}"
            );
        })
        .unwrap();

        // 2. Ordinary Save of A (currently open at B) MUST NOT overwrite B's persisted bookmark!
        cx.update_window(handle, |root_view, w, cx| {
            let root_view = root_view.downcast::<gpui_kit::base::Root>().unwrap();
            let ws = root_view
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            let book = ws.read(cx).active_notebook();
            book.update(cx, |book, cx| {
                book.saved(
                    Ok(turbobook::protocol::Reply::Saved {
                        revision: 2,
                        path: path_b.clone(),
                        drafts: Vec::new(),
                    }),
                    None,
                    w,
                    cx,
                );
            });
            let harness = cx.global::<bookmarks::TestBookmarkHarness>();
            assert_eq!(
                harness.persisted_entries().get(&path_b),
                Some(&path_c),
                "ordinary Save of A at B MUST NOT overwrite B's unresolved persisted bookmark"
            );
            assert_eq!(harness.persisted_entries().get(&path_a), Some(&path_b));
            assert_eq!(
                harness.persistable_path(&path_b),
                path_a,
                "A's persistable path must remain A while B is pinned"
            );
        })
        .unwrap();

        // Verify disk `bookmarks.json` STILL preserves `B -> C` untouched!
        let disk_after_save = bookmarks::TestBookmarkHarness::from_storage_path(store_path.clone());
        assert_eq!(
            disk_after_save.persisted_entries().get(&path_b),
            Some(&path_c)
        );
        assert_eq!(
            disk_after_save.persisted_entries().get(&path_a),
            Some(&path_b)
        );

        // 3. Simulated relaunch once B becomes resolvable again -> B resolves cleanly to C!
        let handle_relaunch = cx.update(|cx| {
            menu(cx);
            let reloaded = bookmarks::TestBookmarkHarness::from_storage_path(store_path.clone());
            cx.set_global(reloaded);
            cx.set_global(workspace_state::WorkspaceState {
                open_tabs: vec![workspace_state::SavedTab {
                    path: Some(path_a.clone()),
                    project: None,
                    remote: None,
                }],
                active_tab_path: Some(path_a.clone()),
                ..workspace_state::WorkspaceState::default()
            });
            open_restored_with_paths_mode(Vec::new(), true, cx).unwrap()
        });
        cx.run_until_parked();

        cx.update_window(handle_relaunch, |root_view, _, cx| {
            let root_view = root_view.downcast::<gpui_kit::base::Root>().unwrap();
            let ws = root_view
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            let ws = ws.read(cx);
            assert!(workspace::same_notebook_path(
                ws.active_notebook().read(cx).path.as_deref(),
                &path_b
            ));
            assert!(
                cx.global::<Documents>().recent.contains(&path_c),
                "once B becomes resolvable again on relaunch, B must resolve to C"
            );
            let harness = cx.global::<bookmarks::TestBookmarkHarness>();
            assert_eq!(harness.persisted_entries().get(&path_c), Some(&path_c));
            assert_eq!(harness.persisted_entries().get(&path_b), Some(&path_b));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn store_two_phase_recent_migration_defers_bookmark_key_reuse_while_recent_lock_held(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state_dir = root.join("state");
        let _state = StateDirGuard::new(&state_dir);
        let prefs_path = root.join("settings.json");
        let store_path = root.join("bookmarks.json");

        // Setup: A open in Workspace, B in native-recent.json; on disk B -> C and A -> B!
        let path_a = root.join("A.tb");
        let path_b = root.join("B.tb");
        let path_c = root.join("C.tb");
        std::fs::write(&path_a, b"{\"cells\":[],\"meta\":\"A\"}").unwrap();
        std::fs::write(&path_b, b"{\"cells\":[],\"meta\":\"B\"}").unwrap();
        turbobook::client::record_recent(&path_b).unwrap();
        std::fs::rename(&path_b, &path_c).unwrap();
        std::fs::rename(&path_a, &path_b).unwrap();

        // Hold an exclusive flock on `native-recent.lock` during restore!
        let recent_lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(state_dir.join("native-recent.lock"))
            .unwrap();
        recent_lock.lock().unwrap();

        // 1. Restore while `native-recent.lock` is held:
        //    Phase 1 persists C -> C, MUST NOT overwrite B -> C with A, and keeps A -> B intact!
        let handle = cx.update(|cx| {
            gpui_kit::init(cx);
            preferences::load(prefs_path.clone(), cx).unwrap();
            appearance::init(cx);
            menu(cx);
            let mut harness = bookmarks::TestBookmarkHarness::with_storage_path(store_path.clone());
            harness.register_bookmark(path_a.clone(), path_b.clone());
            harness.register_bookmark(path_b.clone(), path_c.clone());
            harness.write_initial_storage();
            cx.set_global(harness);
            cx.set_global(workspace_state::WorkspaceState {
                open_tabs: vec![workspace_state::SavedTab {
                    path: Some(path_a.clone()),
                    project: None,
                    remote: None,
                }],
                active_tab_path: Some(path_a.clone()),
                ..workspace_state::WorkspaceState::default()
            });
            open_restored_with_paths_mode(Vec::new(), true, cx).unwrap()
        });
        cx.run_until_parked();

        cx.update_window(handle, |root_view, w, cx| {
            let root_view = root_view.downcast::<gpui_kit::base::Root>().unwrap();
            let ws = root_view
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            assert!(workspace::same_notebook_path(
                ws.read(cx).active_notebook().read(cx).path.as_deref(),
                &path_b
            ));
            let harness = cx.global::<bookmarks::TestBookmarkHarness>();
            assert_eq!(
                harness.persisted_entries().get(&path_b),
                Some(&path_c),
                "Phase 1 MUST NOT overwrite persisted bookmark B -> C while native-recent.json is un-migrated"
            );
            assert_eq!(harness.persisted_entries().get(&path_a), Some(&path_b));
            assert_eq!(harness.persisted_entries().get(&path_c), Some(&path_c));
            assert_eq!(harness.persistable_path(&path_b), path_a);

            // Ordinary Save of A at B while native-recent.lock is held MUST ALSO preserve B -> C!
            let book = ws.read(cx).active_notebook();
            book.update(cx, |book, cx| {
                book.saved(
                    Ok(turbobook::protocol::Reply::Saved {
                        revision: 2,
                        path: path_b.clone(),
                        drafts: Vec::new(),
                    }),
                    None,
                    w,
                    cx,
                );
            });
            let harness = cx.global::<bookmarks::TestBookmarkHarness>();
            assert_eq!(
                harness.persisted_entries().get(&path_b),
                Some(&path_c),
                "ordinary Save of A while native-recent.json migration is deferred must keep B -> C intact"
            );
        })
        .unwrap();

        // Disk bookmark file & stale `native-recent.json` reflect Phase 1 only!
        let disk_phase1 = bookmarks::TestBookmarkHarness::from_storage_path(store_path.clone());
        assert_eq!(disk_phase1.persisted_entries().get(&path_b), Some(&path_c));
        assert_eq!(disk_phase1.persisted_entries().get(&path_a), Some(&path_b));
        assert_eq!(disk_phase1.persisted_entries().get(&path_c), Some(&path_c));
        assert_eq!(
            turbobook::client::recent().unwrap(),
            vec![path_b.clone()],
            "native-recent.json must remain untouched while native-recent.lock is held"
        );

        // 2. Simulated crash & relaunch with stale `native-recent.json` (`[B]`) while lock is STILL
        //    held: recent entry B MUST still resolve to C (NOT A)!
        let handle_crash_relaunch = cx.update(|cx| {
            menu(cx);
            let reloaded = bookmarks::TestBookmarkHarness::from_storage_path(store_path.clone());
            cx.set_global(reloaded);
            cx.set_global(workspace_state::WorkspaceState {
                open_tabs: vec![workspace_state::SavedTab {
                    path: Some(path_a.clone()),
                    project: None,
                    remote: None,
                }],
                active_tab_path: Some(path_a.clone()),
                ..workspace_state::WorkspaceState::default()
            });
            open_restored_with_paths_mode(Vec::new(), true, cx).unwrap()
        });
        cx.run_until_parked();

        cx.update(|cx| {
            open_recent_notebook(&path_b, cx);
        });
        cx.run_until_parked();
        cx.update_window(handle_crash_relaunch, |root_view, _, cx| {
            let root_view = root_view.downcast::<gpui_kit::base::Root>().unwrap();
            let ws = root_view
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            let ws = ws.read(cx);
            assert_eq!(ws.tab_count(), 2);
            let opened = ws.active_notebook().read(cx).path.clone().unwrap();
            assert!(
                workspace::same_notebook_path(Some(&opened), &path_c),
                "relaunch with stale native-recent.json must resolve recent B to C (not A), got {opened:?}"
            );
            assert_eq!(
                std::fs::read(&opened).unwrap(),
                b"{\"cells\":[],\"meta\":\"B\"}"
            );
        })
        .unwrap();

        // 3. Release `native-recent.lock` -> Phase 2 completes cleanly (both in-session retry AND
        //    fresh relaunch from Phase-1 disk snapshot)!
        let phase1_snapshot_bytes = std::fs::read(&store_path).unwrap();
        drop(recent_lock);

        // 3a. In-session retry completes native-recent.json rewrite + Phase 2 commit!
        cx.update(|cx| {
            assert!(
                retry_pending_recent_migrations(cx),
                "releasing native-recent.lock must allow pending recent migration + Phase 2 commit"
            );
            let harness = cx.global::<bookmarks::TestBookmarkHarness>();
            assert_eq!(harness.persisted_entries().get(&path_b), Some(&path_b));
            assert_eq!(harness.persisted_entries().get(&path_c), Some(&path_c));
            assert!(!harness.persisted_entries().contains_key(&path_a));
            assert_eq!(harness.persistable_path(&path_b), path_b);
        });
        assert_eq!(turbobook::client::recent().unwrap(), vec![path_c.clone()]);
        let disk_after_retry =
            bookmarks::TestBookmarkHarness::from_storage_path(store_path.clone());
        assert_eq!(
            disk_after_retry.persisted_entries().get(&path_b),
            Some(&path_b)
        );
        assert_eq!(
            disk_after_retry.persisted_entries().get(&path_c),
            Some(&path_c)
        );
        assert!(!disk_after_retry.persisted_entries().contains_key(&path_a));

        // 3b. Fresh relaunch starting from the Phase-1 disk snapshot + stale native-recent.json
        //     with lock now free also converges cleanly to `{ B -> B, C -> C }` + `[C]`!
        std::fs::write(&store_path, &phase1_snapshot_bytes).unwrap();
        std::fs::remove_file(state_dir.join("native-recent.json")).unwrap();
        turbobook::client::record_recent(&path_b).unwrap();
        let handle_final = cx.update(|cx| {
            menu(cx);
            let reloaded = bookmarks::TestBookmarkHarness::from_storage_path(store_path.clone());
            cx.set_global(reloaded);
            cx.set_global(workspace_state::WorkspaceState {
                open_tabs: vec![workspace_state::SavedTab {
                    path: Some(path_a.clone()),
                    project: None,
                    remote: None,
                }],
                active_tab_path: Some(path_a.clone()),
                ..workspace_state::WorkspaceState::default()
            });
            open_restored_with_paths_mode(Vec::new(), true, cx).unwrap()
        });
        cx.run_until_parked();

        cx.update_window(handle_final, |_, _, cx| {
            let harness = cx.global::<bookmarks::TestBookmarkHarness>();
            assert_eq!(harness.persisted_entries().get(&path_b), Some(&path_b));
            assert_eq!(harness.persisted_entries().get(&path_c), Some(&path_c));
            assert!(!harness.persisted_entries().contains_key(&path_a));
        })
        .unwrap();
        assert_eq!(turbobook::client::recent().unwrap(), vec![path_c]);
    }
}
