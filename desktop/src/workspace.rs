use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail, ensure};
use gpui_kit::{
    App, AppContext as _, Context, Entity, Global, IntoElement, ParentElement as _, Render,
    Styled as _, Subscription, Window, div,
};

use crate::{
    appearance::{ChromeState, NavigatorTab, PaneTab},
    bookmarks::ScopeGuard,
    notebook::Notebook,
    preferences::{Preferences, project_for_notebook},
    workspace_state::{RemoteTab, SavedTab, WorkspaceState, clamp_left_width, clamp_right_width},
};

const SCAN_TTL: Duration = Duration::from_secs(4);
const MAX_PROJECT_NOTEBOOKS: usize = 64;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ProjectScanOutcome {
    Ready(Vec<PathBuf>),
    AccessDenied(String),
    Unavailable(String),
}

#[derive(Clone, Debug)]
pub(crate) struct TabInfo {
    pub id: u64,
    pub path: Option<PathBuf>,
    pub title: String,
    pub dirty: bool,
    pub running: bool,
    pub active: bool,
}

pub(crate) struct LaunchPath {
    pub path: PathBuf,
    pub scope: Option<ScopeGuard>,
    pub explicit: bool,
    pub deferred_cold_launch: bool,
}

impl LaunchPath {
    pub(crate) fn cold_launch(path: PathBuf) -> Self {
        Self {
            path,
            scope: None,
            explicit: false,
            deferred_cold_launch: true,
        }
    }
}

#[derive(Default)]
pub(crate) struct ColdLaunchOutcome {
    pub opened_launch_paths: Vec<PathBuf>,
    pub errors: Vec<String>,
}

struct TabEntry {
    id: u64,
    notebook: Entity<Notebook>,
    path: Option<PathBuf>,
    project: Option<PathBuf>,
    _file_scope: Option<ScopeGuard>,
    _project_scope: Option<ScopeGuard>,
    _observer: Subscription,
}

struct CachedScan {
    at: Instant,
    outcome: ProjectScanOutcome,
}

/// Shared app-wide mapping of persisted `Preferences::project_folders` identities to their
/// live resolved folder roots while bookmark migration has not yet persisted cleanly.
/// Kept separate from each window's own `project_scopes` security-scoped access handles.
#[derive(Default)]
struct SharedResolvedProjectFolders(HashMap<PathBuf, PathBuf>);

impl Global for SharedResolvedProjectFolders {}

fn resolved_project_folder(pref_root: &Path, cx: &App) -> Option<PathBuf> {
    cx.try_global::<SharedResolvedProjectFolders>()
        .and_then(|shared| shared.0.get(pref_root).cloned())
}

fn live_project_folder_for_pref_key(pref_root: &Path, cx: &App) -> PathBuf {
    resolved_project_folder(pref_root, cx).unwrap_or_else(|| crate::bookmarks::remap(pref_root, cx))
}

fn with_shared_resolved_projects<R>(
    cx: &mut App,
    f: impl FnOnce(&mut HashMap<PathBuf, PathBuf>) -> R,
) -> R {
    if !cx.has_global::<SharedResolvedProjectFolders>() {
        cx.set_global(SharedResolvedProjectFolders::default());
    }
    f(&mut cx.global_mut::<SharedResolvedProjectFolders>().0)
}

fn live_preference_project_roots(cx: &App) -> Vec<PathBuf> {
    let shared = cx.try_global::<SharedResolvedProjectFolders>();
    Preferences::current(cx)
        .project_folders
        .into_iter()
        .map(|folder| {
            shared
                .and_then(|map| map.0.get(&folder).cloned())
                .unwrap_or(folder)
        })
        .collect()
}

struct ResolvedRestoreBatch {
    tab_path_query_ix: Vec<Option<usize>>,
    tab_project_query_ix: Vec<Option<usize>>,
    active_project_query_ix: Option<usize>,
    active_tab_query_ix: Option<usize>,
    collapsed_query_start: usize,
    project_folders_query_start: usize,
    recent_paths_query_start: usize,
    results: Vec<Option<crate::bookmarks::ResolvedSavedPath>>,
}

impl ResolvedRestoreBatch {
    fn take(&mut self, index: usize, label: &str) -> crate::bookmarks::ResolvedSavedPath {
        self.results[index]
            .take()
            .unwrap_or_else(|| panic!("batch result for {label}"))
    }
}

struct MigratedProjectFolders {
    scopes: HashMap<PathBuf, ScopeGuard>,
    live_roots: Vec<PathBuf>,
    any_migrated: bool,
}

struct RestoreTabOptions {
    chrome: ChromeState,
    offline: bool,
    workspace_weak: gpui_kit::WeakEntity<Workspace>,
}

pub(crate) struct Workspace {
    tabs: Vec<TabEntry>,
    active: usize,
    active_project: Option<PathBuf>,
    last_tab_by_project: HashMap<Option<PathBuf>, u64>,
    collapsed_projects: HashSet<PathBuf>,
    project_scopes: HashMap<PathBuf, ScopeGuard>,
    scan_cache: HashMap<PathBuf, CachedScan>,
    next_id: u64,
    closing_window: bool,
    #[cfg(test)]
    offline: bool,
}

impl Workspace {
    #[cfg(test)]
    pub(crate) fn new_offline(
        path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let launch = path.map(|path| LaunchPath {
            path,
            scope: None,
            explicit: false,
            deferred_cold_launch: false,
        });
        let mut this = Self::build(launch, true, window, cx);
        this.offline = true;
        this
    }

    #[cfg(test)]
    pub(crate) fn new_restored_offline_with_launch_paths(
        state: WorkspaceState,
        launch_paths: Vec<LaunchPath>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (mut this, _) = Self::build_restored(state, launch_paths, true, window, cx);
        this.offline = true;
        this
    }

    #[cfg(test)]
    pub(crate) fn new_restored_offline_with_cold_launch(
        state: WorkspaceState,
        launch_paths: Vec<LaunchPath>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Self, ColdLaunchOutcome) {
        let (mut this, outcome) = Self::build_restored(state, launch_paths, true, window, cx);
        this.offline = true;
        (this, outcome)
    }

    #[cfg(test)]
    pub(crate) fn new_restored_offline_with_paths(
        state: WorkspaceState,
        launch_paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let launch = launch_paths
            .into_iter()
            .map(|path| LaunchPath {
                path,
                scope: None,
                explicit: false,
                deferred_cold_launch: false,
            })
            .collect();
        Self::new_restored_offline_with_launch_paths(state, launch, window, cx)
    }

    #[cfg(test)]
    pub(crate) fn new_restored_offline(
        state: WorkspaceState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_restored_offline_with_paths(state, Vec::new(), window, cx)
    }

    pub(crate) fn new_with_launch(
        launch: Option<LaunchPath>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::build(launch, false, window, cx)
    }

    pub(crate) fn new_restored_with_cold_launch(
        state: WorkspaceState,
        launch_paths: Vec<LaunchPath>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Self, ColdLaunchOutcome) {
        Self::build_restored(state, launch_paths, false, window, cx)
    }

