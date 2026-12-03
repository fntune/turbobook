use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use gpui_kit::{
    App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, Styled as _,
    Subscription, Window, div,
};

use crate::{
    notebook::Notebook,
    preferences::{Preferences, project_for_notebook},
};

const SCAN_TTL: Duration = Duration::from_secs(4);
const MAX_PROJECT_NOTEBOOKS: usize = 64;

#[derive(Clone, Debug)]
pub(crate) struct TabInfo {
    pub id: u64,
    pub path: Option<PathBuf>,
    pub title: String,
    pub dirty: bool,
    pub running: bool,
    pub active: bool,
}

struct TabEntry {
    id: u64,
    notebook: Entity<Notebook>,
    project: Option<PathBuf>,
    _observer: Subscription,
}

struct CachedScan {
    at: Instant,
    files: Vec<PathBuf>,
}

pub(crate) struct Workspace {
    tabs: Vec<TabEntry>,
    active: usize,
    active_project: Option<PathBuf>,
    last_tab_by_project: HashMap<Option<PathBuf>, u64>,
    collapsed_projects: HashSet<PathBuf>,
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
        let mut this = Self::build(path, true, window, cx);
        this.offline = true;
        this
    }

    pub(crate) fn new(path: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::build(path, false, window, cx)
    }

    fn build(
        path: Option<PathBuf>,
        offline: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            weak.update(cx, |this, cx| this.ask_close_window(window, cx))
                .unwrap_or(true)
        });
        let project = path.as_deref().and_then(|p| resolve_project(p, None, cx));
        let workspace_weak = cx.entity().downgrade();
        let notebook = cx.new(|cx| {
            if offline {
                let mut book = Notebook::unconnected(path.clone(), cx);
                book.workspace = Some(workspace_weak);
                if let Some(root) = project.clone() {
                    book.set_initial_project_root(root);
                }
                book
            } else {
                Notebook::new_in_workspace(
                    path.clone(),
                    project.clone(),
                    workspace_weak,
                    window,
                    cx,
                )
            }
        });
        let observer = cx.observe(&notebook, |this, _, cx| {
            this.sync_active_metadata(cx);
            cx.notify();
        });
        let mut last_tab_by_project = HashMap::new();
        last_tab_by_project.insert(project.clone(), 1);
        let this = Self {
            tabs: vec![TabEntry {
                id: 1,
                notebook,
                project: project.clone(),
                _observer: observer,
            }],
            active: 0,
            active_project: project,
            last_tab_by_project,
            collapsed_projects: HashSet::new(),
            scan_cache: HashMap::new(),
            next_id: 2,
            closing_window: false,
            #[cfg(test)]
            offline,
        };
        this.update_window_title(window, cx);
        this
    }

    fn spawn_notebook(
        &self,
        path: Option<PathBuf>,
        project: Option<PathBuf>,
        chrome: (bool, bool, crate::appearance::PaneTab),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Notebook> {
        let workspace_weak = cx.entity().downgrade();
        #[cfg(test)]
        let offline = self.offline;
        #[cfg(not(test))]
        let offline = false;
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
            book.apply_chrome_state(chrome.0, chrome.1, chrome.2);
            book
        })
    }

    pub(crate) fn active_notebook(&self) -> Entity<Notebook> {
        self.tabs[self.active].notebook.clone()
    }

    pub(crate) fn active_project(&self) -> Option<&Path> {
        self.active_project.as_deref()
    }

    pub(crate) fn find_notebook_by_path(&self, path: &Path, cx: &App) -> Option<Entity<Notebook>> {
        self.tabs
            .iter()
            .find(|tab| same_notebook_path(tab.notebook.read(cx).path.as_deref(), path))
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
        self.notify_all(cx);
    }

    pub(crate) fn projects(&self, cx: &App) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        for folder in Preferences::current(cx).project_folders {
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

    pub(crate) fn tabs_for_project(&self, project: Option<&Path>, cx: &App) -> Vec<TabInfo> {
        self.tabs_for_project_inner(project, None, cx)
    }

    pub(crate) fn tabs_for_project_for(
        &self,
        project: Option<&Path>,
        current_id: gpui_kit::EntityId,
        current: &Notebook,
        cx: &App,
    ) -> Vec<TabInfo> {
        self.tabs_for_project_inner(project, Some((current_id, current)), cx)
    }

    fn tabs_for_project_inner(
        &self,
        project: Option<&Path>,
        current: Option<(gpui_kit::EntityId, &Notebook)>,
        cx: &App,
    ) -> Vec<TabInfo> {
        let active_id = self.tabs.get(self.active).map(|tab| tab.id);
        self.tabs
            .iter()
            .filter(|tab| tab.project.as_deref() == project)
            .map(|tab| tab_info(tab, active_id, current, cx))
            .collect()
    }

    pub(crate) fn project_notebooks(&mut self, root: &Path) -> Vec<PathBuf> {
        let now = Instant::now();
        if let Some(cached) = self.scan_cache.get(root)
            && now.duration_since(cached.at) < SCAN_TTL
        {
            return cached.files.clone();
        }
        let files = discover_notebooks(root);
        self.scan_cache.insert(
            root.to_path_buf(),
            CachedScan {
                at: now,
                files: files.clone(),
            },
        );
        files
    }

    pub(crate) fn invalidate_scans(&mut self) {
        self.scan_cache.clear();
    }

    pub(crate) fn new_tab(
        &mut self,
        path: Option<PathBuf>,
        project: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target_project = match (&path, project) {
            (Some(p), explicit) => resolve_project(p, explicit.as_deref(), cx).or(explicit),
            (None, Some(root)) => Some(root),
            (None, None) => self.active_project.clone(),
        };
        let chrome = self.current_chrome_state(cx);
        let id = self.next_id;
        self.next_id += 1;
        let notebook = self.spawn_notebook(path, target_project.clone(), chrome, window, cx);
        let observer = cx.observe(&notebook, |this, _, cx| {
            this.sync_active_metadata(cx);
            cx.notify();
        });
        self.tabs.push(TabEntry {
            id,
            notebook,
            project: target_project.clone(),
            _observer: observer,
        });
        self.active = self.tabs.len() - 1;
        self.active_project = target_project.clone();
        self.last_tab_by_project.insert(target_project, id);
        if let Some(root) = &self.active_project {
            self.collapsed_projects.remove(root);
        }
        self.invalidate_scans();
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
        if let Some(existing_id) = self
            .tabs
            .iter()
            .find(|tab| same_notebook_path(tab.notebook.read(cx).path.as_deref(), &path))
            .map(|tab| tab.id)
        {
            self.select_tab(existing_id, window, cx);
            return;
        }
        let target_project = resolve_project(&path, explicit_project.as_deref(), cx)
            .or(explicit_project)
            .or_else(|| self.active_project.clone());

        // Replace a single pristine untitled tab so opening a file doesn't leave an empty "Untitled" behind.
        if self.tabs.len() == 1 && self.tabs[0].notebook.read(cx).is_pristine_untitled(cx) {
            let chrome = self.current_chrome_state(cx);
            let id = self.next_id;
            self.next_id += 1;
            let notebook =
                self.spawn_notebook(Some(path), target_project.clone(), chrome, window, cx);
            let observer = cx.observe(&notebook, |this, _, cx| {
                this.sync_active_metadata(cx);
                cx.notify();
            });
            self.tabs[0] = TabEntry {
                id,
                notebook,
                project: target_project.clone(),
                _observer: observer,
            };
            self.active = 0;
            self.active_project = target_project.clone();
            self.last_tab_by_project.insert(target_project, id);
            if let Some(root) = &self.active_project {
                self.collapsed_projects.remove(root);
            }
            self.invalidate_scans();
            self.update_window_title(window, cx);
            self.focus_active(window, cx);
            self.notify_all(cx);
            cx.refresh_windows();
            return;
        }

        self.new_tab(Some(path), target_project, window, cx);
    }

    pub(crate) fn select_tab(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.tabs.iter().position(|tab| tab.id == tab_id) else {
            return;
        };
        if index == self.active {
            self.focus_active(window, cx);
            return;
        }
        let (nav_open, pane_open, pane_tab) = self.current_chrome_state(cx);
        self.active = index;
        self.active_project = self.tabs[index].project.clone();
        self.last_tab_by_project
            .insert(self.active_project.clone(), tab_id);
        let notebook = self.tabs[index].notebook.clone();
        notebook.update(cx, |book, cx| {
            book.apply_chrome_state(nav_open, pane_open, pane_tab);
            cx.notify();
        });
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
        if let Some(root) = project {
            let first = self.project_notebooks(&root).into_iter().next();
            if let Some(path) = first {
                self.open_path_in_tab(path, Some(root), window, cx);
                return;
            }
            // If the folder has no notebooks yet and the current tab is a pristine untitled scratch tab, bind it straight to this project.
            if self.tabs.len() == 1 && self.tabs[0].notebook.read(cx).is_pristine_untitled(cx) {
                self.tabs[0].project = Some(root.clone());
                self.active_project = Some(root.clone());
                self.last_tab_by_project
                    .insert(Some(root.clone()), self.tabs[0].id);
                let book = self.tabs[0].notebook.clone();
                book.update(cx, |book, cx| {
                    book.select_project(root, window, cx);
                });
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
        if let Err(error) = Preferences::current(cx).remember_project(&root, cx) {
            eprintln!("Turbobook project folder: {error:#}");
        }
        self.invalidate_scans();
        self.select_project(Some(root), window, cx);
    }

    pub(crate) fn remove_project_folder(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        if let Err(error) = Preferences::current(cx).forget_project(&root, cx) {
            eprintln!("Turbobook remove project: {error:#}");
        }
        self.collapsed_projects.remove(&root);
        self.scan_cache.remove(&root);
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
        if self.tabs.is_empty() {
            return true;
        }
        self.closing_window = true;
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
        let (nav_open, pane_open, pane_tab) = self.current_chrome_state(cx);
        let closed_project = self.tabs[index].project.clone();
        self.tabs.remove(index);
        if self.tabs.is_empty() {
            self.closing_window = false;
            window.remove_window();
            return;
        }
        // Prefer another tab in the same project; otherwise fall back to neighbor.
        let next_index = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| tab.project == closed_project)
            .min_by_key(|(i, _)| i.abs_diff(index))
            .map(|(i, _)| i)
            .unwrap_or_else(|| index.min(self.tabs.len() - 1));
        self.active = next_index;
        self.active_project = self.tabs[next_index].project.clone();
        self.last_tab_by_project
            .insert(self.active_project.clone(), self.tabs[next_index].id);
        let next_book = self.tabs[next_index].notebook.clone();
        next_book.update(cx, |book, cx| {
            book.apply_chrome_state(nav_open, pane_open, pane_tab);
            cx.notify();
        });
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
        let changed = self.tabs[index].project != project;
        if changed {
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
        self.notify_all(cx);
    }

    fn sync_active_metadata(&mut self, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
            let book = tab.notebook.read(cx);
            if let Some(root) = book.bound_project_root(cx)
                && tab.project.as_ref() != Some(&root)
            {
                tab.project = Some(root.clone());
                self.active_project = Some(root.clone());
                self.last_tab_by_project.insert(Some(root), tab.id);
                self.scan_cache.clear();
            }
        }
    }

    fn current_chrome_state(&self, cx: &App) -> (bool, bool, crate::appearance::PaneTab) {
        self.tabs.get(self.active).map_or(
            (false, false, crate::appearance::PaneTab::default()),
            |tab| {
                let book = tab.notebook.read(cx);
                (
                    book.project_picker_open(),
                    book.shell.pane_open,
                    book.shell.tab,
                )
            },
        )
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

fn resolve_project(path: &Path, explicit: Option<&Path>, cx: &App) -> Option<PathBuf> {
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
    let Some(existing) = existing else {
        return false;
    };
    if existing == candidate {
        return true;
    }
    match (fs::canonicalize(existing), fs::canonicalize(candidate)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn discover_notebooks(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    collect_notebooks(root, 0, &mut found);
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
    found
}

fn collect_notebooks(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 2 || out.len() >= MAX_PROJECT_NOTEBOOKS {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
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
            if path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("tb"))
            {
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