    fn build(
        launch: Option<LaunchPath>,
        offline: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            weak.update(cx, |this, cx| this.ask_close_window(window, cx))
                .unwrap_or(true)
        });
        let explicit = launch.as_ref().is_some_and(|l| l.explicit);
        let (path, file_scope) = match launch {
            // Preserve pre-acquired scope and explicitly selected path without running a
            // second historical relocation lookup.
            Some(l) if l.explicit || l.scope.is_some() => (Some(l.path), l.scope),
            Some(l) => {
                let (resolved, guard) = crate::bookmarks::acquire(&l.path, cx);
                (Some(resolved), guard)
            }
            None => (None, None),
        };
        let project = path.as_deref().and_then(|p| resolve_project(p, None, cx));
        let mut project_scope = None;
        let project = project.map(|root| {
            let (resolved, guard) = if explicit {
                crate::bookmarks::acquire_explicit(&root, cx)
            } else {
                crate::bookmarks::acquire(&root, cx)
            };
            project_scope = guard;
            resolved
        });
        let chrome = if !offline && WorkspaceState::has_persistence(cx) {
            let saved = WorkspaceState::current(cx);
            ChromeState {
                navigator_open: saved.left_sidebar_open,
                navigator_tab: NavigatorTab::default(),
                pane_open: saved.right_sidebar_open,
                pane_tab: PaneTab::default(),
                left_width: clamp_left_width(saved.left_sidebar_width),
                right_width: clamp_right_width(saved.right_sidebar_width),
            }
        } else {
            ChromeState::default()
        };
        let notebook = Self::create_tab_notebook(
            path.clone(),
            project.clone(),
            chrome,
            offline,
            cx.entity().downgrade(),
            window,
            cx,
        );
        let observer = cx.observe(&notebook, |this, _, cx| {
            this.sync_active_metadata(cx);
            cx.notify();
        });
        let mut last_tab_by_project = HashMap::new();
        last_tab_by_project.insert(project.clone(), 1);
        let collapsed_projects = if offline {
            HashSet::new()
        } else {
            WorkspaceState::current(cx)
                .collapsed_projects
                .into_iter()
                .collect()
        };
        let mut this = Self {
            tabs: vec![TabEntry {
                id: 1,
                notebook,
                path,
                project: project.clone(),
                _file_scope: file_scope,
                _project_scope: project_scope,
                _observer: observer,
            }],
            active: 0,
            active_project: project,
            last_tab_by_project,
            collapsed_projects,
            project_scopes: HashMap::new(),
            scan_cache: HashMap::new(),
            next_id: 2,
            closing_window: false,
            #[cfg(test)]
            offline,
        };
        this.ensure_project_bookmarks(cx);
        this.update_window_title(window, cx);
        this
    }

    fn build_restored(
        state: WorkspaceState,
        launch_paths: Vec<LaunchPath>,
        offline: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Self, ColdLaunchOutcome) {
        let state = state.normalized();
        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            weak.update(cx, |this, cx| this.ask_close_window(window, cx))
                .unwrap_or(true)
        });
        let chrome = ChromeState {
            navigator_open: state.left_sidebar_open,
            navigator_tab: NavigatorTab::default(),
            pane_open: state.right_sidebar_open,
            pane_tab: PaneTab::default(),
            left_width: state.left_sidebar_width,
            right_width: state.right_sidebar_width,
        };
        let saved_project_folders = Preferences::current(cx).project_folders;
        let saved_recent_paths = crate::saved_recent_notebooks(cx);

        // Enforce strict 4-phase Store restore ordering:
        // 1. Resolve all saved paths against ONE immutable bookmark snapshot.
        // 2. Migrate `native-recent.json` under lock, then commit Phase-2 vacated keys.
        // 3. Migrate remembered project folders & retain live scopes/roots.
        // 4. Restore saved tabs, collapsed/active state, and explicit cold-launch paths.
        let mut batch =
            Self::resolve_restore_batch(&state, &saved_project_folders, &saved_recent_paths, cx);
        Self::migrate_saved_recent_notebooks(&mut batch, &saved_recent_paths, cx);
        let migrated_projects =
            Self::migrate_saved_project_folders(&mut batch, &saved_project_folders, cx);
        let (mut this, outcome, any_migrated, had_launch_paths, retained_saved_scopes) =
            Self::restore_tabs_and_launches(
                state,
                batch,
                migrated_projects,
                launch_paths,
                RestoreTabOptions {
                    chrome,
                    offline,
                    workspace_weak: cx.entity().downgrade(),
                },
                window,
                cx,
            );
        let projects_migrated = this.ensure_project_bookmarks(cx);
        drop(retained_saved_scopes);
        if (had_launch_paths || any_migrated || projects_migrated) && !offline {
            this.persist_state(cx);
        }
        this.update_window_title(window, cx);
        (this, outcome)
    }

    /// Phase 1: Resolve all saved workspace tabs, projects, active/collapsed state,
    /// remembered project folders, and Open Recent paths against ONE immutable bookmark
    /// snapshot before committing any renewals or recording explicit cold-launch paths.
    fn resolve_restore_batch(
        state: &WorkspaceState,
        saved_project_folders: &[PathBuf],
        saved_recent_paths: &[PathBuf],
        cx: &mut App,
    ) -> ResolvedRestoreBatch {
        let mut batch_queries = Vec::new();
        let mut tab_path_query_ix: Vec<Option<usize>> = Vec::with_capacity(state.open_tabs.len());
        let mut tab_project_query_ix: Vec<Option<usize>> =
            Vec::with_capacity(state.open_tabs.len());
        for saved in &state.open_tabs {
            if saved.remote.is_some() {
                tab_path_query_ix.push(None);
                tab_project_query_ix.push(None);
                continue;
            }
            let path_ix = saved.path.as_ref().map(|raw_path| {
                let ix = batch_queries.len();
                batch_queries.push(crate::bookmarks::SavedBatchQuery {
                    path: raw_path.clone(),
                    acquire_scope: true,
                    defer_key_reuse: false,
                });
                ix
            });
            let proj_ix = saved.project.as_ref().map(|dir| {
                let ix = batch_queries.len();
                batch_queries.push(crate::bookmarks::SavedBatchQuery {
                    path: dir.clone(),
                    acquire_scope: true,
                    defer_key_reuse: false,
                });
                ix
            });
            tab_path_query_ix.push(path_ix);
            tab_project_query_ix.push(proj_ix);
        }
        let active_project_query_ix = state.active_project.as_ref().map(|dir| {
            let ix = batch_queries.len();
            batch_queries.push(crate::bookmarks::SavedBatchQuery {
                path: dir.clone(),
                acquire_scope: true,
                defer_key_reuse: false,
            });
            ix
        });
        let active_tab_query_ix = state
            .active_tab_path
            .as_ref()
            .filter(|_| state.active_remote.is_none())
            .map(|target| {
                let ix = batch_queries.len();
                batch_queries.push(crate::bookmarks::SavedBatchQuery {
                    path: target.clone(),
                    acquire_scope: false,
                    defer_key_reuse: false,
                });
                ix
            });
        let collapsed_query_start = batch_queries.len();
        for dir in &state.collapsed_projects {
            batch_queries.push(crate::bookmarks::SavedBatchQuery {
                path: dir.clone(),
                acquire_scope: true,
                defer_key_reuse: false,
            });
        }
        let project_folders_query_start = batch_queries.len();
        for raw_root in saved_project_folders {
            batch_queries.push(crate::bookmarks::SavedBatchQuery {
                path: raw_root.clone(),
                acquire_scope: true,
                defer_key_reuse: false,
            });
        }
        let recent_paths_query_start = batch_queries.len();
        for raw_recent in saved_recent_paths {
            batch_queries.push(crate::bookmarks::SavedBatchQuery {
                path: raw_recent.clone(),
                acquire_scope: false,
                defer_key_reuse: true,
            });
        }
        let results = crate::bookmarks::resolve_saved_batch(&batch_queries, cx)
            .into_iter()
            .map(Some)
            .collect();
        ResolvedRestoreBatch {
            tab_path_query_ix,
            tab_project_query_ix,
            active_project_query_ix,
            active_tab_query_ix,
            collapsed_query_start,
            project_folders_query_start,
            recent_paths_query_start,
            results,
        }
    }

    /// Phase 2: Durably rewrite `native-recent.json` under `native-recent.lock` BEFORE
    /// running bookmark Phase-2 (`finalize_vacated_bookmark_keys`) to commit deferred key reuses.
    fn migrate_saved_recent_notebooks(
        batch: &mut ResolvedRestoreBatch,
        saved_recent_paths: &[PathBuf],
        cx: &mut App,
    ) {
        let mut resolved_recent_pairs: Vec<(PathBuf, PathBuf)> =
            Vec::with_capacity(saved_recent_paths.len());
        for (offset, raw_recent) in saved_recent_paths.iter().enumerate() {
            let resolved_entry = batch.take(
                batch.recent_paths_query_start + offset,
                "saved recent notebook",
            );
            resolved_recent_pairs.push((raw_recent.clone(), resolved_entry.resolved));
        }
        let mut remaining_recent_paths = saved_recent_paths.to_vec();
        let mut remaining_pairs: Vec<(PathBuf, PathBuf)> = resolved_recent_pairs
            .into_iter()
            .filter(|(raw, live)| live != raw)
            .collect();
        let max_passes = remaining_pairs.len().max(1);
        for _ in 0..max_passes {
            let mut recent_replacements: Vec<(PathBuf, PathBuf)> = remaining_pairs
                .iter()
                .filter(|(_, live)| crate::bookmarks::has_persisted_bookmark(live, cx))
                .cloned()
                .collect();
            filter_unpinned_project_replacements(&remaining_recent_paths, &mut recent_replacements);
            let recent_overrides: Vec<(PathBuf, PathBuf)> = remaining_pairs
                .iter()
                .filter(|(raw, _)| !recent_replacements.iter().any(|(old, _)| old == raw))
                .cloned()
                .collect();
            if recent_replacements.is_empty() && recent_overrides.is_empty() {
                break;
            }
            let vacated =
                crate::replace_recent_notebooks(&recent_replacements, &recent_overrides, cx);
            if vacated.is_empty() {
                break;
            }
            let committed_phase2 = crate::bookmarks::finalize_vacated_bookmark_keys(&vacated, cx);
            for (old, new) in &recent_replacements {
                if vacated.contains(old) {
                    for slot in &mut remaining_recent_paths {
                        if slot == old {
                            *slot = new.clone();
                        }
                    }
                }
            }
            remaining_pairs.retain(|(raw, _)| !vacated.contains(raw));
            if !committed_phase2 || remaining_pairs.is_empty() {
                break;
            }
        }
    }

    /// Phase 3: Atomically migrate remembered project folders and retain acquired scopes +
    /// live resolved roots so tab restoration sees the updated folder roots.
    fn migrate_saved_project_folders(
        batch: &mut ResolvedRestoreBatch,
        saved_project_folders: &[PathBuf],
        cx: &mut App,
    ) -> MigratedProjectFolders {
        let mut scopes: HashMap<PathBuf, ScopeGuard> = HashMap::new();
        let mut unresolved_overrides: HashMap<PathBuf, PathBuf> = HashMap::new();
        let mut live_roots: Vec<PathBuf> = Vec::with_capacity(saved_project_folders.len());
        let mut resolved_pairs: Vec<(PathBuf, PathBuf)> =
            Vec::with_capacity(saved_project_folders.len());
        let mut replacements: Vec<(PathBuf, PathBuf)> = Vec::new();
        for (offset, raw_root) in saved_project_folders.iter().enumerate() {
            let resolved_entry = batch.take(
                batch.project_folders_query_start + offset,
                "saved project folder",
            );
            let resolved = resolved_entry.resolved;
            if !live_roots.iter().any(|existing| existing == &resolved) {
                live_roots.push(resolved.clone());
            }
            resolved_pairs.push((raw_root.clone(), resolved.clone()));
            if resolved != *raw_root {
                if crate::bookmarks::has_persisted_bookmark(&resolved, cx) {
                    replacements.push((raw_root.clone(), resolved.clone()));
                } else {
                    unresolved_overrides.insert(raw_root.clone(), resolved.clone());
                }
            }
            if let Some(guard) = resolved_entry.scope {
                scopes.insert(resolved, guard);
            }
        }
        filter_unpinned_project_replacements(saved_project_folders, &mut replacements);
        for (raw_root, live) in resolved_pairs {
            if live != raw_root && !replacements.iter().any(|(old, _)| old == &raw_root) {
                unresolved_overrides.insert(raw_root, live);
            }
        }
        let mut any_migrated = false;
        if !replacements.is_empty() {
            if let Err(error) = Preferences::current(cx).replace_projects(&replacements, cx) {
                eprintln!("Turbobook project bookmark migration: {error:#}");
                for (raw_root, resolved) in replacements {
                    unresolved_overrides.insert(raw_root, resolved);
                }
            } else {
                any_migrated = true;
            }
        }
        if !unresolved_overrides.is_empty() {
            with_shared_resolved_projects(cx, |shared| {
                for (pref_root, live_root) in unresolved_overrides {
                    shared.insert(pref_root, live_root);
                }
            });
        }
        MigratedProjectFolders {
            scopes,
            live_roots,
            any_migrated,
        }
    }

    /// Phase 4: Restore saved tabs, collapsed/active state, and explicit cold-launch paths
    /// after all saved bookmark migrations have completed.
    fn restore_tabs_and_launches(
        state: WorkspaceState,
        mut batch: ResolvedRestoreBatch,
        migrated_projects: MigratedProjectFolders,
        launch_paths: Vec<LaunchPath>,
        options: RestoreTabOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Self, ColdLaunchOutcome, bool, bool, Vec<ScopeGuard>) {
        let RestoreTabOptions {
            chrome,
            offline,
            workspace_weak,
        } = options;
        let mut tabs = Vec::new();
        let mut seen_paths: Vec<PathBuf> = Vec::new();
        let mut next_id = 1_u64;
        let mut last_tab_by_project = HashMap::new();
        let mut any_migrated = migrated_projects.any_migrated;
        let mut outcome = ColdLaunchOutcome::default();
        let initial_project_scopes = migrated_projects.scopes;
        let initial_live_project_roots = migrated_projects.live_roots;

        for (tab_ix, saved) in state.open_tabs.iter().enumerate() {
            if let Some(remote) = &saved.remote {
                let id = next_id;
                next_id += 1;
                let notebook = Self::create_remote_notebook(
                    saved.path.clone(),
                    remote.clone(),
                    chrome,
                    offline,
                    workspace_weak.clone(),
                    window,
                    cx,
                );
                let observer = cx.observe(&notebook, |this, _, cx| {
                    this.sync_active_metadata(cx);
                    cx.notify();
                });
                last_tab_by_project.insert(None, id);
                tabs.push(TabEntry {
                    id,
                    notebook,
                    path: None,
                    project: None,
                    _file_scope: None,
                    _project_scope: None,
                    _observer: observer,
                });
                continue;
            }
            let (Some(raw_path), Some(path_ix)) =
                (saved.path.as_ref(), batch.tab_path_query_ix[tab_ix])
            else {
                continue;
            };
            let resolved_file = batch.take(path_ix, "saved tab path");
            let (path, file_scope) = (resolved_file.resolved, resolved_file.scope);
            if path != *raw_path && crate::bookmarks::has_persisted_bookmark(&path, cx) {
                any_migrated = true;
            }
            if !path.is_file() {
                continue;
            }
            if seen_paths
                .iter()
                .any(|existing| same_notebook_path(Some(existing.as_path()), &path))
            {
                continue;
            }
            seen_paths.push(path.clone());
            let mut project_scope = None;
            let explicit_project = saved
                .project
                .as_ref()
                .zip(batch.tab_project_query_ix[tab_ix])
                .and_then(|(dir, proj_ix)| {
                    let entry = batch.take(proj_ix, "saved tab project");
                    let (resolved, guard) = (entry.resolved, entry.scope);
                    if resolved != *dir && crate::bookmarks::has_persisted_bookmark(&resolved, cx) {
                        any_migrated = true;
                    }
                    if resolved.is_dir() {
                        project_scope = guard;
                        Some(resolved)
                    } else {
                        None
                    }
                });
            let project = resolve_project_with_roots(
                &path,
                explicit_project.as_deref(),
                &initial_live_project_roots,
                cx,
            )
            .or(explicit_project.clone());
            let project = project.map(|root| {
                if explicit_project.as_deref() == Some(root.as_path()) && project_scope.is_some() {
                    root
                } else if let Some(guard) = initial_project_scopes.get(&root).cloned() {
                    project_scope = Some(guard);
                    root
                } else {
                    let (resolved, guard) = crate::bookmarks::acquire(&root, cx);
                    if guard.is_some() {
                        project_scope = guard;
                    }
                    resolved
                }
            });
            let id = next_id;
            next_id += 1;
            let notebook = Self::create_tab_notebook(
                Some(path.clone()),
                project.clone(),
                chrome,
                offline,
                workspace_weak.clone(),
                window,
                cx,
            );
            let observer = cx.observe(&notebook, |this, _, cx| {
                this.sync_active_metadata(cx);
                cx.notify();
            });
            last_tab_by_project.insert(project.clone(), id);
            tabs.push(TabEntry {
                id,
                notebook,
                path: Some(path),
                project,
                _file_scope: file_scope,
                _project_scope: project_scope,
                _observer: observer,
            });
        }

        let resolved_state_active_project = state
            .active_project
            .as_ref()
            .zip(batch.active_project_query_ix)
            .and_then(|(dir, ix)| {
                let entry = batch.take(ix, "active_project");
                let (resolved, guard) = (entry.resolved, entry.scope);
                if resolved != *dir && crate::bookmarks::has_persisted_bookmark(&resolved, cx) {
                    any_migrated = true;
                }
                resolved.is_dir().then_some((resolved, guard))
            });

        let resolved_active_tab_path = state.active_tab_path.as_ref().map(|target| {
            if let Some(ix) = batch.active_tab_query_ix {
                let remapped = batch.take(ix, "active_tab_path").resolved;
                if remapped != *target && crate::bookmarks::has_persisted_bookmark(&remapped, cx) {
                    any_migrated = true;
                }
                remapped
            } else {
                target.clone()
            }
        });

        let mut retained_saved_scopes: Vec<ScopeGuard> = Vec::new();
        let collapsed_projects: HashSet<PathBuf> = state
            .collapsed_projects
            .into_iter()
            .enumerate()
            .map(|(offset, dir)| {
                let entry = batch.take(batch.collapsed_query_start + offset, "collapsed_projects");
                let (resolved, guard) = (entry.resolved, entry.scope);
                if resolved != dir && crate::bookmarks::has_persisted_bookmark(&resolved, cx) {
                    any_migrated = true;
                }
                if let Some(guard) = guard {
                    retained_saved_scopes.push(guard);
                }
                resolved
            })
            .filter(|dir| dir.is_dir())
            .collect();

        let mut requested_active: Option<usize> = None;
        let had_launch_paths = !launch_paths.is_empty();
        for launch in launch_paths {
            let (path, file_scope, explicit) = if launch.deferred_cold_launch {
                let raw = launch.path;
                let explicit = raw.exists();
                let (raw, guard) = if explicit {
                    crate::bookmarks::record(&raw, cx);
                    crate::bookmarks::acquire_explicit(&raw, cx)
                } else {
                    crate::bookmarks::acquire(&raw, cx)
                };
                match turbobook::absolute(&raw) {
                    Ok(abs) => {
                        let (abs, guard) = if explicit {
                            crate::bookmarks::record(&abs, cx);
                            if abs != raw || guard.is_none() {
                                let (resolved_abs, abs_guard) =
                                    crate::bookmarks::acquire_explicit(&abs, cx);
                                (resolved_abs, abs_guard.or(guard))
                            } else {
                                (abs, guard)
                            }
                        } else {
                            (abs, guard)
                        };
                        outcome.opened_launch_paths.push(abs.clone());
                        (abs, guard, explicit)
                    }
                    Err(error) => {
                        outcome.errors.push(crate::connection::explain(
                            turbobook::feedback::Action::Open,
                            &error,
                        ));
                        continue;
                    }
                }
            } else if launch.explicit || launch.scope.is_some() {
                (launch.path, launch.scope, launch.explicit)
            } else {
                let (resolved, guard) = crate::bookmarks::acquire(&launch.path, cx);
                (resolved, guard, false)
            };
            if let Some(existing_idx) = tabs.iter().position(|tab| {
                let book = tab.notebook.read(cx);
                book.remote.is_none() && same_notebook_path(book.path.as_deref(), &path)
            }) {
                if tabs[existing_idx]._file_scope.is_none() && file_scope.is_some() {
                    tabs[existing_idx]._file_scope = file_scope;
                }
                requested_active = Some(existing_idx);
                continue;
            }
            seen_paths.push(path.clone());
            let mut project_scope = None;
            let project = resolve_project_with_roots(&path, None, &initial_live_project_roots, cx)
                .map(|root| {
                    let (resolved, guard) = if explicit {
                        crate::bookmarks::acquire_explicit(&root, cx)
                    } else {
                        crate::bookmarks::acquire(&root, cx)
                    };
                    project_scope = guard;
                    resolved
                });
            let id = next_id;
            next_id += 1;
            let notebook = Self::create_tab_notebook(
                Some(path.clone()),
                project.clone(),
                chrome,
                offline,
                workspace_weak.clone(),
                window,
                cx,
            );
            let observer = cx.observe(&notebook, |this, _, cx| {
                this.sync_active_metadata(cx);
                cx.notify();
            });
            last_tab_by_project.insert(project.clone(), id);
            tabs.push(TabEntry {
                id,
                notebook,
                path: Some(path),
                project,
                _file_scope: file_scope,
                _project_scope: project_scope,
                _observer: observer,
            });
            requested_active = Some(tabs.len() - 1);
        }

        if tabs.is_empty() {
            let (fallback_project, fallback_project_scope) = match &resolved_state_active_project {
                Some((dir, guard)) => (Some(dir.clone()), guard.clone()),
                None => (None, None),
            };
            let id = next_id;
            next_id += 1;
            let notebook = Self::create_tab_notebook(
                None,
                fallback_project.clone(),
                chrome,
                offline,
                workspace_weak,
                window,
                cx,
            );
            let observer = cx.observe(&notebook, |this, _, cx| {
                this.sync_active_metadata(cx);
                cx.notify();
            });
            last_tab_by_project.insert(fallback_project.clone(), id);
            tabs.push(TabEntry {
                id,
                notebook,
                path: None,
                project: fallback_project,
                _file_scope: None,
                _project_scope: fallback_project_scope,
                _observer: observer,
            });
        }

        let active = requested_active.unwrap_or_else(|| {
            tabs.iter()
                .position(|tab| {
                    let book = tab.notebook.read(cx);
                    if let Some(remote) = &state.active_remote {
                        book.remote.as_ref() == Some(remote)
                            && book.path.as_deref() == resolved_active_tab_path.as_deref()
                    } else {
                        book.remote.is_none()
                            && resolved_active_tab_path.as_deref().is_some_and(|target| {
                                same_notebook_path(book.path.as_deref(), target)
                            })
                    }
                })
                .unwrap_or(0)
        });
        let active_project = tabs[active].project.clone().or_else(|| {
            tabs[active]
                .notebook
                .read(cx)
                .remote
                .is_none()
                .then(|| {
                    resolved_state_active_project
                        .as_ref()
                        .map(|(dir, _)| dir.clone())
                })
                .flatten()
        });
        last_tab_by_project.insert(active_project.clone(), tabs[active].id);

        let mut project_scopes = initial_project_scopes;
        for tab in &tabs {
            if let (Some(root), Some(guard)) = (&tab.project, &tab._project_scope) {
                project_scopes
                    .entry(root.clone())
                    .or_insert_with(|| guard.clone());
            }
        }
        if let Some((dir, Some(guard))) = &resolved_state_active_project {
            project_scopes
                .entry(dir.clone())
                .or_insert_with(|| guard.clone());
        }

        let workspace = Self {
            tabs,
            active,
            active_project,
            last_tab_by_project,
            collapsed_projects,
            project_scopes,
            scan_cache: HashMap::new(),
            next_id,
            closing_window: false,
            #[cfg(test)]
            offline,
        };
        (
            workspace,
            outcome,
            any_migrated,
            had_launch_paths,
            retained_saved_scopes,
        )
    }

    fn create_tab_notebook(
        path: Option<PathBuf>,
        project: Option<PathBuf>,
        chrome: ChromeState,
        offline: bool,
        workspace_weak: gpui_kit::WeakEntity<Self>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Notebook> {
        cx.new(|cx| {
            let mut book = if offline {
                let mut book = Notebook::unconnected(path, cx);
                book.workspace = Some(workspace_weak);
                if let Some(root) = project {
                    book.set_initial_project_root(root);
                }
                book
            } else {
                Notebook::new_in_workspace(path, project, workspace_weak, window, cx)
            };
            book.apply_chrome_state(chrome);
            book
        })
    }

    fn create_remote_notebook(
        path: Option<PathBuf>,
        remote: RemoteTab,
        chrome: ChromeState,
        offline: bool,
        workspace: gpui_kit::WeakEntity<Self>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Notebook> {
        cx.new(|cx| {
            let mut book = Notebook::unconnected(path, cx);
            book.workspace = Some(workspace);
            book.remote = Some(remote);
            book.apply_chrome_state(chrome);
            if !offline {
                book.connect(None, window, cx);
            }
            book
        })
    }

    pub(crate) fn open_remote_notebook_tab(
        &mut self,
        connection: turbobook::hosting::SshConnection,
        path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Notebook> {
        if let Some(path) = &path
            && let Some((id, notebook)) = self.tabs.iter().find_map(|tab| {
                let book = tab.notebook.read(cx);
                (book.remote_connection() == Some(&connection) && book.path.as_ref() == Some(path))
                    .then(|| (tab.id, tab.notebook.clone()))
            })
        {
            self.select_tab(id, window, cx);
            return notebook;
        }
        let chrome = self.current_chrome_state(cx);
        let id = self.next_id;
        self.next_id += 1;
        let notebook = Self::create_remote_notebook(
            path,
            RemoteTab {
                connection,
                session: None,
            },
            chrome,
            false,
            cx.entity().downgrade(),
            window,
            cx,
        );
        let observer = cx.observe(&notebook, |this, _, cx| {
            this.sync_active_metadata(cx);
            cx.notify();
        });
        self.tabs.push(TabEntry {
            id,
            notebook: notebook.clone(),
            path: None,
            project: None,
            _file_scope: None,
            _project_scope: None,
            _observer: observer,
        });
        self.active = self.tabs.len() - 1;
        self.active_project = None;
        self.last_tab_by_project.insert(None, id);
        self.update_window_title(window, cx);
        self.persist_state(cx);
        self.focus_active(window, cx);
        self.notify_all(cx);
        notebook
    }

    fn cleanup_tab_notebook(notebook: &Entity<Notebook>, window: &Window, cx: &mut App) {
        notebook.update(cx, |book, cx| book.cleanup_before_tab_replace(window, cx));
    }

    fn spawn_notebook(
        &self,
        path: Option<PathBuf>,
        project: Option<PathBuf>,
        chrome: ChromeState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Notebook> {
        #[cfg(test)]
        let offline = self.offline;
        #[cfg(not(test))]
        let offline = false;
        Self::create_tab_notebook(
            path,
            project,
            chrome,
            offline,
            cx.entity().downgrade(),
            window,
            cx,
        )
    }

    pub(crate) fn active_notebook(&self) -> Entity<Notebook> {
        self.tabs[self.active].notebook.clone()
    }

    pub(crate) fn active_local_path(&self, cx: &App) -> Option<PathBuf> {
        let book = self.tabs.get(self.active)?.notebook.read(cx);
        book.remote.is_none().then(|| book.path.clone()).flatten()
    }

    pub(crate) fn active_project(&self) -> Option<&Path> {
        self.active_project.as_deref()
    }

    pub(crate) fn find_notebook_by_path(&self, path: &Path, cx: &App) -> Option<Entity<Notebook>> {
        self.find_notebook_by_path_skip(path, None, cx)
    }

    pub(crate) fn find_notebook_by_path_skip(
        &self,
        path: &Path,
        skip: Option<gpui_kit::EntityId>,
        cx: &App,
    ) -> Option<Entity<Notebook>> {
        self.tabs
            .iter()
            .filter(|tab| Some(tab.notebook.entity_id()) != skip)
            .find(|tab| {
                let book = tab.notebook.read(cx);
                book.remote.is_none() && same_notebook_path(book.path.as_deref(), path)
            })
            .map(|tab| tab.notebook.clone())
    }

    #[cfg(test)]
    pub(crate) fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    pub(crate) fn is_project_collapsed(&self, root: &Path) -> bool {
        self.collapsed_projects.contains(root)
    }

    pub(crate) fn toggle_project_collapsed(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        if !self.collapsed_projects.remove(&root) {
            self.collapsed_projects.insert(root);
        }
        self.persist_state(cx);
        self.notify_all(cx);
    }

    pub(crate) fn set_sidebar_widths(&mut self, left: f32, right: f32, cx: &mut Context<Self>) {
        let left = clamp_left_width(left);
        let right = clamp_right_width(right);
        for tab in &self.tabs {
            tab.notebook.update(cx, |book, _| {
                book.shell.left_width = left;
                book.shell.right_width = right;
            });
        }
        self.persist_state(cx);
        self.notify_all(cx);
    }

    pub(crate) fn sync_chrome_and_persist(&mut self, cx: &mut Context<Self>) {
        let chrome = self.current_chrome_state(cx);
        for (i, tab) in self.tabs.iter().enumerate() {
            if i != self.active {
                tab.notebook.update(cx, |book, _| {
                    book.apply_chrome_state(chrome);
                });
            }
        }
        self.persist_state(cx);
    }

    pub(crate) fn snapshot_state(&self, cx: &App) -> WorkspaceState {
        let chrome = self.current_chrome_state(cx);
        let mut collapsed: Vec<PathBuf> = self
            .collapsed_projects
            .iter()
            .map(|p| crate::bookmarks::persistable_path(p, cx))
            .collect();
        collapsed.sort();
        let open_tabs = self
            .tabs
            .iter()
            .filter(|tab| tab.notebook.read(cx).branch_id().is_none())
            .map(|tab| {
                let book = tab.notebook.read(cx);
                let path = if book.remote.is_none() {
                    book.path
                        .as_deref()
                        .map(|p| crate::bookmarks::persistable_path(p, cx))
                } else {
                    book.path.clone()
                };
                SavedTab {
                    path,
                    project: tab
                        .project
                        .as_deref()
                        .map(|p| crate::bookmarks::persistable_path(p, cx)),
                    remote: book.remote.clone(),
                }
            })
            .collect();
        let active = self
            .tabs
            .get(self.active)
            .map(|tab| tab.notebook.read(cx))
            .filter(|book| book.branch_id().is_none());
        let active_remote = active.and_then(|book| book.remote.clone());
        let active_tab_path = active.and_then(|book| {
            if book.remote.is_none() {
                book.path
                    .as_deref()
                    .map(|p| crate::bookmarks::persistable_path(p, cx))
            } else {
                book.path.clone()
            }
        });
        WorkspaceState {
            left_sidebar_open: chrome.navigator_open,
            right_sidebar_open: chrome.pane_open,
            left_sidebar_width: clamp_left_width(chrome.left_width),
            right_sidebar_width: clamp_right_width(chrome.right_width),
            active_project: self
                .active_project
                .as_deref()
                .map(|p| crate::bookmarks::persistable_path(p, cx)),
            collapsed_projects: collapsed,
            open_tabs,
            active_tab_path,
            active_remote,
        }
    }

    pub(crate) fn persist_state(&self, cx: &mut App) {
        if !WorkspaceState::has_persistence(cx) {
            return;
        }
        let snapshot = self.snapshot_state(cx);
        if let Err(error) = snapshot.save(cx) {
            eprintln!("Turbobook workspace state: {error:#}");
        }
    }

    fn acquire_file_scope(path: Option<&Path>, cx: &mut App) -> Option<ScopeGuard> {
        path.and_then(|p| crate::bookmarks::acquire(p, cx).1)
    }

    fn acquire_project_scope(project: Option<&Path>, cx: &mut App) -> Option<ScopeGuard> {
        project.and_then(|p| crate::bookmarks::acquire(p, cx).1)
    }

    fn ensure_project_scope(&mut self, raw_root: &Path, cx: &mut App) -> (PathBuf, bool) {
        let (resolved, guard) = crate::bookmarks::acquire(raw_root, cx);
        let relocated = resolved != raw_root;
        let can_persist = relocated && crate::bookmarks::has_persisted_bookmark(&resolved, cx);
        let mut migrated = false;
        if relocated {
            let pref_folders = Preferences::current(cx).project_folders;
            let in_prefs = pref_folders.iter().any(|folder| folder == raw_root);
            if can_persist {
                let mut replacements = vec![(raw_root.to_path_buf(), resolved.clone())];
                filter_unpinned_project_replacements(&pref_folders, &mut replacements);
                if !replacements.is_empty() {
                    if let Err(error) =
                        Preferences::current(cx).replace_project(raw_root, &resolved, cx)
                    {
                        eprintln!("Turbobook project bookmark migration: {error:#}");
                        if in_prefs {
                            with_shared_resolved_projects(cx, |shared| {
                                shared.insert(raw_root.to_path_buf(), resolved.clone());
                            });
                        }
                    } else {
                        with_shared_resolved_projects(cx, |shared| {
                            shared.remove(raw_root);
                        });
                        migrated = true;
                    }
                } else if in_prefs {
                    with_shared_resolved_projects(cx, |shared| {
                        shared.insert(raw_root.to_path_buf(), resolved.clone());
                    });
                }
            } else if in_prefs {
                with_shared_resolved_projects(cx, |shared| {
                    shared.insert(raw_root.to_path_buf(), resolved.clone());
                });
            }
            if self.collapsed_projects.remove(raw_root) {
                self.collapsed_projects.insert(resolved.clone());
            }
            if self.active_project.as_deref() == Some(raw_root) {
                self.active_project = Some(resolved.clone());
            }
            if let Some(last_id) = self
                .last_tab_by_project
                .remove(&Some(raw_root.to_path_buf()))
            {
                self.last_tab_by_project
                    .insert(Some(resolved.clone()), last_id);
            }
            self.scan_cache.remove(raw_root);
            self.project_scopes.remove(raw_root);
        }
        if let Some(guard) = guard {
            self.project_scopes.insert(resolved.clone(), guard);
        }
        (resolved, migrated)
    }

    fn ensure_project_bookmarks(&mut self, cx: &mut App) -> bool {
        let pref_folders = Preferences::current(cx).project_folders;
        with_shared_resolved_projects(cx, |shared| {
            shared.retain(|pref_root, _| pref_folders.iter().any(|folder| folder == pref_root));
        });

        let mut live_roots = HashSet::new();
        let mut pref_replacements: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut relocated_pairs: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut batch_items: Vec<(Option<PathBuf>, PathBuf)> = Vec::new();

        for pref_root in &pref_folders {
            if let Some(live) = resolved_project_folder(pref_root, cx) {
                if self.project_scopes.contains_key(&live) {
                    if live != *pref_root && crate::bookmarks::has_persisted_bookmark(&live, cx) {
                        pref_replacements.push((pref_root.clone(), live.clone()));
                    }
                    live_roots.insert(live);
                } else {
                    batch_items.push((Some(pref_root.clone()), live));
                }
            } else {
                batch_items.push((Some(pref_root.clone()), pref_root.clone()));
            }
        }
        for tab in &self.tabs {
            if let Some(root) = &tab.project {
                if self.project_scopes.contains_key(root) {
                    live_roots.insert(root.clone());
                } else if !batch_items.iter().any(|(_, lookup)| lookup == root) {
                    batch_items.push((None, root.clone()));
                }
            }
        }
        if let Some(active) = &self.active_project {
            if self.project_scopes.contains_key(active) {
                live_roots.insert(active.clone());
            } else if !batch_items.iter().any(|(_, lookup)| lookup == active) {
                batch_items.push((None, active.clone()));
            }
        }

        if !batch_items.is_empty() {
            let queries: Vec<crate::bookmarks::SavedBatchQuery> = batch_items
                .iter()
                .map(|(_, lookup)| crate::bookmarks::SavedBatchQuery {
                    path: lookup.clone(),
                    acquire_scope: true,
                    defer_key_reuse: false,
                })
                .collect();
            let resolved_batch = crate::bookmarks::resolve_saved_batch(&queries, cx);
            for ((pref_key, lookup), entry) in batch_items.into_iter().zip(resolved_batch) {
                let resolved = entry.resolved;
                if resolved != lookup {
                    relocated_pairs.push((lookup.clone(), resolved.clone()));
                }
                if let Some(guard) = entry.scope {
                    self.project_scopes.insert(resolved.clone(), guard);
                }
                if let Some(pref_root) = pref_key {
                    if resolved != pref_root {
                        if crate::bookmarks::has_persisted_bookmark(&resolved, cx) {
                            pref_replacements.push((pref_root.clone(), resolved.clone()));
                        }
                        with_shared_resolved_projects(cx, |shared| {
                            shared.insert(pref_root, resolved.clone());
                        });
                    } else {
                        with_shared_resolved_projects(cx, |shared| {
                            shared.remove(&pref_root);
                        });
                    }
                }
                live_roots.insert(resolved);
            }
        }

        filter_unpinned_project_replacements(&pref_folders, &mut pref_replacements);
        let mut migrated = false;
        if !pref_replacements.is_empty() {
            if let Err(error) = Preferences::current(cx).replace_projects(&pref_replacements, cx) {
                eprintln!("Turbobook project bookmark migration: {error:#}");
            } else {
                migrated = true;
                with_shared_resolved_projects(cx, |shared| {
                    for (old_pref, _) in &pref_replacements {
                        shared.remove(old_pref);
                    }
                });
            }
        }
        if !relocated_pairs.is_empty() {
            let remap_root = |old: &PathBuf| -> Option<PathBuf> {
                relocated_pairs
                    .iter()
                    .find(|(src, _)| src == old)
                    .map(|(_, dst)| dst.clone())
            };
            self.collapsed_projects = self
                .collapsed_projects
                .drain()
                .map(|dir| remap_root(&dir).unwrap_or(dir))
                .collect();
            if let Some(active) = self.active_project.as_ref().and_then(remap_root) {
                self.active_project = Some(active);
            }
            let old_last = std::mem::take(&mut self.last_tab_by_project);
            for (proj, tab_id) in old_last {
                let next_proj = proj.map(|dir| remap_root(&dir).unwrap_or(dir));
                self.last_tab_by_project.insert(next_proj, tab_id);
            }
            for (old_root, _) in &relocated_pairs {
                self.scan_cache.remove(old_root);
            }
        }
        self.project_scopes
            .retain(|root, _| live_roots.contains(root));
        migrated
    }

    pub(crate) fn projects(&self, cx: &App) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        for folder in Preferences::current(cx).project_folders {
            let folder = live_project_folder_for_pref_key(&folder, cx);
            if !roots.iter().any(|existing| existing == &folder) {
                roots.push(folder);
            }
        }
        for tab in &self.tabs {
            if let Some(root) = &tab.project
                && !roots.iter().any(|existing| existing == root)
            {
                roots.push(root.clone());
            }
        }
        if let Some(active) = &self.active_project
            && !roots.iter().any(|existing| existing == active)
        {
            roots.push(active.clone());
        }
        roots
    }

    pub(crate) fn has_scratch_tabs(&self) -> bool {
        self.tabs.iter().any(|tab| tab.project.is_none())
    }

    pub(crate) fn all_tabs_for(
        &self,
        current_id: gpui_kit::EntityId,
        current: &Notebook,
        cx: &App,
    ) -> Vec<TabInfo> {
        let active_id = self.tabs.get(self.active).map(|tab| tab.id);
        self.tabs
            .iter()
            .map(|tab| tab_info(tab, active_id, Some((current_id, current)), cx))
            .collect()
    }

    pub(crate) fn all_discovered_files(&mut self, cx: &mut App) -> Vec<(PathBuf, PathBuf)> {
        self.ensure_project_bookmarks(cx);
        let roots = self.projects(cx);
        let mut files = Vec::new();
        for root in roots {
            for path in self.project_notebooks(&root) {
                files.push((root.clone(), path));
            }
        }
        files
    }

    pub(crate) fn visible_tabs(&self, cx: &App) -> Vec<TabInfo> {
        self.visible_tabs_inner(None, cx)
    }

    pub(crate) fn visible_tabs_for(
        &self,
        current_id: gpui_kit::EntityId,
        current: &Notebook,
        cx: &App,
    ) -> Vec<TabInfo> {
        self.visible_tabs_inner(Some((current_id, current)), cx)
    }

    fn visible_tabs_inner(
        &self,
        current: Option<(gpui_kit::EntityId, &Notebook)>,
        cx: &App,
    ) -> Vec<TabInfo> {
        let active_id = self.tabs.get(self.active).map(|tab| tab.id);
        let matching: Vec<_> = self
            .tabs
            .iter()
            .filter(|tab| tab.project == self.active_project)
            .map(|tab| tab_info(tab, active_id, current, cx))
            .collect();
        if matching.is_empty() {
            self.tabs
                .iter()
                .map(|tab| tab_info(tab, active_id, current, cx))
                .collect()
        } else {
            matching
        }
    }

    pub(crate) fn tabs_for_project_for(
        &self,
        project: Option<&Path>,
        current_id: gpui_kit::EntityId,
        current: &Notebook,
        cx: &App,
    ) -> Vec<TabInfo> {
        let current = Some((current_id, current));
        let active_id = self.tabs.get(self.active).map(|tab| tab.id);
        self.tabs
            .iter()
            .filter(|tab| tab.project.as_deref() == project)
            .map(|tab| tab_info(tab, active_id, current, cx))
            .collect()
    }

    pub(crate) fn scan_project(&mut self, root: &Path) -> ProjectScanOutcome {
        let now = Instant::now();
        if let Some(cached) = self.scan_cache.get(root)
            && now.duration_since(cached.at) < SCAN_TTL
        {
            return cached.outcome.clone();
        }
        let outcome = scan_project_notebooks(root);
        self.scan_cache.insert(
            root.to_path_buf(),
            CachedScan {
                at: now,
                outcome: outcome.clone(),
            },
        );
        outcome
    }

    pub(crate) fn project_notebooks(&mut self, root: &Path) -> Vec<PathBuf> {
        match self.scan_project(root) {
            ProjectScanOutcome::Ready(files) => files,
            ProjectScanOutcome::AccessDenied(_) | ProjectScanOutcome::Unavailable(_) => Vec::new(),
        }
    }

    pub(crate) fn invalidate_scans(&mut self) {
        self.scan_cache.clear();
    }

    pub(crate) fn rename_notebook_file(
        &mut self,
        old_path: &Path,
        raw_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<PathBuf> {
        let trimmed = raw_name.trim();
        ensure!(!trimmed.is_empty(), "Name cannot be empty.");
        ensure!(
            !trimmed.contains('/') && !trimmed.contains('\\') && !trimmed.contains('\0'),
            "Name cannot contain path separators."
        );
        let parent = old_path
            .parent()
            .context("Notebook path has no parent directory.")?;
        let final_name = if Path::new(trimmed).extension().is_some() {
            trimmed.to_owned()
        } else if let Some(ext) = old_path.extension().and_then(|e| e.to_str()) {
            format!("{trimmed}.{ext}")
        } else {
            format!("{trimmed}.tb")
        };
        let new_path = parent.join(&final_name);
        if same_notebook_path(Some(old_path), &new_path) {
            return Ok(new_path);
        }
        ensure!(!new_path.exists(), "{final_name} already exists.");

        let open_index = self.tabs.iter().position(|tab| {
            let book = tab.notebook.read(cx);
            book.remote.is_none() && same_notebook_path(book.path.as_deref(), old_path)
        });
        if let Some(idx) = open_index {
            let book = self.tabs[idx].notebook.read(cx);
            if book.is_dirty() {
                bail!("Save unsaved changes before renaming.");
            }
            if book.needs_close_confirmation(cx) {
                bail!("Finish or save active notebook and agent work before renaming.");
            }
        }

        fs::rename(old_path, &new_path)
            .with_context(|| format!("Rename {} to {}", old_path.display(), new_path.display()))?;

        if let Some(idx) = open_index {
            let project = self.tabs[idx].project.clone();
            let chrome = self.current_chrome_state(cx);
            let file_scope = Self::acquire_file_scope(Some(&new_path), cx);
            let project_scope = Self::acquire_project_scope(project.as_deref(), cx);
            let notebook =
                self.spawn_notebook(Some(new_path.clone()), project.clone(), chrome, window, cx);
            let observer = cx.observe(&notebook, |this, _, cx| {
                this.sync_active_metadata(cx);
                cx.notify();
            });
            let id = self.tabs[idx].id;
            Self::cleanup_tab_notebook(&self.tabs[idx].notebook, window, cx);
            self.tabs[idx] = TabEntry {
                id,
                notebook,
                path: Some(new_path.clone()),
                project,
                _file_scope: file_scope,
                _project_scope: project_scope,
                _observer: observer,
            };
            if idx == self.active {
                self.update_window_title(window, cx);
            }
        }
        self.invalidate_scans();
        self.persist_state(cx);
        self.notify_all(cx);
        cx.refresh_windows();
        Ok(new_path)
    }

    pub(crate) fn duplicate_notebook_file(
        &mut self,
        source: &Path,
        project: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<PathBuf> {
        let parent = source
            .parent()
            .context("Notebook path has no parent directory.")?;
        let stem = source
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Untitled");
        let ext = source.extension().and_then(|e| e.to_str()).unwrap_or("tb");
        let mut candidate = parent.join(format!("{stem} copy.{ext}"));
        let mut suffix = 2_usize;
        while candidate.exists() {
            candidate = parent.join(format!("{stem} copy {suffix}.{ext}"));
            suffix += 1;
        }
        fs::copy(source, &candidate).with_context(|| {
            format!("Duplicate {} to {}", source.display(), candidate.display())
        })?;
        self.invalidate_scans();
        self.open_path_in_tab(candidate.clone(), project, window, cx);
        Ok(candidate)
    }

    pub(crate) fn delete_notebook_file(
        &mut self,
        target: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let open_index = self.tabs.iter().position(|tab| {
            let book = tab.notebook.read(cx);
            book.remote.is_none() && same_notebook_path(book.path.as_deref(), target)
        });
        if let Some(idx) = open_index {
            let book = self.tabs[idx].notebook.read(cx);
            if book.is_dirty() {
                bail!("Save or discard unsaved changes before deleting.");
            }
            if book.needs_close_confirmation(cx) {
                bail!("Finish or save active notebook and agent work before deleting.");
            }
        }
        if target.exists() {
            fs::remove_file(target).with_context(|| format!("Delete {}", target.display()))?;
        }
        if let Some(idx) = open_index {
            let closed = self.tabs[idx].notebook.clone();
            Self::cleanup_tab_notebook(&closed, window, cx);
            if self.tabs.len() == 1 {
                // Replace with an empty untitled tab so deleting a file doesn't unexpectedly kill the whole window.
                let chrome = self.current_chrome_state(cx);
                let project = self.tabs[0].project.clone();
                let project_scope = Self::acquire_project_scope(project.as_deref(), cx);
                let id = self.next_id;
                self.next_id += 1;
                let replacement = self.spawn_notebook(None, project.clone(), chrome, window, cx);
                let observer = cx.observe(&replacement, |this, _, cx| {
                    this.sync_active_metadata(cx);
                    cx.notify();
                });
                self.tabs[0] = TabEntry {
                    id,
                    notebook: replacement,
                    path: None,
                    project: project.clone(),
                    _file_scope: None,
                    _project_scope: project_scope,
                    _observer: observer,
                };
                self.active = 0;
                self.last_tab_by_project.insert(project, id);
                self.update_window_title(window, cx);
            } else {
                self.finish_tab_closed(&closed, window, cx);
            }
        }
        self.invalidate_scans();
        self.persist_state(cx);
        self.notify_all(cx);
        cx.refresh_windows();
        Ok(())
    }

    pub(crate) fn new_tab(
        &mut self,
        path: Option<PathBuf>,
        project: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.new_tab_with_scope(path, project, None, false, window, cx);
    }

    fn new_tab_with_scope(
        &mut self,
        path: Option<PathBuf>,
        project: Option<PathBuf>,
        preacquired_scope: Option<ScopeGuard>,
        explicit: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let live_roots = self.projects(cx);
        let target_project = match (&path, project) {
            (Some(p), explicit_proj) => {
                resolve_project_with_roots(p, explicit_proj.as_deref(), &live_roots, cx)
                    .or(explicit_proj)
            }
            (None, Some(root)) => Some(root),
            (None, None) => self.active_project.clone(),
        };
        let chrome = self.current_chrome_state(cx);
        let id = self.next_id;
        self.next_id += 1;
        let notebook = self.spawn_notebook(path, target_project.clone(), chrome, window, cx);
        self.push_tab_with_scope(
            notebook,
            id,
            target_project,
            preacquired_scope,
            explicit,
            window,
            cx,
        );
    }

    pub(crate) fn remove_closed_branch(
        &mut self,
        id: &str,
        host: Option<&turbobook::hosting::SshConnection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.tabs.iter().position(|tab| {
            let book = tab.notebook.read(cx);
            book.branch_id() == Some(id) && book.remote_connection() == host
        }) else {
            return;
        };
        let book = self.tabs[index].notebook.clone();
        if book.read(cx).has_draft() || book.read(cx).has_unsaved_agent_work(cx) {
            return;
        }
        Self::cleanup_tab_notebook(&book, window, cx);
        if index == self.active {
            self.finish_tab_closed(&book, window, cx);
        } else {
            self.tabs.remove(index);
            if index < self.active {
                self.active -= 1;
            }
            self.persist_state(cx);
            self.notify_all(cx);
        }
    }

    pub(crate) fn open_branch_tab(
        &mut self,
        branch: turbobook::branches::BranchInfo,
        remote: Option<RemoteTab>,
        project: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.tabs.iter().find(|tab| {
            let book = tab.notebook.read(cx);
            book.branch_id() == Some(branch.id.as_str())
                && book.remote_connection() == remote.as_ref().map(|r| &r.connection)
        }) {
            tab.notebook
                .update(cx, |book, cx| book.attach_branch(branch, window, cx));
            self.select_tab(tab.id, window, cx);
            return;
        }
        let chrome = self.current_chrome_state(cx);
        let workspace = cx.entity().downgrade();
        let notebook = cx.new(|cx| {
            let mut book = Notebook::unconnected(branch.path.clone(), cx);
            book.workspace = Some(workspace);
            book.remote = remote;
            if let Some(root) = &project {
                book.set_initial_project_root(root.clone());
            }
            book.apply_chrome_state(chrome);
            book.attach_branch(branch, window, cx);
            book
        });
        let id = self.next_id;
        self.next_id += 1;
        self.push_tab(notebook, id, project, window, cx);
    }

    fn push_tab(
        &mut self,
        notebook: Entity<Notebook>,
        id: u64,
        target_project: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.push_tab_with_scope(notebook, id, target_project, None, false, window, cx);
    }

    #[allow(clippy::too_many_arguments)]
    fn push_tab_with_scope(
        &mut self,
        notebook: Entity<Notebook>,
        id: u64,
        target_project: Option<PathBuf>,
        preacquired_scope: Option<ScopeGuard>,
        explicit: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let local_path = {
            let book = notebook.read(cx);
            book.remote.is_none().then(|| book.path.clone()).flatten()
        };
        let file_scope = if let Some(guard) = preacquired_scope {
            Some(guard)
        } else if explicit {
            local_path
                .as_deref()
                .and_then(|p| crate::bookmarks::acquire_explicit(p, cx).1)
        } else {
            Self::acquire_file_scope(local_path.as_deref(), cx)
        };
        let project_scope = if explicit {
            target_project
                .as_deref()
                .and_then(|p| crate::bookmarks::acquire_explicit(p, cx).1)
        } else {
            Self::acquire_project_scope(target_project.as_deref(), cx)
        };
        let observer = cx.observe(&notebook, |this, _, cx| {
            this.sync_active_metadata(cx);
            cx.notify();
        });
        self.tabs.push(TabEntry {
            id,
            notebook,
            path: local_path,
            project: target_project.clone(),
            _file_scope: file_scope,
            _project_scope: project_scope,
            _observer: observer,
        });
        self.active = self.tabs.len() - 1;
        self.active_project = target_project.clone();
        self.last_tab_by_project.insert(target_project, id);
        if let Some(root) = &self.active_project {
            self.collapsed_projects.remove(root);
        }
        self.invalidate_scans();
        self.persist_state(cx);
        self.update_window_title(window, cx);
        self.focus_active(window, cx);
        self.notify_all(cx);
        cx.refresh_windows();
    }

    pub(crate) fn open_path_in_tab(
        &mut self,
        path: PathBuf,
        explicit_project: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_path_in_tab_with_scope(path, explicit_project, None, false, window, cx);
    }

    pub(crate) fn open_path_in_tab_with_scope(
        &mut self,
        path: PathBuf,
        explicit_project: Option<PathBuf>,
        preacquired_scope: Option<ScopeGuard>,
        explicit: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(existing_idx) = self.tabs.iter().position(|tab| {
            let book = tab.notebook.read(cx);
            book.remote.is_none() && same_notebook_path(book.path.as_deref(), &path)
        }) {
            if self.tabs[existing_idx]._file_scope.is_none() && preacquired_scope.is_some() {
                self.tabs[existing_idx]._file_scope = preacquired_scope;
            }
            let existing_id = self.tabs[existing_idx].id;
            self.select_tab(existing_id, window, cx);
            return;
        }
        let live_roots = self.projects(cx);
        let target_project =
            resolve_project_with_roots(&path, explicit_project.as_deref(), &live_roots, cx)
                .or(explicit_project)
                .or_else(|| self.active_project.clone());

        // Replace a single pristine untitled tab so opening a file doesn't leave an empty "Untitled" behind.
        if self.tabs.len() == 1 && self.tabs[0].notebook.read(cx).is_pristine_untitled(cx) {
            let chrome = self.current_chrome_state(cx);
            let id = self.next_id;
            self.next_id += 1;
            let file_scope = if let Some(guard) = preacquired_scope {
                Some(guard)
            } else if explicit {
                crate::bookmarks::acquire_explicit(&path, cx).1
            } else {
                Self::acquire_file_scope(Some(&path), cx)
            };
            let project_scope = if explicit {
                target_project
                    .as_deref()
                    .and_then(|p| crate::bookmarks::acquire_explicit(p, cx).1)
            } else {
                Self::acquire_project_scope(target_project.as_deref(), cx)
            };
            let notebook = self.spawn_notebook(
                Some(path.clone()),
                target_project.clone(),
                chrome,
                window,
                cx,
            );
            let observer = cx.observe(&notebook, |this, _, cx| {
                this.sync_active_metadata(cx);
                cx.notify();
            });
            Self::cleanup_tab_notebook(&self.tabs[0].notebook, window, cx);
            self.tabs[0] = TabEntry {
                id,
                notebook,
                path: Some(path),
                project: target_project.clone(),
                _file_scope: file_scope,
                _project_scope: project_scope,
                _observer: observer,
            };
            self.active = 0;
            self.active_project = target_project.clone();
            self.last_tab_by_project.insert(target_project, id);
            if let Some(root) = &self.active_project {
                self.collapsed_projects.remove(root);
            }
            self.invalidate_scans();
            self.persist_state(cx);
            self.update_window_title(window, cx);
            self.focus_active(window, cx);
            self.notify_all(cx);
            cx.refresh_windows();
            return;
        }

        self.new_tab_with_scope(
            Some(path),
            target_project,
            preacquired_scope,
            explicit,
            window,
            cx,
        );
    }

    pub(crate) fn select_tab(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.tabs.iter().position(|tab| tab.id == tab_id) else {
            return;
        };
        if index == self.active {
            self.focus_active(window, cx);
            return;
        }
        let chrome = self.current_chrome_state(cx);
        self.active = index;
        self.active_project = self.tabs[index].project.clone();
        self.last_tab_by_project
            .insert(self.active_project.clone(), tab_id);
        let notebook = self.tabs[index].notebook.clone();
        notebook.update(cx, |book, cx| {
            book.apply_chrome_state(chrome);
            book.refresh_branches(window, cx);
            cx.notify();
        });
        self.persist_state(cx);
        self.update_window_title(window, cx);
        self.focus_active(window, cx);
        self.notify_all(cx);
    }

    pub(crate) fn select_visible_tab_index(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tabs = self.visible_tabs(cx);
        if let Some(tab) = tabs.get(index) {
            self.select_tab(tab.id, window, cx);
        }
    }

    pub(crate) fn cycle_visible_tab(
        &mut self,
        delta: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tabs = self.visible_tabs(cx);
        if tabs.len() <= 1 {
            return;
        }
        let current = tabs.iter().position(|tab| tab.active).unwrap_or(0) as isize;
        let next = (current + delta).rem_euclid(tabs.len() as isize) as usize;
        self.select_tab(tabs[next].id, window, cx);
    }

    pub(crate) fn select_project(
        &mut self,
        project: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(root) = &project {
            self.collapsed_projects.remove(root);
        }
        if let Some(last_id) = self.last_tab_by_project.get(&project).copied()
            && self
                .tabs
                .iter()
                .any(|tab| tab.id == last_id && tab.project == project)
        {
            self.select_tab(last_id, window, cx);
            return;
        }
        if let Some(existing_id) = self
            .tabs
            .iter()
            .find(|tab| tab.project == project)
            .map(|tab| tab.id)
        {
            self.select_tab(existing_id, window, cx);
            return;
        }
        if let Some(raw_root) = project {
            let (root, migrated) = self.ensure_project_scope(&raw_root, cx);
            if migrated {
                self.persist_state(cx);
            }
            let first = match self.scan_project(&root) {
                ProjectScanOutcome::Ready(files) => files.into_iter().next(),
                ProjectScanOutcome::AccessDenied(message)
                | ProjectScanOutcome::Unavailable(message) => {
                    self.active_notebook().update(cx, |book, cx| {
                        book.message = Some(message);
                        cx.notify();
                    });
                    self.notify_all(cx);
                    return;
                }
            };
            if let Some(path) = first {
                self.open_path_in_tab(path, Some(root), window, cx);
                return;
            }
            // If the folder has no notebooks yet and the current tab is a pristine untitled scratch tab, bind it straight to this project.
            if self.tabs.len() == 1 && self.tabs[0].notebook.read(cx).is_pristine_untitled(cx) {
                self.tabs[0]._project_scope = Self::acquire_project_scope(Some(&root), cx);
                self.tabs[0].project = Some(root.clone());
                self.active_project = Some(root.clone());
                self.last_tab_by_project
                    .insert(Some(root.clone()), self.tabs[0].id);
                let book = self.tabs[0].notebook.clone();
                book.update(cx, |book, cx| {
                    book.select_project(root, window, cx);
                });
                self.persist_state(cx);
                self.notify_all(cx);
                return;
            }
            self.new_tab(None, Some(root), window, cx);
        }
    }

    pub(crate) fn add_project_folder(
        &mut self,
        folder: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let root = folder.canonicalize().unwrap_or(folder);
        crate::bookmarks::record(&root, cx);
        let (root, _) = self.ensure_project_scope(&root, cx);
        if let Err(error) = Preferences::current(cx).remember_project(&root, cx) {
            eprintln!("Turbobook project folder: {error:#}");
        }
        self.invalidate_scans();
        self.select_project(Some(root), window, cx);
    }

    pub(crate) fn remove_project_folder(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        // Resolve every saved preference key to its live location and remove ONLY keys whose
        // resolved location equals `root`. Never unconditionally append `root` itself: in a
        // rename chain `A -> B, B -> C`, saved key `B` maps to `C`, not `B`!
        let keys_to_remove: Vec<PathBuf> = Preferences::current(cx)
            .project_folders
            .into_iter()
            .filter(|pref_key| live_project_folder_for_pref_key(pref_key, cx) == root)
            .collect();
        let matching_shared_keys: Vec<PathBuf> = cx
            .try_global::<SharedResolvedProjectFolders>()
            .map(|shared| {
                shared
                    .0
                    .iter()
                    .filter(|(_, live_root)| **live_root == root)
                    .map(|(pref_key, _)| pref_key.clone())
                    .collect()
            })
            .unwrap_or_default();
        match Preferences::current(cx).remove_project_folders(&keys_to_remove, cx) {
            Ok(outcome) => {
                if let Some(warning) = outcome.into_durability_warning() {
                    self.active_notebook().update(cx, |book, cx| {
                        book.message = Some(warning);
                        cx.notify();
                    });
                }
            }
            Err(error) => {
                eprintln!("Turbobook remove project: {error:#}");
                self.active_notebook().update(cx, |book, cx| {
                    book.message = Some(format!("Could not remove project folder: {error}"));
                    cx.notify();
                });
                self.notify_all(cx);
                return;
            }
        }
        if !matching_shared_keys.is_empty() {
            with_shared_resolved_projects(cx, |shared| {
                for pref_key in &matching_shared_keys {
                    shared.remove(pref_key);
                }
            });
        }
        self.collapsed_projects.remove(&root);
        self.project_scopes.remove(&root);
        self.scan_cache.remove(&root);
        self.persist_state(cx);
        self.notify_all(cx);
    }

    pub(crate) fn close_tab(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.tabs.iter().position(|tab| tab.id == tab_id) else {
            return;
        };
        if index != self.active {
            self.select_tab(tab_id, window, cx);
        }
        let notebook = self.tabs[self.active].notebook.clone();
        notebook.update(cx, |book, cx| {
            let _ = book.ask_close(window, cx);
        });
    }

    pub(crate) fn close_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get(self.active) {
            let id = tab.id;
            self.close_tab(id, window, cx);
        }
    }

    pub(crate) fn ask_close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.persist_state(cx);
        if self.tabs.is_empty() {
            return true;
        }
        self.closing_window = true;
        // Evaluate any dirty/prompting tabs first so cancelling on a later dirty tab never closes earlier clean tabs.
        if let Some(prompt_index) = self
            .tabs
            .iter()
            .position(|tab| tab.notebook.read(cx).needs_close_confirmation(cx))
            && prompt_index != self.active
        {
            let chrome = self.current_chrome_state(cx);
            self.active = prompt_index;
            self.active_project = self.tabs[prompt_index].project.clone();
            self.last_tab_by_project
                .insert(self.active_project.clone(), self.tabs[prompt_index].id);
            let next_book = self.tabs[prompt_index].notebook.clone();
            next_book.update(cx, |book, cx| {
                book.apply_chrome_state(chrome);
                cx.notify();
            });
            self.update_window_title(window, cx);
            self.notify_all(cx);
        }
        let notebook = self.tabs[self.active].notebook.clone();
        notebook.update(cx, |book, cx| book.ask_close(window, cx))
    }

    pub(crate) fn cancel_closing_window(&mut self) {
        self.closing_window = false;
    }

    pub(crate) fn finish_tab_closed(
        &mut self,
        closed: &Entity<Notebook>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.tabs.iter().position(|tab| &tab.notebook == closed) else {
            return;
        };
        let chrome = self.current_chrome_state(cx);
        let closed_project = self.tabs[index].project.clone();
        self.tabs.remove(index);
        if self.tabs.is_empty() {
            self.closing_window = false;
            window.remove_window();
            return;
        }
        let next_index = if self.closing_window {
            self.tabs
                .iter()
                .position(|tab| tab.notebook.read(cx).needs_close_confirmation(cx))
                .unwrap_or_else(|| index.min(self.tabs.len() - 1))
        } else {
            // Prefer another tab in the same project; otherwise fall back to neighbor.
            self.tabs
                .iter()
                .enumerate()
                .filter(|(_, tab)| tab.project == closed_project)
                .min_by_key(|(i, _)| i.abs_diff(index))
                .map(|(i, _)| i)
                .unwrap_or_else(|| index.min(self.tabs.len() - 1))
        };
        self.active = next_index;
        self.active_project = self.tabs[next_index].project.clone();
        self.last_tab_by_project
            .insert(self.active_project.clone(), self.tabs[next_index].id);
        let next_book = self.tabs[next_index].notebook.clone();
        next_book.update(cx, |book, cx| {
            book.apply_chrome_state(chrome);
            cx.notify();
        });
        if !self.closing_window {
            self.persist_state(cx);
        }
        self.update_window_title(window, cx);
        self.notify_all(cx);
        cx.refresh_windows();
        if self.closing_window {
            let book = self.tabs[self.active].notebook.clone();
            book.update(cx, |book, cx| {
                let _ = book.ask_close(window, cx);
            });
        } else {
            self.focus_active(window, cx);
        }
    }

    pub(crate) fn sync_tab_project(
        &mut self,
        notebook: &Entity<Notebook>,
        project: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.tabs.iter().position(|tab| &tab.notebook == notebook) else {
            return;
        };
        let local_path = {
            let book = self.tabs[index].notebook.read(cx);
            book.remote.is_none().then(|| book.path.clone()).flatten()
        };
        let path_changed = self.tabs[index].path != local_path;
        let project_changed = self.tabs[index].project != project;
        if path_changed {
            // Release old file's security-scoped guard and acquire the new file's guard
            // independently of whether the project root changed (e.g. Save As within the
            // same project).
            self.tabs[index]._file_scope = None;
            self.tabs[index]._file_scope = Self::acquire_file_scope(local_path.as_deref(), cx);
            self.tabs[index].path = local_path;
        }
        if project_changed {
            self.tabs[index]._project_scope = None;
            self.tabs[index]._project_scope = Self::acquire_project_scope(project.as_deref(), cx);
            self.tabs[index].project = project.clone();
            if index == self.active {
                self.active_project = project.clone();
                self.last_tab_by_project
                    .insert(project.clone(), self.tabs[index].id);
            }
            if let Some(root) = &project {
                self.collapsed_projects.remove(root);
            }
            self.invalidate_scans();
        }
        if index == self.active {
            self.update_window_title(window, cx);
        }
        self.persist_state(cx);
        self.notify_all(cx);
    }

    fn sync_active_metadata(&mut self, cx: &mut Context<Self>) {
        let update = self.tabs.get(self.active).and_then(|tab| {
            let book = tab.notebook.read(cx);
            if book.remote.is_none()
                && let Some(root) = book.bound_project_root(cx)
                && tab.project.as_ref() != Some(&root)
            {
                return Some((self.active, tab.id, root));
            }
            None
        });
        if let Some((idx, tab_id, root)) = update {
            self.tabs[idx]._project_scope = None;
            self.tabs[idx]._project_scope = Self::acquire_project_scope(Some(&root), cx);
            self.tabs[idx].project = Some(root.clone());
            self.active_project = Some(root.clone());
            self.last_tab_by_project.insert(Some(root), tab_id);
            self.scan_cache.clear();
        }
    }

    fn current_chrome_state(&self, cx: &App) -> ChromeState {
        self.tabs
            .get(self.active)
            .map_or_else(ChromeState::default, |tab| {
                let book = tab.notebook.read(cx);
                ChromeState {
                    navigator_open: book.project_picker_open(),
                    navigator_tab: book.shell.navigator_tab,
                    pane_open: book.shell.pane_open,
                    pane_tab: book.shell.tab,
                    left_width: book.shell.left_width,
                    right_width: book.shell.right_width,
                }
            })
    }

    fn focus_active(&self, window: &mut Window, cx: &mut App) {
        if let Some(tab) = self.tabs.get(self.active) {
            tab.notebook.update(cx, |book, cx| {
                book.focus.focus(window, cx);
            });
        }
    }

    fn update_window_title(&self, window: &mut Window, cx: &App) {
        if let Some(tab) = self.tabs.get(self.active) {
            let title = tab.notebook.read(cx).tab_title();
            window.set_window_title(&format!("{title} — Turbobook"));
        }
    }

    fn notify_all(&self, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get(self.active) {
            tab.notebook.update(cx, |_, cx| cx.notify());
        }
        cx.notify();
    }
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.active_notebook())
    }
}

fn tab_info(
    tab: &TabEntry,
    active_id: Option<u64>,
    current: Option<(gpui_kit::EntityId, &Notebook)>,
    cx: &App,
) -> TabInfo {
    let book = match current {
        Some((id, book)) if id == tab.notebook.entity_id() => book,
        _ => tab.notebook.read(cx),
    };
    TabInfo {
        id: tab.id,
        path: book.path.clone(),
        title: book.tab_title(),
        dirty: book.is_dirty(),
        running: book.is_running(),
        active: active_id == Some(tab.id),
    }
}

fn filter_unpinned_project_replacements(
    pref_folders: &[PathBuf],
    replacements: &mut Vec<(PathBuf, PathBuf)>,
) {
    let mut pinned: HashSet<PathBuf> = pref_folders
        .iter()
        .filter(|folder| {
            !replacements
                .iter()
                .any(|(old, new)| old == *folder && old != new)
        })
        .cloned()
        .collect();
    loop {
        let mut changed = false;
        replacements.retain(|(old, new)| {
            if pinned.contains(new) {
                pinned.insert(old.clone());
                changed = true;
                false
            } else {
                true
            }
        });
        if !changed {
            break;
        }
    }
}

fn resolve_project_with_roots(
    path: &Path,
    explicit: Option<&Path>,
    extra_roots: &[PathBuf],
    cx: &App,
) -> Option<PathBuf> {
    if explicit.is_none()
        && let Some(selected) = extra_roots
            .iter()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.components().count())
            .map(PathBuf::as_path)
        && let Ok(root) = project_for_notebook(path, Some(selected))
    {
        return Some(root);
    }
    resolve_project(path, explicit, cx)
}

fn resolve_project(path: &Path, explicit: Option<&Path>, cx: &App) -> Option<PathBuf> {
    if explicit.is_none() {
        let live_roots = live_preference_project_roots(cx);
        if let Some(selected) = live_roots
            .iter()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.components().count())
            .map(PathBuf::as_path)
            && let Ok(root) = project_for_notebook(path, Some(selected))
        {
            return Some(root);
        }
    }
    if let Ok(root) = Preferences::current(cx).project_root(path, explicit) {
        return Some(root);
    }
    if let Some(root) = explicit {
        return project_for_notebook(path, Some(root)).ok();
    }
    path.parent().map(|parent| {
        parent
            .canonicalize()
            .unwrap_or_else(|_| parent.to_path_buf())
    })
}

pub(crate) fn same_notebook_path(existing: Option<&Path>, candidate: &Path) -> bool {
    existing.is_some_and(|existing| crate::persistence::same_canonical_path(existing, candidate))
}

pub(crate) fn is_ipynb_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("ipynb"))
}

fn scan_project_notebooks(root: &Path) -> ProjectScanOutcome {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            return ProjectScanOutcome::AccessDenied(format!(
                "Cannot access project folder {}: permission denied. Re-open the folder to grant access.",
                root.display()
            ));
        }
        Err(err) => {
            return ProjectScanOutcome::Unavailable(format!(
                "Could not read project folder {}: {err}",
                root.display()
            ));
        }
    };
    let mut found = Vec::new();
    collect_notebooks_from_entries(entries, 0, &mut found);
    found.sort_by(|a, b| {
        let an = a
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        let bn = b
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        an.cmp(&bn).then_with(|| a.cmp(b))
    });
    found.truncate(MAX_PROJECT_NOTEBOOKS);
    ProjectScanOutcome::Ready(found)
}

fn collect_notebooks(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 2 || out.len() >= MAX_PROJECT_NOTEBOOKS {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    collect_notebooks_from_entries(entries, depth, out);
}

fn collect_notebooks_from_entries(entries: fs::ReadDir, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 2 || out.len() >= MAX_PROJECT_NOTEBOOKS {
        return;
    }
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') {
            continue;
        }
        let Ok(meta) = entry.file_type() else {
            continue;
        };
        if meta.is_file() {
            if path.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("tb") || ext.eq_ignore_ascii_case("ipynb")
            }) {
                out.push(path);
                if out.len() >= MAX_PROJECT_NOTEBOOKS {
                    return;
                }
            }
        } else if meta.is_dir()
            && depth < 2
            && !matches!(
                name_str.as_ref(),
                "target" | "node_modules" | "__pycache__" | ".venv" | "venv" | "dist" | "build"
            )
        {
            subdirs.push(path);
        }
    }
    subdirs.sort();
    for sub in subdirs {
        collect_notebooks(&sub, depth + 1, out);
        if out.len() >= MAX_PROJECT_NOTEBOOKS {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace_state::{SavedTab, WorkspaceState};
    use gpui_kit::{TestAppContext, px, size};

    #[gpui_kit::test]
    fn restore_with_launch_paths_preserves_saved_tabs_and_deduplicates(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.tb");
        let b = dir.path().join("b.tb");
        let c = dir.path().join("c.tb");
        fs::write(&a, "{}").unwrap();
        fs::write(&b, "{}").unwrap();
        fs::write(&c, "{}").unwrap();

        let saved = WorkspaceState {
            open_tabs: vec![
                SavedTab {
                    path: Some(a.clone()),
                    project: None,
                    remote: None,
                },
                SavedTab {
                    path: Some(b.clone()),
                    project: None,
                    remote: None,
                },
            ],
            active_tab_path: Some(b.clone()),
            ..WorkspaceState::default()
        };

        // Launching a new file appends it and selects it while preserving saved tabs.
        let win1 = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_restored_offline_with_paths(saved.clone(), vec![c.clone()], w, cx)
        });
        win1.update(cx, |ws, _, cx| {
            assert_eq!(ws.tabs.len(), 3);
            assert!(same_notebook_path(
                ws.tabs[ws.active].notebook.read(cx).path.as_deref(),
                &c
            ));
        })
        .unwrap();

        // Launching an already-restored file deduplicates and selects the existing tab.
        let win2 = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_restored_offline_with_paths(saved, vec![a.clone()], w, cx)
        });
        win2.update(cx, |ws, _, cx| {
            assert_eq!(ws.tabs.len(), 2);
            assert!(same_notebook_path(
                ws.tabs[ws.active].notebook.read(cx).path.as_deref(),
                &a
            ));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn delete_notebook_file_blocks_dirty_tab_and_preserves_file_on_disk(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("dirty.tb");
        fs::write(&file, "{}").unwrap();
        let saved = WorkspaceState {
            open_tabs: vec![SavedTab {
                path: Some(file.clone()),
                project: None,
                remote: None,
            }],
            ..WorkspaceState::default()
        };
        let win = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_restored_offline(saved, w, cx)
        });
        win.update(cx, |ws, w, cx| {
            ws.tabs[0].notebook.update(cx, |book, cx| {
                let mut snap = crate::notebook::tests::state(1, "x = 1");
                snap.path = Some(file.clone());
                book.receive(snap, w, cx);
                book.enter_now("cell", false, false, w, cx);
                book.fields["cell"]
                    .input
                    .update(cx, |input, cx| input.set_value("x = 2", w, cx));
            });
        })
        .unwrap();
        cx.run_until_parked();
        win.update(cx, |ws, w, cx| {
            let err = ws.delete_notebook_file(&file, w, cx).unwrap_err();
            assert!(err.to_string().contains("unsaved changes"));
            assert!(file.exists(), "dirty file must remain on disk");
            assert_eq!(ws.tabs.len(), 1);
            assert!(same_notebook_path(
                ws.tabs[0].notebook.read(cx).path.as_deref(),
                &file
            ));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn ask_close_window_prioritizes_dirty_tab_before_closing_clean_tabs(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let clean_path = dir.path().join("clean.tb");
        let dirty_path = dir.path().join("dirty.tb");
        fs::write(&clean_path, "{}").unwrap();
        fs::write(&dirty_path, "{}").unwrap();
        let saved = WorkspaceState {
            open_tabs: vec![
                SavedTab {
                    path: Some(clean_path.clone()),
                    project: None,
                    remote: None,
                },
                SavedTab {
                    path: Some(dirty_path.clone()),
                    project: None,
                    remote: None,
                },
            ],
            active_tab_path: Some(clean_path.clone()),
            ..WorkspaceState::default()
        };
        let win = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_restored_offline(saved, w, cx)
        });
        win.update(cx, |ws, w, cx| {
            // Active tab 0 is clean; tab 1 is dirty and has an active draft.
            assert_eq!(ws.active, 0);
            ws.tabs[1].notebook.update(cx, |book, cx| {
                let mut snap = crate::notebook::tests::state(2, "x = 1");
                snap.saved_revision = 1;
                book.receive(snap, w, cx);
                book.enter_now("cell", false, false, w, cx);
                book.fields["cell"]
                    .input
                    .update(cx, |input, cx| input.set_value("x = 2", w, cx));
            });
            assert!(!ws.tabs[0].notebook.read(cx).needs_close_confirmation(cx));
            assert!(ws.tabs[1].notebook.read(cx).needs_close_confirmation(cx));

            // Starting window close switches to the dirty tab first without closing tab 0.
            assert!(!ws.ask_close_window(w, cx));
            assert_eq!(ws.active, 1);
            assert_eq!(ws.tabs.len(), 2);
            assert!(ws.closing_window);

            // Cancelling close clears closing_window while both tabs remain intact.
            ws.cancel_closing_window();
            assert!(!ws.closing_window);
            assert_eq!(ws.tabs.len(), 2);
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn ask_close_window_switches_to_tab_with_unsaved_hosted_replies_before_closing_clean_tabs(
        cx: &mut TestAppContext,
    ) {
        use crate::agent_runtime::{ThreadStore, TurnStatus};
        use crate::agent_ui::{LiveTurn, Project, ThreadId};

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let clean_path = root.join("clean.tb");
        let hosted_path = root.join("hosted.tb");
        fs::write(&clean_path, "{}").unwrap();
        fs::write(&hosted_path, "{}").unwrap();
        let saved = WorkspaceState {
            open_tabs: vec![
                SavedTab {
                    path: Some(clean_path.clone()),
                    project: None,
                    remote: None,
                },
                SavedTab {
                    path: Some(hosted_path.clone()),
                    project: None,
                    remote: None,
                },
            ],
            active_tab_path: Some(clean_path),
            ..WorkspaceState::default()
        };
        let store = ThreadStore::open_hosted(&root, Path::new("/usr/bin/false")).unwrap();
        let project = cx.new(|_| {
            let mut p = Project::with_threads(root.clone(), vec![]);
            let mut live = LiveTurn::fixture("turn-1", "Summarize");
            live.status = TurnStatus::Complete;
            live.text = "unsaved hosted reply".into();
            live.unsaved = true;
            p.live.insert(ThreadId("hosted-thread".into()), live);
            p.set_test_store(store);
            p
        });
        let win = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_restored_offline(saved, w, cx)
        });
        win.update(cx, |ws, w, cx| {
            assert_eq!(ws.active, 0);
            ws.tabs[1].notebook.update(cx, |book, cx| {
                book.set_agent_project(Some(project.clone()), w, cx);
            });
            assert!(!ws.tabs[0].notebook.read(cx).needs_close_confirmation(cx));
            assert!(ws.tabs[1].notebook.read(cx).needs_close_confirmation(cx));

            assert!(!ws.ask_close_window(w, cx));
            assert_eq!(ws.active, 1);
            assert_eq!(ws.tabs.len(), 2);
            assert!(ws.closing_window);

            ws.cancel_closing_window();
            assert!(!ws.closing_window);
            assert_eq!(ws.tabs.len(), 2);
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn rename_delete_and_pristine_replace_guard_unsaved_hosted_replies(cx: &mut TestAppContext) {
        use crate::agent_runtime::{ThreadStore, TurnStatus};
        use crate::agent_ui::{LiveTurn, Project, ThreadId};

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let hosted_path = root.join("hosted.tb");
        let other_path = root.join("other.tb");
        fs::write(&hosted_path, "{}").unwrap();
        fs::write(&other_path, "{}").unwrap();

        let make_unsaved_project = |cx: &mut App| {
            let store = ThreadStore::open_hosted(&root, Path::new("/usr/bin/false")).unwrap();
            cx.new(|_| {
                let mut p = Project::with_threads(root.clone(), vec![]);
                let mut live = LiveTurn::fixture("turn-1", "Analyze");
                live.status = TurnStatus::Complete;
                live.text = "important hosted reply".into();
                live.unsaved = true;
                p.live.insert(ThreadId("hosted-thread".into()), live);
                p.set_test_store(store);
                p
            })
        };

        // 1. Rename and Delete must reject an open tab with unsaved hosted replies.
        let saved = WorkspaceState {
            open_tabs: vec![SavedTab {
                path: Some(hosted_path.clone()),
                project: Some(root.clone()),
                remote: None,
            }],
            ..WorkspaceState::default()
        };
        let win1 = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_restored_offline(saved, w, cx)
        });
        let project1 = cx.update(make_unsaved_project);
        win1.update(cx, |ws, w, cx| {
            ws.tabs[0].notebook.update(cx, |book, cx| {
                book.set_agent_project(Some(project1.clone()), w, cx);
            });
            assert!(
                ws.rename_notebook_file(&hosted_path, "renamed", w, cx)
                    .is_err()
            );
            assert!(hosted_path.exists());
            assert!(ws.delete_notebook_file(&hosted_path, w, cx).is_err());
            assert!(hosted_path.exists());
        })
        .unwrap();

        // 2. Opening another file must NOT silently replace an untitled tab with unsaved hosted replies.
        let win2 = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_offline(None, w, cx)
        });
        let project2 = cx.update(make_unsaved_project);
        win2.update(cx, |ws, w, cx| {
            ws.tabs[0].notebook.update(cx, |book, cx| {
                book.set_agent_project(Some(project2.clone()), w, cx);
            });
            assert!(!ws.tabs[0].notebook.read(cx).is_pristine_untitled(cx));
            ws.open_path_in_tab(other_path.clone(), Some(root.clone()), w, cx);
            assert_eq!(
                ws.tabs.len(),
                2,
                "opening a file must open a new tab instead of replacing a tab with unsaved replies"
            );
            assert!(ws.tabs[0].notebook.read(cx).needs_close_confirmation(cx));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn bookmark_restore_migrates_renamed_folder_refcounts_scopes_and_reports_scan_errors(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let old_dir = dir.path().join("old_proj");
        let new_dir = dir.path().join("new_proj");
        fs::create_dir_all(&new_dir).unwrap();
        let new_dir = new_dir.canonicalize().unwrap();
        let a_new = new_dir.join("a.tb");
        let b_new = new_dir.join("b.tb");
        fs::write(&a_new, "{}").unwrap();
        fs::write(&b_new, "{}").unwrap();

        let empty_dir = dir.path().join("empty_proj");
        fs::create_dir_all(&empty_dir).unwrap();
        let denied_dir = dir.path().join("denied_proj");
        fs::create_dir_all(&denied_dir).unwrap();
        fs::set_permissions(&denied_dir, fs::Permissions::from_mode(0o000)).unwrap();

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::preferences::load(dir.path().join("settings.json"), cx).unwrap();
            let mut prefs = Preferences::default();
            prefs.project_folders.push(old_dir.clone());
            cx.set_global(prefs);

            #[cfg(not(all(target_os = "macos", feature = "mac-app-store")))]
            {
                let mut harness = crate::bookmarks::TestBookmarkStore::new();
                harness.register_bookmark(old_dir.clone(), new_dir.clone());
                cx.set_global(harness);
            }
        });

        // Distinguish permission-denied folder from genuinely empty folder.
        assert_eq!(
            scan_project_notebooks(&empty_dir),
            ProjectScanOutcome::Ready(Vec::new())
        );
        let denied_scan = scan_project_notebooks(&denied_dir);
        fs::set_permissions(&denied_dir, fs::Permissions::from_mode(0o755)).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            assert!(matches!(denied_scan, ProjectScanOutcome::AccessDenied(_)));
        }

        #[cfg(not(all(target_os = "macos", feature = "mac-app-store")))]
        {
            let saved = WorkspaceState {
                open_tabs: vec![
                    SavedTab {
                        path: Some(old_dir.join("a.tb")),
                        project: Some(old_dir.clone()),
                        remote: None,
                    },
                    SavedTab {
                        path: Some(old_dir.join("b.tb")),
                        project: Some(old_dir.clone()),
                        remote: None,
                    },
                ],
                active_tab_path: Some(old_dir.join("b.tb")),
                active_project: Some(old_dir.clone()),
                collapsed_projects: vec![old_dir.clone()],
                ..WorkspaceState::default()
            };

            let win = cx.open_window(size(px(900.), px(600.)), |w, cx| {
                Workspace::new_restored_offline(saved, w, cx)
            });

            win.update(cx, |ws, w, cx| {
                // Both tabs, active tab selection, active project, collapsed set, and remembered
                // project folders must all have migrated from old_dir -> new_dir.
                assert_eq!(ws.tabs.len(), 2);
                assert!(same_notebook_path(
                    ws.tabs[0].notebook.read(cx).path.as_deref(),
                    &a_new
                ));
                assert!(same_notebook_path(
                    ws.tabs[1].notebook.read(cx).path.as_deref(),
                    &b_new
                ));
                assert_eq!(ws.active, 1);
                assert_eq!(ws.active_project.as_deref(), Some(new_dir.as_path()));
                assert!(ws.collapsed_projects.contains(&new_dir));
                assert!(!ws.collapsed_projects.contains(&old_dir));
                assert_eq!(
                    Preferences::current(cx).project_folders,
                    vec![new_dir.clone()]
                );

                // Security-scoped resource is active once and stays active until the last tab AND project release it.
                assert_eq!(
                    cx.global::<crate::bookmarks::TestBookmarkStore>()
                        .active_scope_count(),
                    1
                );

                // Closing tab 0 leaves tab 1 + project holding the scope.
                let first = ws.tabs[0].notebook.clone();
                ws.finish_tab_closed(&first, w, cx);
                assert_eq!(ws.tabs.len(), 1);
                assert_eq!(
                    cx.global::<crate::bookmarks::TestBookmarkStore>()
                        .active_scope_count(),
                    1
                );

                // Removing project folder while tab 1 still uses it keeps the scope alive via tab 1.
                ws.remove_project_folder(new_dir.clone(), cx);
                assert_eq!(
                    cx.global::<crate::bookmarks::TestBookmarkStore>()
                        .active_scope_count(),
                    1
                );

                // Dropping the final tab referencing new_dir releases the security-scoped resource.
                ws.tabs[0]._file_scope = None;
                ws.tabs[0]._project_scope = None;
                assert_eq!(
                    cx.global::<crate::bookmarks::TestBookmarkStore>()
                        .active_scope_count(),
                    0
                );
            })
            .unwrap();
        }
    }

    #[cfg(not(all(target_os = "macos", feature = "mac-app-store")))]
    #[gpui_kit::test]
    fn save_as_within_same_project_swaps_file_scope_guard_independently(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        let file_a = proj.join("a.tb");
        let file_b = proj.join("b.tb");
        fs::write(&file_a, "{}").unwrap();
        fs::write(&file_b, "{}").unwrap();

        cx.update(|cx| {
            gpui_kit::init(cx);
            let mut prefs = Preferences::default();
            prefs.project_folders.push(proj.clone());
            cx.set_global(prefs);
            let mut harness = crate::bookmarks::TestBookmarkStore::new();
            harness.register_bookmark(proj.clone(), proj.clone());
            harness.register_bookmark(file_a.clone(), file_a.clone());
            harness.register_bookmark(file_b.clone(), file_b.clone());
            cx.set_global(harness);
        });

        let saved = WorkspaceState {
            open_tabs: vec![SavedTab {
                path: Some(file_a.clone()),
                project: Some(proj.clone()),
                remote: None,
            }],
            active_project: Some(proj.clone()),
            ..WorkspaceState::default()
        };
        let win = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_restored_offline(saved, w, cx)
        });
        win.update(cx, |ws, w, cx| {
            // Both project root and file_a are actively scoped.
            assert_eq!(
                cx.global::<crate::bookmarks::TestBookmarkStore>()
                    .active_scope_count(),
                2
            );
            assert!(
                cx.global::<crate::bookmarks::TestBookmarkStore>()
                    .stops()
                    .lock()
                    .unwrap()
                    .is_empty()
            );

            // Simulate Save As from file_a -> file_b within the SAME project.
            let book = ws.tabs[0].notebook.clone();
            book.update(cx, |book, _| {
                book.path = Some(file_b.clone());
            });
            ws.sync_tab_project(&book, Some(proj.clone()), w, cx);

            // file_a's file guard MUST have been released, file_b's acquired, and proj retained!
            let harness = cx.global::<crate::bookmarks::TestBookmarkStore>();
            assert_eq!(
                harness.stops().lock().unwrap().as_slice(),
                std::slice::from_ref(&file_a)
            );
            assert!(harness.starts().lock().unwrap().contains(&file_b));
            assert_eq!(harness.active_scope_count(), 2);
        })
        .unwrap();
    }

    #[cfg(not(all(target_os = "macos", feature = "mac-app-store")))]
    #[gpui_kit::test]
    fn bookmark_renewal_failure_keeps_session_working_without_persisting_unbookmarked_paths(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let old_dir = dir.path().join("old_proj");
        let new_dir = dir.path().join("new_proj");
        fs::create_dir_all(&new_dir).unwrap();
        let a_new = new_dir.join("a.tb");
        let b_new = new_dir.join("b.tb");
        fs::write(&a_new, "{}").unwrap();
        fs::write(&b_new, "{}").unwrap();

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::preferences::load(dir.path().join("settings.json"), cx).unwrap();
            let mut prefs = Preferences::default();
            prefs.project_folders.push(old_dir.clone());
            cx.set_global(prefs);

            let mut harness = crate::bookmarks::TestBookmarkStore::new();
            harness.register_bookmark(old_dir.clone(), new_dir.clone());
            // Explicitly simulate renewal failure on the renamed bookmark!
            harness.set_fail_all_renewals(true);
            cx.set_global(harness);
        });

        let saved = WorkspaceState {
            open_tabs: vec![
                SavedTab {
                    path: Some(old_dir.join("a.tb")),
                    project: Some(old_dir.clone()),
                    remote: None,
                },
                SavedTab {
                    path: Some(old_dir.join("b.tb")),
                    project: Some(old_dir.clone()),
                    remote: None,
                },
            ],
            active_tab_path: Some(old_dir.join("b.tb")),
            active_project: Some(old_dir.clone()),
            ..WorkspaceState::default()
        };

        let win = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_restored_offline(saved, w, cx)
        });

        win.update(cx, |ws, _, cx| {
            // In-memory session resolves both tabs and holds the active scope via session alias!
            assert_eq!(ws.tabs.len(), 2);
            assert!(same_notebook_path(
                ws.tabs[0].notebook.read(cx).path.as_deref(),
                &a_new
            ));
            assert!(same_notebook_path(
                ws.tabs[1].notebook.read(cx).path.as_deref(),
                &b_new
            ));
            assert_eq!(
                cx.global::<crate::bookmarks::TestBookmarkStore>()
                    .active_scope_count(),
                1
            );

            // Because renewal failed, Preferences and persisted WorkspaceState MUST keep old_dir
            // (which still has the working bookmark on disk) rather than persisting unbookmarked new_dir!
            assert_eq!(
                Preferences::current(cx).project_folders,
                vec![old_dir.clone()]
            );
            let snap = ws.snapshot_state(cx);
            assert_eq!(snap.active_project, Some(old_dir.clone()));
            assert_eq!(snap.open_tabs[0].path, Some(old_dir.join("a.tb")));
            assert_eq!(snap.open_tabs[1].path, Some(old_dir.join("b.tb")));
            assert_eq!(snap.active_tab_path, Some(old_dir.join("b.tb")));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn typing_during_close_after_draft_cancels_workspace_closing_window(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(crate::Quitting(true));
        });
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("demo.tb");
        fs::write(&file, "{}").unwrap();
        let saved = WorkspaceState {
            open_tabs: vec![SavedTab {
                path: Some(file.clone()),
                project: None,
                remote: None,
            }],
            ..WorkspaceState::default()
        };
        let win = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_restored_offline(saved, w, cx)
        });
        win.update(cx, |ws, w, cx| {
            ws.closing_window = true;
            ws.tabs[0].notebook.update(cx, |book, cx| {
                let mut snap = crate::notebook::tests::state(1, "x = 1");
                snap.path = Some(file.clone());
                book.receive(snap, w, cx);
                book.enter_now("cell", false, false, w, cx);
                book.arm_close_after_draft_for_test();
                // User types a new edit while Save & Close is waiting on draft flush.
                book.fields["cell"].input.update(cx, |input, cx| {
                    input.set_value("x = 2", w, cx);
                    cx.emit(gpui_kit::component::input::InputEvent::Change);
                });
            });
        })
        .unwrap();
        cx.run_until_parked();
        win.update(cx, |ws, _, cx| {
            assert!(
                !ws.closing_window,
                "typing during Save & Close must cancel Workspace::closing_window"
            );
            assert!(!cx.global::<crate::Quitting>().0);
            assert!(!ws.tabs[0].notebook.read(cx).is_close_after_draft_for_test());
        })
        .unwrap();
    }

    #[cfg(not(all(target_os = "macos", feature = "mac-app-store")))]
    #[gpui_kit::test]
    fn explicit_launch_path_skips_historical_relocation_and_distinct_tabs_do_not_collapse(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path_p = root.join("demo.tb");
        let path_q = root.join("moved.tb");
        fs::write(&path_p, "{}").unwrap();
        fs::write(&path_q, "{}").unwrap();

        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(Preferences::default());
            let mut harness = crate::bookmarks::TestBookmarkStore::new();
            // Historical bookmark P -> Q whose renewal fails.
            harness.register_bookmark(path_p.clone(), path_q.clone());
            harness.set_fail_all_renewals(true);
            cx.set_global(harness);
        });

        // Restored saved tab was at P (resolves to Q with failed renewal), while Finder also
        // explicitly launches replacement file P with a pre-acquired scope guard!
        let (launch_p, launch_guard) = cx.update(|cx| {
            crate::bookmarks::record(&path_p, cx);
            crate::bookmarks::acquire_explicit(&path_p, cx)
        });
        assert_eq!(launch_p, path_p);
        assert!(launch_guard.is_some());

        // Reset harness to simulate saved tab restoring Q first (P -> Q renewal failed), then
        // user later bookmarking replacement file P and opening it as a second tab!
        cx.update(|cx| {
            let mut harness = crate::bookmarks::TestBookmarkStore::new();
            harness.register_bookmark(path_p.clone(), path_q.clone());
            harness.set_fail_all_renewals(true);
            cx.set_global(harness);
        });
        let saved = WorkspaceState {
            open_tabs: vec![SavedTab {
                path: Some(path_p.clone()),
                project: None,
                remote: None,
            }],
            active_tab_path: Some(path_p.clone()),
            ..WorkspaceState::default()
        };
        let win = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_restored_offline(saved, w, cx)
        });
        win.update(cx, |ws, w, cx| {
            // Tab 0 restored P -> Q.
            assert_eq!(ws.tabs.len(), 1);
            assert!(same_notebook_path(
                ws.tabs[0].notebook.read(cx).path.as_deref(),
                &path_q
            ));
            // Now user bookmarks replacement file at P and opens it explicitly.
            crate::bookmarks::record(&path_p, cx);
            let (explicit_p, guard_p) = crate::bookmarks::acquire_explicit(&path_p, cx);
            assert_eq!(explicit_p, path_p);
            ws.open_path_in_tab_with_scope(explicit_p, None, guard_p, true, w, cx);
            assert_eq!(ws.tabs.len(), 2);
            assert!(same_notebook_path(
                ws.tabs[0].notebook.read(cx).path.as_deref(),
                &path_q
            ));
            assert!(same_notebook_path(
                ws.tabs[1].notebook.read(cx).path.as_deref(),
                &path_p
            ));

            // Snapshotting workspace MUST NOT collapse both tabs to path P!
            let snap = ws.snapshot_state(cx);
            assert_eq!(snap.open_tabs.len(), 2);
            assert_eq!(snap.open_tabs[0].path, Some(path_q.clone()));
            assert_eq!(snap.open_tabs[1].path, Some(path_p.clone()));
            assert_ne!(snap.open_tabs[0].path, snap.open_tabs[1].path);
        })
        .unwrap();

        // Also verify Workspace::new_restored_offline_with_launch_paths NEVER re-runs
        // historical relocation on an explicit LaunchPath even when saved tabs restore a
        // relocated folder right before the launch_paths loop!
        let old_dir = root.join("old_launch");
        let new_dir = root.join("new_launch");
        fs::create_dir_all(&old_dir).unwrap();
        fs::create_dir_all(&new_dir).unwrap();
        let saved_sibling = new_dir.join("sibling.tb");
        let explicit_new_at_old = old_dir.join("picked.tb");
        let relocated_picked = new_dir.join("picked.tb");
        fs::write(&saved_sibling, "{}").unwrap();
        fs::write(&explicit_new_at_old, "{}").unwrap();
        fs::write(&relocated_picked, "{}").unwrap();

        let launch_item = cx.update(|cx| {
            let mut harness = crate::bookmarks::TestBookmarkStore::new();
            harness.register_bookmark(old_dir.clone(), new_dir.clone());
            harness.set_fail_persist(true);
            cx.set_global(harness);
            crate::bookmarks::record(&explicit_new_at_old, cx);
            let (resolved, scope) = crate::bookmarks::acquire_explicit(&explicit_new_at_old, cx);
            assert_eq!(resolved, explicit_new_at_old);
            LaunchPath {
                path: resolved,
                scope,
                explicit: true,
                deferred_cold_launch: false,
            }
        });
        let saved_with_relocated_sibling = WorkspaceState {
            open_tabs: vec![SavedTab {
                path: Some(old_dir.join("sibling.tb")),
                project: None,
                remote: None,
            }],
            ..WorkspaceState::default()
        };
        let win2 = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_restored_offline_with_launch_paths(
                saved_with_relocated_sibling,
                vec![launch_item],
                w,
                cx,
            )
        });
        win2.update(cx, |ws, _, cx| {
            assert_eq!(ws.tabs.len(), 2);
            assert!(same_notebook_path(
                ws.tabs[0].notebook.read(cx).path.as_deref(),
                &saved_sibling
            ));
            assert!(
                same_notebook_path(
                    ws.tabs[1].notebook.read(cx).path.as_deref(),
                    &explicit_new_at_old
                ),
                "explicit launch path must not be redirected to relocated_picked"
            );
            assert!(ws.tabs[1]._file_scope.is_some());
        })
        .unwrap();
    }

    #[cfg(not(all(target_os = "macos", feature = "mac-app-store")))]
    #[gpui_kit::test]
    fn restoring_two_renamed_store_notebooks_in_chain_preserves_both_tabs(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let proj_a = root.join("proj_a");
        let proj_b = root.join("proj_b");
        let proj_c = root.join("proj_c");
        // On disk after rename chain (B -> C, A -> B): B.tb and C.tb exist (A.tb does not),
        // and proj_b and proj_c exist (proj_a does not).
        fs::create_dir_all(&proj_b).unwrap();
        fs::create_dir_all(&proj_c).unwrap();
        let file_a = root.join("A.tb");
        let file_b = root.join("B.tb");
        let file_c = root.join("C.tb");
        fs::write(&file_b, "{}").unwrap();
        fs::write(&file_c, "{}").unwrap();

        cx.update(|cx| {
            gpui_kit::init(cx);
            let prefs = Preferences {
                project_folders: vec![proj_a.clone(), proj_b.clone()],
                ..Default::default()
            };
            cx.set_global(prefs);

            let mut harness = crate::bookmarks::TestBookmarkStore::new();
            // Rename chain for tabs: B.tb -> C.tb, A.tb -> B.tb
            harness.register_bookmark(file_a.clone(), file_b.clone());
            harness.register_bookmark(file_b.clone(), file_c.clone());
            // Rename chain for project folders: proj_b -> proj_c, proj_a -> proj_b
            harness.register_bookmark(proj_a.clone(), proj_b.clone());
            harness.register_bookmark(proj_b.clone(), proj_c.clone());
            cx.set_global(harness);
        });

        let saved = WorkspaceState {
            open_tabs: vec![
                SavedTab {
                    path: Some(file_a.clone()),
                    project: None,
                    remote: None,
                },
                SavedTab {
                    path: Some(file_b.clone()),
                    project: None,
                    remote: None,
                },
            ],
            active_tab_path: Some(file_b.clone()),
            active_project: Some(proj_b.clone()),
            collapsed_projects: vec![proj_a.clone(), proj_b.clone()],
            ..WorkspaceState::default()
        };

        let win = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_restored_offline(saved, w, cx)
        });

        win.update(cx, |ws, _, cx| {
            assert_eq!(
                ws.tabs.len(),
                2,
                "restoring [A.tb, B.tb] after B->C, A->B rename chain must keep BOTH tabs"
            );
            assert!(same_notebook_path(
                ws.tabs[0].notebook.read(cx).path.as_deref(),
                &file_b
            ));
            assert!(same_notebook_path(
                ws.tabs[1].notebook.read(cx).path.as_deref(),
                &file_c
            ));
            assert!(ws.tabs[0]._file_scope.is_some());
            assert!(ws.tabs[1]._file_scope.is_some());
            assert_eq!(ws.active, 1, "active_tab_path B.tb must resolve to C.tb");
            assert!(ws.collapsed_projects.contains(&proj_b));
            assert!(ws.collapsed_projects.contains(&proj_c));
            assert_eq!(
                Preferences::current(cx).project_folders,
                vec![proj_b.clone(), proj_c.clone()]
            );

            // Persisted bookmark table must have been committed atomically with B, C, proj_b, proj_c.
            let harness = cx.global::<crate::bookmarks::TestBookmarkStore>();
            assert_eq!(harness.persisted_entries().get(&file_b), Some(&file_b));
            assert_eq!(harness.persisted_entries().get(&file_c), Some(&file_c));
            assert!(!harness.persisted_entries().contains_key(&file_a));
            assert_eq!(harness.persisted_entries().get(&proj_b), Some(&proj_b));
            assert_eq!(harness.persisted_entries().get(&proj_c), Some(&proj_c));
            assert!(!harness.persisted_entries().contains_key(&proj_a));

            let snap = ws.snapshot_state(cx);
            assert_eq!(snap.open_tabs.len(), 2);
            assert_eq!(snap.open_tabs[0].path, Some(file_b.clone()));
            assert_eq!(snap.open_tabs[1].path, Some(file_c.clone()));
            assert_eq!(snap.active_tab_path, Some(file_c.clone()));
        })
        .unwrap();

        // Also test project-scoped notebooks in a renamed folder chain (proj_b -> proj_c, proj_a -> proj_b)!
        let n1_b = proj_b.join("n1.tb");
        let n2_c = proj_c.join("n2.tb");
        fs::write(&n1_b, "{}").unwrap();
        fs::write(&n2_c, "{}").unwrap();
        cx.update(|cx| {
            let prefs = Preferences {
                project_folders: vec![proj_a.clone(), proj_b.clone()],
                ..Default::default()
            };
            cx.set_global(prefs);

            let mut harness = crate::bookmarks::TestBookmarkStore::new();
            harness.register_bookmark(proj_a.clone(), proj_b.clone());
            harness.register_bookmark(proj_b.clone(), proj_c.clone());
            cx.set_global(harness);
        });
        let saved_folders = WorkspaceState {
            open_tabs: vec![
                SavedTab {
                    path: Some(proj_a.join("n1.tb")),
                    project: Some(proj_a.clone()),
                    remote: None,
                },
                SavedTab {
                    path: Some(proj_b.join("n2.tb")),
                    project: Some(proj_b.clone()),
                    remote: None,
                },
            ],
            active_tab_path: Some(proj_b.join("n2.tb")),
            active_project: Some(proj_b.clone()),
            ..WorkspaceState::default()
        };
        let win_folders = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_restored_offline(saved_folders, w, cx)
        });
        win_folders
            .update(cx, |ws, _, cx| {
                assert_eq!(ws.tabs.len(), 2);
                assert!(same_notebook_path(
                    ws.tabs[0].notebook.read(cx).path.as_deref(),
                    &n1_b
                ));
                assert!(same_notebook_path(
                    ws.tabs[1].notebook.read(cx).path.as_deref(),
                    &n2_c
                ));
                assert_eq!(ws.tabs[0].project.as_deref(), Some(proj_b.as_path()));
                assert_eq!(ws.tabs[1].project.as_deref(), Some(proj_c.as_path()));
                assert_eq!(ws.active, 1);
                assert_eq!(ws.active_project.as_deref(), Some(proj_c.as_path()));
            })
            .unwrap();

        // Also verify persist failure preserves originals while still opening BOTH tabs!
        cx.update(|cx| {
            let prefs = Preferences {
                project_folders: vec![proj_a.clone(), proj_b.clone()],
                ..Default::default()
            };
            cx.set_global(prefs);

            let mut harness = crate::bookmarks::TestBookmarkStore::new();
            harness.register_bookmark(file_a.clone(), file_b.clone());
            harness.register_bookmark(file_b.clone(), file_c.clone());
            harness.register_bookmark(proj_a.clone(), proj_b.clone());
            harness.register_bookmark(proj_b.clone(), proj_c.clone());
            harness.set_fail_persist(true);
            cx.set_global(harness);
        });
        let saved_fail = WorkspaceState {
            open_tabs: vec![
                SavedTab {
                    path: Some(file_a.clone()),
                    project: None,
                    remote: None,
                },
                SavedTab {
                    path: Some(file_b.clone()),
                    project: None,
                    remote: None,
                },
            ],
            active_tab_path: Some(file_a.clone()),
            active_project: Some(proj_a.clone()),
            ..WorkspaceState::default()
        };
        let win_fail = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_restored_offline(saved_fail, w, cx)
        });
        win_fail
            .update(cx, |ws, _, cx| {
                assert_eq!(ws.tabs.len(), 2);
                assert!(same_notebook_path(
                    ws.tabs[0].notebook.read(cx).path.as_deref(),
                    &file_b
                ));
                assert!(same_notebook_path(
                    ws.tabs[1].notebook.read(cx).path.as_deref(),
                    &file_c
                ));
                assert_eq!(ws.active, 0, "active_tab_path A.tb must resolve to B.tb");

                // Original persisted bookmark entries preserved untouched when persistence fails!
                let harness = cx.global::<crate::bookmarks::TestBookmarkStore>();
                assert_eq!(harness.persisted_entries().get(&file_a), Some(&file_b));
                assert_eq!(harness.persisted_entries().get(&file_b), Some(&file_c));
                let snap = ws.snapshot_state(cx);
                assert_eq!(snap.open_tabs[0].path, Some(file_a.clone()));
                assert_eq!(snap.open_tabs[1].path, Some(file_b.clone()));
            })
            .unwrap();
    }

    #[cfg(not(all(target_os = "macos", feature = "mac-app-store")))]
    #[gpui_kit::test]
    fn workspace_batch_rename_post_replace_dir_fsync_failure_saves_migrated_paths_and_survives_restart(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store_path = root.join("bookmarks.json");
        let file_a = root.join("A.tb");
        let file_b = root.join("B.tb");
        let file_c = root.join("C.tb");
        fs::write(&file_b, "{}").unwrap();
        fs::write(&file_c, "{}").unwrap();

        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(Preferences::default());
            let mut harness =
                crate::bookmarks::TestBookmarkStore::with_storage_path(store_path.clone());
            harness.register_bookmark(file_a.clone(), file_b.clone());
            harness.register_bookmark(file_b.clone(), file_c.clone());
            harness.write_initial_storage();
            cx.set_global(harness);
        });

        let saved = WorkspaceState {
            open_tabs: vec![
                SavedTab {
                    path: Some(file_a.clone()),
                    project: None,
                    remote: None,
                },
                SavedTab {
                    path: Some(file_b.clone()),
                    project: None,
                    remote: None,
                },
            ],
            active_tab_path: Some(file_b.clone()),
            ..WorkspaceState::default()
        };

        // Inject a post-replace parent-directory `sync_all()` failure (`replaced == true`).
        crate::persistence::inject_save_fault(
            store_path.clone(),
            crate::persistence::SaveFault::PostReplaceDirSync,
        );

        let win = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_restored_offline(saved, w, cx)
        });

        let persisted_after_sync_err = win
            .update(cx, |ws, _, cx| {
                assert_eq!(ws.tabs.len(), 2);
                assert!(same_notebook_path(
                    ws.tabs[0].notebook.read(cx).path.as_deref(),
                    &file_b
                ));
                assert!(same_notebook_path(
                    ws.tabs[1].notebook.read(cx).path.as_deref(),
                    &file_c
                ));
                let harness = cx.global::<crate::bookmarks::TestBookmarkStore>();
                assert!(
                    harness
                        .last_durability_error()
                        .is_some_and(|e| e.contains("parent directory sync failed")),
                    "post-replace dir-fsync failure must be reported separately"
                );
                assert_eq!(harness.persisted_entries().get(&file_b), Some(&file_b));
                assert_eq!(harness.persisted_entries().get(&file_c), Some(&file_c));
                assert!(!harness.persisted_entries().contains_key(&file_a));

                // Workspace state MUST persist migrated paths [B, C] matching the replaced
                // bookmark file on disk so a restart never loses C!
                let snap = ws.snapshot_state(cx);
                assert_eq!(snap.open_tabs.len(), 2);
                assert_eq!(snap.open_tabs[0].path, Some(file_b.clone()));
                assert_eq!(snap.open_tabs[1].path, Some(file_c.clone()));
                assert_eq!(snap.active_tab_path, Some(file_c.clone()));
                snap
            })
            .unwrap();

        // Simulate full app restart reloading bookmarks + workspace from disk!
        cx.update(|cx| {
            let reloaded = crate::bookmarks::TestBookmarkStore::from_storage_path(store_path);
            assert_eq!(reloaded.persisted_entries().get(&file_b), Some(&file_b));
            assert_eq!(reloaded.persisted_entries().get(&file_c), Some(&file_c));
            assert!(!reloaded.persisted_entries().contains_key(&file_a));
            cx.set_global(reloaded);
        });
        let win_restarted = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_restored_offline(persisted_after_sync_err, w, cx)
        });
        win_restarted
            .update(cx, |ws, _, cx| {
                assert_eq!(ws.tabs.len(), 2, "restart must restore BOTH B.tb and C.tb");
                assert!(same_notebook_path(
                    ws.tabs[0].notebook.read(cx).path.as_deref(),
                    &file_b
                ));
                assert!(same_notebook_path(
                    ws.tabs[1].notebook.read(cx).path.as_deref(),
                    &file_c
                ));
                assert!(ws.tabs[0]._file_scope.is_some());
                assert!(ws.tabs[1]._file_scope.is_some());
                assert_eq!(ws.active, 1);
            })
            .unwrap();
    }

    #[cfg(not(all(target_os = "macos", feature = "mac-app-store")))]
    #[gpui_kit::test]
    fn failed_bookmark_persistence_in_rename_chain_keeps_all_project_folders_accessible_and_searchable(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let proj_a = root.join("proj_a");
        let proj_b = root.join("proj_b");
        let proj_c = root.join("proj_c");
        fs::create_dir_all(&proj_b).unwrap();
        fs::create_dir_all(&proj_c).unwrap();
        let nb_b = proj_b.join("from_a_now_b.tb");
        let nb_c = proj_c.join("from_b_now_c.tb");
        fs::write(&nb_b, "{}").unwrap();
        fs::write(&nb_c, "{}").unwrap();

        cx.update(|cx| {
            gpui_kit::init(cx);
            let prefs = Preferences {
                project_folders: vec![proj_a.clone(), proj_b.clone()],
                ..Default::default()
            };
            cx.set_global(prefs);

            let mut harness = crate::bookmarks::TestBookmarkStore::new();
            // Rename chain: B -> C, A -> B while bookmark persistence fails!
            harness.register_bookmark(proj_a.clone(), proj_b.clone());
            harness.register_bookmark(proj_b.clone(), proj_c.clone());
            harness.set_fail_persist(true);
            cx.set_global(harness);
        });

        let saved = WorkspaceState::default();
        let win = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_restored_offline(saved, w, cx)
        });

        win.update(cx, |ws, w, cx| {
            // Persisted Preferences MUST still retain original identities [A, B] until
            // bookmark migration succeeds on disk.
            assert_eq!(
                Preferences::current(cx).project_folders,
                vec![proj_a.clone(), proj_b.clone()]
            );

            // Live project list MUST expose BOTH resolved folders [B, C], never collapsing both to B!
            assert_eq!(ws.projects(cx), vec![proj_b.clone(), proj_c.clone()]);

            // BOTH B and C MUST keep live security-scoped access handles (neither dropped!).
            let harness = cx.global::<crate::bookmarks::TestBookmarkStore>();
            assert_eq!(
                harness.active_scope_count(),
                2,
                "both resolved project folders B and C must retain live access scopes"
            );
            assert!(
                harness.stops().lock().unwrap().is_empty(),
                "C's security-scoped handle must not be dropped during ensure_project_bookmarks"
            );

            // Command palette discovery (`all_discovered_files`) MUST find notebooks in BOTH B and C
            // even across repeated calls!
            for _ in 0..2 {
                let discovered = ws.all_discovered_files(cx);
                assert!(
                    discovered
                        .iter()
                        .any(|(r, p)| r == &proj_b && same_notebook_path(Some(p.as_path()), &nb_b)),
                    "expected notebook in proj_b, got {discovered:?}"
                );
                assert!(
                    discovered
                        .iter()
                        .any(|(r, p)| r == &proj_c && same_notebook_path(Some(p.as_path()), &nb_c)),
                    "expected notebook in proj_c (must not be hidden!), got {discovered:?}"
                );
                assert_eq!(
                    cx.global::<crate::bookmarks::TestBookmarkStore>()
                        .active_scope_count(),
                    2
                );
                assert_eq!(
                    Preferences::current(cx).project_folders,
                    vec![proj_a.clone(), proj_b.clone()]
                );
            }

            // Opening C/from_b_now_c.tb binds its live project root to C while persisting as B!
            ws.open_path_in_tab(nb_c.clone(), None, w, cx);
            assert_eq!(ws.active_project.as_deref(), Some(proj_c.as_path()));
            let snap = ws.snapshot_state(cx);
            assert_eq!(snap.active_project, Some(proj_b.clone()));
            assert_eq!(snap.open_tabs[0].path, Some(proj_b.join("from_b_now_c.tb")));
        })
        .unwrap();

        // Open a SECOND window (Cmd-N -> `Workspace::new_offline(None, ...)`) while bookmark
        // persistence is STILL failing! Window 2 MUST share the persisted->live project mapping,
        // expose BOTH B and C, find notebooks in BOTH B and C, and hold its own independent
        // security-scoped access handles for BOTH B and C!
        let win2 = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_offline(None, w, cx)
        });
        win2.update(cx, |ws2, w, cx| {
            assert_eq!(
                Preferences::current(cx).project_folders,
                vec![proj_a.clone(), proj_b.clone()]
            );
            assert_eq!(
                ws2.projects(cx),
                vec![proj_b.clone(), proj_c.clone()],
                "second window must expose BOTH renamed folders B and C (never collapsing both to B)"
            );
            assert!(
                ws2.project_scopes.contains_key(&proj_b) && ws2.project_scopes.contains_key(&proj_c),
                "second window must acquire its own security-scoped handles for BOTH B and C"
            );

            let discovered_win2 = ws2.all_discovered_files(cx);
            assert!(
                discovered_win2
                    .iter()
                    .any(|(r, p)| r == &proj_b && same_notebook_path(Some(p.as_path()), &nb_b)),
                "second window must discover notebook in proj_b, got {discovered_win2:?}"
            );
            assert!(
                discovered_win2
                    .iter()
                    .any(|(r, p)| r == &proj_c && same_notebook_path(Some(p.as_path()), &nb_c)),
                "second window must discover notebook in proj_c (must not be hidden!), got {discovered_win2:?}"
            );

            // Opening a file inside C from Window 2 also binds its live project root to C!
            ws2.open_path_in_tab(nb_c.clone(), None, w, cx);
            assert_eq!(ws2.active_project.as_deref(), Some(proj_c.as_path()));
        })
        .unwrap();

        // Dropping Window 1's own security-scoped handles must NOT drop Window 2's handles:
        // both B and C remain live and active via Window 2's separate ScopeGuards!
        win.update(cx, |ws1, _, cx| {
            ws1.project_scopes.clear();
            ws1.tabs.clear();
            let harness = cx.global::<crate::bookmarks::TestBookmarkStore>();
            assert_eq!(
                harness.active_scope_count(),
                2,
                "Window 2 must still hold live scopes for BOTH B and C after Window 1 releases its scopes"
            );
            assert!(
                harness.stops().lock().unwrap().is_empty(),
                "neither B nor C may stop while Window 2 still holds its own ScopeGuards"
            );
        })
        .unwrap();

        // Once bookmark persistence recovers and both B and C are recorded, migration persists
        // Preferences cleanly to [B, C] across windows while keeping both folders live!
        win2.update(cx, |ws2, _, cx| {
            cx.global_mut::<crate::bookmarks::TestBookmarkStore>()
                .set_fail_persist(false);
            crate::bookmarks::record(&proj_b, cx);
            crate::bookmarks::record(&proj_c, cx);
            let discovered_after = ws2.all_discovered_files(cx);
            assert_eq!(
                Preferences::current(cx).project_folders,
                vec![proj_b.clone(), proj_c.clone()]
            );
            assert_eq!(ws2.projects(cx), vec![proj_b.clone(), proj_c.clone()]);
            assert!(
                discovered_after
                    .iter()
                    .any(|(r, p)| r == &proj_c && same_notebook_path(Some(p.as_path()), &nb_c))
            );
        })
        .unwrap();
    }

    #[cfg(not(all(target_os = "macos", feature = "mac-app-store")))]
    #[gpui_kit::test]
    fn failed_project_removal_preserves_shared_rename_mapping_and_scopes_across_windows(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let proj_a = root.join("proj_a");
        let proj_b = root.join("proj_b");
        let proj_c = root.join("proj_c");
        fs::create_dir_all(&proj_b).unwrap();
        fs::create_dir_all(&proj_c).unwrap();
        let nb_b = proj_b.join("from_a_now_b.tb");
        let nb_c = proj_c.join("from_b_now_c.tb");
        fs::write(&nb_b, "{}").unwrap();
        fs::write(&nb_c, "{}").unwrap();

        let writable_settings_file = root.join("settings.json");

        cx.update(|cx| {
            gpui_kit::init(cx);
            // Set PreferencesFile without calling `load` (load would fail reading a dir):
            // create an initial file, load it, then replace it with a directory so save fails!
            crate::preferences::load(writable_settings_file.clone(), cx).unwrap();
            let prefs = Preferences {
                project_folders: vec![proj_a.clone(), proj_b.clone()],
                ..Default::default()
            };
            prefs.save(cx).unwrap();
            // Now replace `settings.json` with a directory so subsequent `save()` writes fail.
            fs::remove_file(&writable_settings_file).unwrap();
            fs::create_dir_all(&writable_settings_file).unwrap();

            let mut harness = crate::bookmarks::TestBookmarkStore::new();
            // Rename chain: A -> B, B -> C while BOTH bookmark and preference writes fail!
            harness.register_bookmark(proj_a.clone(), proj_b.clone());
            harness.register_bookmark(proj_b.clone(), proj_c.clone());
            harness.set_fail_persist(true);
            cx.set_global(harness);
        });

        let win1 = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_restored_offline(WorkspaceState::default(), w, cx)
        });
        let win2 = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_offline(None, w, cx)
        });

        // Sanity check: both windows resolve A -> B, B -> C and hold their own scopes.
        win2.update(cx, |ws2, _, cx| {
            assert_eq!(
                Preferences::current(cx).project_folders,
                vec![proj_a.clone(), proj_b.clone()]
            );
            assert_eq!(ws2.projects(cx), vec![proj_b.clone(), proj_c.clone()]);
            assert_eq!(resolved_project_folder(&proj_a, cx), Some(proj_b.clone()));
            assert_eq!(resolved_project_folder(&proj_b, cx), Some(proj_c.clone()));
            assert!(ws2.project_scopes.contains_key(&proj_b));
            assert!(ws2.project_scopes.contains_key(&proj_c));

            // 1. Remove C in Window 2 while preference write fails -> MUST NOT delete shared
            //    `B -> C` mapping, MUST NOT drop Window 2's scope for C, and MUST keep both
            //    persisted keys intact!
            ws2.remove_project_folder(proj_c.clone(), cx);
            assert_eq!(
                Preferences::current(cx).project_folders,
                vec![proj_a.clone(), proj_b.clone()],
                "failed preference save must leave persisted project_folders untouched"
            );
            assert_eq!(
                resolved_project_folder(&proj_b, cx),
                Some(proj_c.clone()),
                "failed project removal must NOT delete shared B -> C mapping"
            );
            assert_eq!(
                resolved_project_folder(&proj_a, cx),
                Some(proj_b.clone()),
                "failed project removal must preserve shared A -> B mapping"
            );
            assert!(
                ws2.project_scopes.contains_key(&proj_c),
                "failed project removal must NOT release Window 2's security-scoped reference for C"
            );
            assert!(
                cx.global::<crate::bookmarks::TestBookmarkStore>()
                    .stops()
                    .lock()
                    .unwrap()
                    .is_empty(),
                "failed project removal must not stop security-scoped access"
            );
            assert_eq!(
                ws2.projects(cx),
                vec![proj_b.clone(), proj_c.clone()],
                "Window 2 must still expose both B and C after failed removal"
            );
            assert!(
                ws2.active_notebook()
                    .read(cx)
                    .message
                    .as_deref()
                    .is_some_and(|m| m.contains("Could not remove project folder")),
                "failed removal should surface an error message"
            );
        })
        .unwrap();

        // Window 1 MUST also keep seeing BOTH B and C and discovering notebooks in BOTH!
        win1.update(cx, |ws1, _, cx| {
            assert_eq!(
                ws1.projects(cx),
                vec![proj_b.clone(), proj_c.clone()],
                "Window 1 must still expose both B and C after Window 2's failed removal"
            );
            let discovered = ws1.all_discovered_files(cx);
            assert!(
                discovered
                    .iter()
                    .any(|(r, p)| r == &proj_b && same_notebook_path(Some(p.as_path()), &nb_b))
            );
            assert!(
                discovered
                    .iter()
                    .any(|(r, p)| r == &proj_c && same_notebook_path(Some(p.as_path()), &nb_c)),
                "Window 1 must still discover notebooks in C after Window 2's failed removal"
            );
        })
        .unwrap();

        // 2. Restore writable `settings.json` -> removing C in Window 2 now succeeds atomically,
        //    updating Preferences on disk, clearing `B -> C` from SharedResolvedProjectFolders,
        //    and releasing Window 2's scope for C while preserving `A -> B` and Window 1's scope!
        fs::remove_dir_all(&writable_settings_file).unwrap();
        win2.update(cx, |ws2, _, cx| {
            ws2.remove_project_folder(proj_c.clone(), cx);
            assert_eq!(
                Preferences::current(cx).project_folders,
                vec![proj_a.clone()],
                "successful removal must persist removal of persisted key B"
            );
            let saved_on_disk: Preferences =
                serde_json::from_slice(&fs::read(&writable_settings_file).unwrap()).unwrap();
            assert_eq!(saved_on_disk.project_folders, vec![proj_a.clone()]);
            assert_eq!(
                resolved_project_folder(&proj_b, cx),
                None,
                "successful removal must clear shared B -> C mapping"
            );
            assert_eq!(
                resolved_project_folder(&proj_a, cx),
                Some(proj_b.clone()),
                "unrelated A -> B mapping must remain intact"
            );
            assert!(
                !ws2.project_scopes.contains_key(&proj_c),
                "successful removal must release Window 2's scope for C"
            );
            assert_eq!(ws2.projects(cx), vec![proj_b.clone()]);
        })
        .unwrap();

        // Dropping Window 1's scope for C now stops C cleanly (0 remaining holders), while B stays live!
        win1.update(cx, |ws1, _, cx| {
            ws1.project_scopes.remove(&proj_c);
            assert_eq!(
                cx.global::<crate::bookmarks::TestBookmarkStore>()
                    .active_scope_count(),
                1,
                "only B should remain active after C is removed and Window 1 releases its scope"
            );
        })
        .unwrap();
    }

    #[cfg(not(all(target_os = "macos", feature = "mac-app-store")))]
    #[gpui_kit::test]
    fn remove_renamed_project_b_in_chain_a_to_b_b_to_c_preserves_c(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let proj_a = root.join("proj_a");
        let proj_b = root.join("proj_b");
        let proj_c = root.join("proj_c");
        fs::create_dir_all(&proj_b).unwrap();
        fs::create_dir_all(&proj_c).unwrap();
        let nb_b = proj_b.join("from_a_now_b.tb");
        let nb_c = proj_c.join("from_b_now_c.tb");
        fs::write(&nb_b, "{}").unwrap();
        fs::write(&nb_c, "{}").unwrap();

        let settings_file = root.join("settings.json");

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::preferences::load(settings_file.clone(), cx).unwrap();
            let prefs = Preferences {
                project_folders: vec![proj_a.clone(), proj_b.clone()],
                ..Default::default()
            };
            prefs.save(cx).unwrap();
            // Block preference writes while opening windows so A->B and B->C remain in
            // SharedResolvedProjectFolders under persisted keys [A, B].
            fs::remove_file(&settings_file).unwrap();
            fs::create_dir_all(&settings_file).unwrap();

            let mut harness = crate::bookmarks::TestBookmarkStore::new();
            harness.register_bookmark(proj_a.clone(), proj_b.clone());
            harness.register_bookmark(proj_b.clone(), proj_c.clone());
            harness.set_fail_persist(true);
            cx.set_global(harness);
        });

        let win1 = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_restored_offline(WorkspaceState::default(), w, cx)
        });
        let win2 = cx.open_window(size(px(900.), px(600.)), |w, cx| {
            Workspace::new_offline(None, w, cx)
        });

        // Restore writable `settings.json`, then remove **B** (which is persisted under key A,
        // while persisted key B actually maps to **C**!).
        fs::remove_dir_all(&settings_file).unwrap();
        win2.update(cx, |ws2, _, cx| {
            assert_eq!(
                Preferences::current(cx).project_folders,
                vec![proj_a.clone(), proj_b.clone()]
            );
            assert_eq!(ws2.projects(cx), vec![proj_b.clone(), proj_c.clone()]);
            assert_eq!(resolved_project_folder(&proj_a, cx), Some(proj_b.clone()));
            assert_eq!(resolved_project_folder(&proj_b, cx), Some(proj_c.clone()));

            ws2.remove_project_folder(proj_b.clone(), cx);

            // ONLY persisted key A (resolving to B) may be removed; key B (resolving to C)
            // MUST stay intact in Preferences, on disk, in SharedResolvedProjectFolders, and in
            // live scopes/projects!
            assert_eq!(
                Preferences::current(cx).project_folders,
                vec![proj_b.clone()],
                "removing B must remove ONLY saved key A and preserve saved key B (which maps to C)"
            );
            let saved_on_disk: Preferences =
                serde_json::from_slice(&fs::read(&settings_file).unwrap()).unwrap();
            assert_eq!(saved_on_disk.project_folders, vec![proj_b.clone()]);
            assert_eq!(
                resolved_project_folder(&proj_a, cx),
                None,
                "A -> B mapping must be cleared after removing B"
            );
            assert_eq!(
                resolved_project_folder(&proj_b, cx),
                Some(proj_c.clone()),
                "B -> C mapping must stay intact when removing B"
            );
            assert!(
                !ws2.project_scopes.contains_key(&proj_b),
                "Window 2 must release its scope for removed folder B"
            );
            assert!(
                ws2.project_scopes.contains_key(&proj_c),
                "Window 2 must keep its scope for surviving folder C"
            );
            assert_eq!(
                ws2.projects(cx),
                vec![proj_c.clone()],
                "Window 2 must keep exposing C after removing B"
            );
        })
        .unwrap();

        // Window 1 must also keep exposing C and discovering notebooks in C!
        win1.update(cx, |ws1, _, cx| {
            assert_eq!(ws1.projects(cx), vec![proj_c.clone()]);
            let discovered = ws1.all_discovered_files(cx);
            assert!(
                discovered
                    .iter()
                    .any(|(r, p)| r == &proj_c && same_notebook_path(Some(p.as_path()), &nb_c)),
                "Window 1 must still discover notebooks in C after removing B"
            );
            // Dropping Window 1's scope for B leaves C active (1 remaining active scope).
            ws1.project_scopes.remove(&proj_b);
            assert_eq!(
                cx.global::<crate::bookmarks::TestBookmarkStore>()
                    .active_scope_count(),
                1,
                "C must remain active after removing B and releasing Window 1's scope for B"
            );
        })
        .unwrap();
    }
}
