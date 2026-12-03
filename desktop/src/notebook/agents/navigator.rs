use super::*;
use crate::{agent_runtime::AgentThread, agent_ui::LiveTurn, appearance::Shell};
use gpui_kit::{
    FocusHandle, KeyDownEvent, MouseButton, Role, ScrollStrategy, UniformListScrollHandle,
    WeakEntity,
    base::TestSupportExt as _,
    component::{
        Disableable as _,
        input::{Input, InputEvent},
        tooltip::Tooltip,
    },
    prelude::FluentBuilder as _,
    uniform_list,
};
use std::{array, ops::Range};

#[cfg(test)]
mod tests;

const WIDTH: f32 = 248.;
const ROW_HEIGHT: f32 = 38.;

#[derive(Clone, Copy)]
enum Group {
    Attention,
    Running,
    History,
}

impl Group {
    const ALL: [Self; 3] = [Self::Attention, Self::Running, Self::History];

    fn classify(status: Option<&TurnStatus>, has_permission: bool) -> Self {
        match status {
            _ if has_permission => Self::Attention,
            Some(TurnStatus::Failed(_) | TurnStatus::NeedsNewSession(_)) => Self::Attention,
            Some(TurnStatus::Running) => Self::Running,
            _ => Self::History,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Attention => "Needs attention",
            Self::Running => "Running",
            Self::History => "History",
        }
    }
}

struct Entry {
    target: ThreadId,
    title: String,
    detail: Detail,
}

enum Detail {
    Thread,
    Cell {
        notebook: PathBuf,
        cell: String,
        captured: Option<String>,
    },
}

enum Row {
    Heading(Group),
    Agent(Group, Entry),
}

#[derive(Default)]
struct Catalog {
    rows: Vec<Row>,
    positions: HashMap<ThreadId, usize>,
}

struct CatalogSelection {
    selected: Option<ThreadId>,
    highlighted: Option<ThreadId>,
}

impl Catalog {
    fn from_project(project: &Project, query: &str) -> Self {
        let mut groups: [Vec<Entry>; 3] = array::from_fn(|_| Vec::new());
        for thread in &project.threads {
            let target = ThreadId(thread.id.clone());
            let live = project.live.get(&target);
            let title = thread_title(thread, live);
            let origin = thread.origin();
            if !query.is_empty()
                && !title.to_lowercase().contains(query)
                && !origin
                    .and_then(|context| context.notebook.as_ref())
                    .is_some_and(|path| {
                        path.file_name().is_some_and(|name| {
                            name.to_string_lossy().to_lowercase().contains(query)
                        })
                    })
                && !thread
                    .turns
                    .iter()
                    .any(|turn| turn.prompt.to_lowercase().contains(query))
                && !live.is_some_and(|turn| turn.prompt.to_lowercase().contains(query))
            {
                continue;
            }
            let status = live
                .map(|turn| &turn.status)
                .or_else(|| thread.turns.last().map(|turn| &turn.status));
            let group = Group::classify(
                status,
                live.is_some_and(|turn| !turn.permissions.is_empty()),
            );
            let detail = origin
                .and_then(|origin| Some((origin, origin.notebook.as_ref()?, origin.cell.as_ref()?)))
                .map_or(Detail::Thread, |(origin, notebook, cell)| Detail::Cell {
                    notebook: notebook.clone(),
                    cell: cell.clone(),
                    captured: super::threads::captured_cell_label(origin).map(str::to_owned),
                });
            groups[group as usize].push(Entry {
                target,
                title,
                detail,
            });
        }
        Self::from_groups(groups)
    }

    fn from_groups(groups: [Vec<Entry>; 3]) -> Self {
        let mut catalog = Self::default();
        for (group, entries) in Group::ALL.into_iter().zip(groups) {
            if entries.is_empty() {
                continue;
            }
            catalog.rows.push(Row::Heading(group));
            for entry in entries {
                catalog
                    .positions
                    .insert(entry.target.clone(), catalog.rows.len());
                catalog.rows.push(Row::Agent(group, entry));
            }
        }
        catalog
    }

    fn next(&self, mut range: impl Iterator<Item = usize>) -> Option<&ThreadId> {
        range.find_map(|index| match &self.rows[index] {
            Row::Agent(_, entry) => Some(&entry.target),
            Row::Heading(_) => None,
        })
    }
}

fn prompt_title(prompt: &str) -> Option<String> {
    let line = prompt.trim().lines().next()?.trim();
    Some(line.chars().take(120).collect())
}

pub(super) fn thread_title(thread: &AgentThread, live: Option<&LiveTurn>) -> String {
    if thread.title_custom {
        return thread.title.clone();
    }
    thread
        .turns
        .first()
        .and_then(|turn| prompt_title(&turn.prompt))
        .or_else(|| live.and_then(|turn| prompt_title(&turn.prompt)))
        .unwrap_or_else(|| thread.title.clone())
}

#[derive(Default)]
pub(super) struct Navigator {
    open: bool,
    focus: Option<FocusHandle>,
    scope: Option<FocusHandle>,
    focus_out: Option<Subscription>,
    return_focus: Option<FocusHandle>,
    cursor: Option<ThreadId>,
    scroll: UniformListScrollHandle,
    revision: Option<u64>,
    catalog: Arc<Catalog>,
    permission_revision: Option<u64>,
    permissions: Vec<(ThreadId, String)>,
    search: Option<Entity<InputState>>,
    _search_subscription: Option<Subscription>,
    query: String,
}

impl Navigator {
    pub(super) fn reset(&mut self) {
        self.cursor = None;
        self.revision = None;
        self.scroll = UniformListScrollHandle::new();
        self.catalog = Arc::default();
        self.permission_revision = None;
        self.permissions.clear();
        self.search = None;
        self._search_subscription = None;
        self.query.clear();
    }

    pub(super) fn remove_target(&mut self, target: &ThreadId) {
        if self.cursor.as_ref() == Some(target) {
            self.cursor = None;
        }
    }

    fn focus_handle(&mut self, cx: &mut Context<Notebook>) -> FocusHandle {
        self.focus.get_or_insert_with(|| cx.focus_handle()).clone()
    }

    pub(super) fn has_focus(&self, window: &Window, cx: &App) -> bool {
        self.focus
            .as_ref()
            .is_some_and(|focus| focus.contains_focused(window, cx))
    }

    fn focus(&mut self, window: &mut Window, cx: &mut Context<Notebook>) {
        let focus = self.focus_handle(cx);
        if !focus.is_focused(window) {
            self.return_focus = window.focused(cx);
            focus.focus(window, cx);
        }
    }

    fn move_cursor(&mut self, target: ThreadId) {
        if let Some(index) = self.catalog.positions.get(&target) {
            if option_env!("TURBOBOOK_BENCH_EAGER").is_some() {
                self.scroll.0.borrow().base_handle.scroll_to_item(*index);
            } else {
                self.scroll.scroll_to_item(*index, ScrollStrategy::Nearest);
            }
        }
        self.cursor = Some(target);
    }
}

impl Notebook {
    pub(crate) fn project_picker_open(&self) -> bool {
        self.agents.navigator.open
    }

    pub(crate) fn show_project_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agents.navigator.open {
            self.close_project_picker(window, cx);
            return;
        }
        self.bind_project(window, cx);
        let navigator = &mut self.agents.navigator;
        navigator.open = true;
        if let Some(target) = self.agents.selected.clone() {
            navigator.move_cursor(target);
        } else {
            navigator.cursor = None;
        }
        navigator.focus(window, cx);
        cx.notify();
    }

    pub(super) fn refresh_permissions(&mut self, project: &Project) -> bool {
        let navigator = &mut self.agents.navigator;
        if navigator.permission_revision == Some(project.catalog_revision) {
            return false;
        }
        navigator.permission_revision = Some(project.catalog_revision);
        let mut pending: Vec<_> = project
            .live
            .iter()
            .filter_map(|(target, turn)| {
                let permission = turn.permissions.first()?;
                let subject = project
                    .thread(&target.0)
                    .map(|thread| thread_title(thread, Some(turn)))
                    .unwrap_or_else(|| turn.prompt.clone());
                Some((target.clone(), format!("{subject} · {}", permission.title)))
            })
            .collect();
        pending.sort_by(|a, b| (&a.1, &a.0).cmp(&(&b.1, &b.0)));
        if pending == navigator.permissions {
            return false;
        }
        navigator.permissions = pending;
        true
    }

    pub(crate) fn permission_requests(&mut self, cx: &App) -> &[(ThreadId, String)] {
        if let Some(project) = self.agents.project.clone() {
            self.refresh_permissions(project.read(cx));
        }
        &self.agents.navigator.permissions
    }

    fn close_project_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let navigator = &mut self.agents.navigator;
        navigator.open = false;
        if !navigator
            .scope
            .as_ref()
            .is_some_and(|scope| scope.contains_focused(window, cx))
        {
            navigator.return_focus = None;
            cx.notify();
            return;
        }
        if let Some(focus) = navigator.return_focus.take() {
            focus.focus(window, cx);
        } else {
            self.focus_active_cell(window, cx);
        }
        cx.notify();
    }

    pub(crate) fn select_agent(
        &mut self,
        target: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.agents.review = None;
        let replaces_detail =
            self.shell.tab != PaneTab::Threads || self.agents.selected.as_ref() != Some(&target);
        if replaces_detail {
            self.agents.rename_thread = None;
        }
        let navigator = &mut self.agents.navigator;
        if replaces_detail
            && self
                .shell
                .pane_focus
                .as_ref()
                .zip(navigator.return_focus.as_ref())
                .is_some_and(|(pane, previous)| pane.contains(previous, window))
        {
            navigator.return_focus = None;
        }
        self.agents.navigator.move_cursor(target.clone());
        self.agents.selected = Some(target);
        self.shell.tab = PaneTab::Threads;
        self.shell.pane_open = true;
        if self.agents.navigator.open && !Shell::navigator_pinned(window) {
            self.close_project_picker(window, cx);
        } else {
            cx.notify();
        }
    }

    pub(crate) fn activate_agent(
        &mut self,
        target: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_pane(window, cx);
        self.select_agent(target.clone(), window, cx);
        if self
            .agents
            .project
            .as_ref()
            .is_some_and(|p| Self::conversation_turns(p.read(cx), &target).len() != 0)
        {
            self.agents
                .conversations
                .entry(target)
                .or_insert_with(|| conversation::Conversation::new(cx))
                .focus
                .focus(window, cx);
        } else {
            self.focus_thread_composer(&target.0, window, cx);
        }
    }

    fn project_picker_keys(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = &event.keystroke;
        if key.modifiers.platform
            || key.modifiers.alt
            || key.modifiers.control
            || key.modifiers.shift
        {
            return;
        }
        let navigator = &self.agents.navigator;
        let catalog = &navigator.catalog;
        let current = navigator
            .cursor
            .as_ref()
            .or(self.agents.selected.as_ref())
            .filter(|target| catalog.positions.contains_key(*target));
        let index = current
            .and_then(|target| catalog.positions.get(target))
            .copied();
        let end = catalog.rows.len();
        let candidate = match key.key.as_str() {
            "down" => catalog.next(index.map_or(0, |index| index + 1)..end),
            "up" => catalog.next((0..index.unwrap_or(end)).rev()),
            "home" => catalog.next(0..end),
            "end" => catalog.next((0..end).rev()),
            "enter" | "space" => current.or_else(|| catalog.next(0..end)),
            _ => return,
        };
        if let Some(target) = candidate.cloned() {
            if matches!(key.key.as_str(), "enter" | "space") {
                self.activate_agent(target, window, cx);
            } else {
                self.agents.navigator.move_cursor(target);
                cx.notify();
            }
        }
        window.prevent_default();
        cx.stop_propagation();
    }

    pub(crate) fn render_project_picker(
        &mut self,
        colors: Colors,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.bind_project(window, cx);
        let pinned = Shell::navigator_pinned(window);
        let navigator = &mut self.agents.navigator;
        let focus = navigator.focus_handle(cx);
        let scope = navigator
            .scope
            .get_or_insert_with(|| cx.focus_handle())
            .clone();
        if navigator.focus_out.is_none() {
            navigator.focus_out = Some(cx.on_focus_out(&scope, window, |this, _, window, cx| {
                if this.agents.navigator.open && !Shell::navigator_pinned(window) {
                    this.agents.navigator.open = false;
                    this.agents.navigator.return_focus = None;
                    cx.notify();
                }
            }));
        }
        if navigator.search.is_none() && self.agents.project.is_some() {
            let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search threads"));
            navigator._search_subscription = Some(cx.subscribe(
                &search,
                |notebook, input, event: &InputEvent, cx| {
                    if !matches!(event, InputEvent::Change) {
                        return;
                    }
                    let query = input.read(cx).value().trim().to_lowercase();
                    let navigator = &mut notebook.agents.navigator;
                    if navigator.query != query {
                        navigator.query = query;
                        navigator.cursor = None;
                        navigator.revision = None;
                        navigator.scroll = UniformListScrollHandle::new();
                        cx.notify();
                    }
                },
            ));
            navigator.search = Some(search);
        }
        let mut pane = div()
            .id("project-navigator")
            .accessibility_id("project-navigator")
            .role(Role::Region)
            .aria_label("Project Navigator")
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    this.close_project_picker(window, cx);
                    window.prevent_default();
                    cx.stop_propagation();
                }
            }))
            .occlude()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .min_h_0()
            .w(px(WIDTH))
            .h_full()
            .border_r_1()
            .border_color(colors.stroke())
            .bg(colors.frame)
            .when(!pinned, |pane| {
                pane.absolute()
                    .left_0()
                    .top_0()
                    .bg(colors.overlay)
                    .shadow_md()
            });
        let project = self.agents.project.as_ref().map(|entity| entity.read(cx));
        let project_name = project
            .and_then(|project| project.root.file_name())
            .map_or_else(
                || "Project".into(),
                |name| name.to_string_lossy().into_owned(),
            );
        let mut header = row()
            .flex_nowrap()
            .h(px(36.))
            .flex_shrink_0()
            .px_3()
            .border_b_1()
            .border_color(colors.stroke())
            .justify_between()
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_size(px(12.))
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(colors.ink(0.88))
                    .child(project_name),
            )
            .child(
                action("open-project-folder", "Folder", Self::pick_project, cx)
                    .accessibility_label("Open project folder")
                    .tooltip("Open Project Folder (⌘⇧O)"),
            );
        if let Some(project) = project {
            header = header.child(
                action("new-thread", "+", Self::create_thread, cx)
                    .accessibility_label("New project thread")
                    .tooltip("New project thread")
                    .disabled(project.creating),
            );
            if navigator.revision != Some(project.catalog_revision) {
                navigator.catalog = Arc::new(Catalog::from_project(project, &navigator.query));
                navigator.revision = Some(project.catalog_revision);
            }
        }
        if !pinned {
            header = header.child(
                action("close-project-picker", "×", Self::close_project_picker, cx)
                    .accessibility_label("Close project agents")
                    .tooltip("Close project agents"),
            );
        }
        let rows = navigator.catalog.clone();
        let scroll = navigator.scroll.clone();
        let cursor = navigator
            .cursor
            .clone()
            .or_else(|| self.agents.selected.clone());
        let selected = self.agents.selected.clone();
        let highlighted = focus.is_focused(window).then_some(cursor).flatten();
        let search = navigator.search.clone();
        let searching = !navigator.query.is_empty();
        let body = if self.agents.project.is_none() {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .m_2()
                .p_3()
                .rounded(px(8.))
                .border_1()
                .border_color(colors.stroke())
                .bg(colors.ink(if colors.dark { 0.025 } else { 0.02 }))
                .child(
                    div()
                        .text_xs()
                        .text_color(colors.muted)
                        .child("Save the notebook or open a project folder."),
                )
                .child(
                    row().child(
                        action(
                            "navigator-open-folder",
                            "Open Folder…",
                            Self::pick_project,
                            cx,
                        )
                        .secondary(),
                    ),
                )
                .into_any_element()
        } else if rows.rows.is_empty() {
            if searching {
                picker_notice("No threads match your search.", colors).into_any_element()
            } else {
                picker_notice("Create a thread with the + button.", colors).into_any_element()
            }
        } else {
            project_rows(
                rows,
                scroll,
                CatalogSelection {
                    selected,
                    highlighted,
                },
                colors,
                cx.weak_entity(),
                self,
                cx,
            )
        };
        let project_root = project.map(|project| &project.root);
        let notebooks =
            crate::notebook_windows(cx)
                .filter(|(handle, path)| {
                    *handle == window.window_handle()
                        || path
                            .as_ref()
                            .zip(project_root)
                            .is_some_and(|(p, root)| p.starts_with(root))
                })
                .map(|(handle, path)| {
                    let current = handle == window.window_handle();
                    let title = path.as_ref().and_then(|p| p.file_name()).map_or_else(
                        || "Untitled".to_owned(),
                        |name| name.to_string_lossy().into_owned(),
                    );
                    Button::new(SharedString::from(format!(
                        "notebook-window-{}",
                        handle.window_id().as_u64()
                    )))
                    .small()
                    .ghost()
                    .w_full()
                    .h(px(28.))
                    .px_2()
                    .rounded(px(6.))
                    .justify_start()
                    .when(current, |button| button.bg(colors.plate_fill(true)))
                    .accessibility_label(title.clone())
                    .child(
                        row()
                            .gap(px(6.))
                            .min_w_0()
                            .w_full()
                            .child(div().size(px(6.)).flex_shrink_0().rounded_full().bg(
                                if current {
                                    colors.accent
                                } else {
                                    colors.ink(0.22)
                                },
                            ))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .truncate()
                                    .text_size(px(12.))
                                    .font_weight(if current {
                                        gpui_kit::FontWeight::MEDIUM
                                    } else {
                                        gpui_kit::FontWeight::NORMAL
                                    })
                                    .text_color(if current {
                                        colors.foreground
                                    } else {
                                        colors.ink(0.82)
                                    })
                                    .child(title),
                            ),
                    )
                    .when_some(path, |button, path| {
                        let folder = path.parent().and_then(Path::file_name).map_or_else(
                            || "Project folder".to_owned(),
                            |name| format!("Folder · {}", name.to_string_lossy()),
                        );
                        button.tooltip(folder)
                    })
                    .toggled(current)
                    .on_click(cx.listener(move |notebook, _, w, cx| {
                        if current && !Shell::navigator_pinned(w) {
                            notebook.close_project_picker(w, cx);
                        } else {
                            crate::focus_notebook(handle, cx);
                        }
                    }))
                })
                .collect::<Vec<_>>();
        let notebooks = (!notebooks.is_empty()).then(|| {
            div()
                .id("open-notebooks")
                .role(Role::List)
                .aria_label("Open notebooks")
                .max_h(px(164.))
                .overflow_y_scroll()
                .px_2()
                .py_2()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    row()
                        .justify_between()
                        .px_1()
                        .pb(px(2.))
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(colors.muted)
                                .child("Open notebooks"),
                        )
                        .child(
                            Button::new("navigator-new-notebook")
                                .small()
                                .ghost()
                                .label("+")
                                .accessibility_label("New notebook")
                                .tooltip("New Notebook (⌘N)")
                                .on_click(|_, _, cx| crate::new_notebook_window(cx)),
                        ),
                )
                .children(notebooks)
        });
        pane = pane
            .child(header)
            .children(notebooks)
            .children(search.map(|input| {
                div()
                    .border_t_1()
                    .border_color(colors.stroke())
                    .p_2()
                    .child(
                        Input::new(&input)
                            .bg(colors.ink(0.04))
                            .aria_label("Search threads"),
                    )
                    .capture_key_down(cx.listener(|notebook, event: &KeyDownEvent, window, cx| {
                        if !event.keystroke.modifiers.modified() && event.keystroke.key == "down" {
                            notebook.agents.navigator.focus_handle(cx).focus(window, cx);
                            notebook.project_picker_keys(event, window, cx);
                        }
                        if !event.keystroke.modifiers.modified() && event.keystroke.key == "enter" {
                            notebook.project_picker_keys(event, window, cx);
                        }
                    }))
            }))
            .child(
                div()
                    .id("project-agent-list-focus")
                    .role(Role::ListBox)
                    .aria_label("Project agents")
                    .tab_stop(true)
                    .on_key_down(cx.listener(Self::project_picker_keys))
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(body)
                    .test_support()
                    .track_focus(&focus),
            );
        let pane = pane.test_support().track_focus(&scope);
        if pinned {
            pane.into_any_element()
        } else {
            div()
                .absolute()
                .inset_0()
                .child(div().absolute().inset_0().occlude().on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.close_project_picker(window, cx)),
                ))
                .child(pane)
                .into_any_element()
        }
    }
}

fn picker_notice(message: &'static str, colors: Colors) -> Div {
    div()
        .px_2()
        .text_sm()
        .text_color(colors.muted)
        .child(message)
}

fn project_rows(
    catalog: Arc<Catalog>,
    scroll: UniformListScrollHandle,
    selection: CatalogSelection,
    colors: Colors,
    notebook: WeakEntity<Notebook>,
    book: &Notebook,
    cx: &App,
) -> AnyElement {
    let count = catalog.rows.len();
    let weak = notebook.clone();
    let render = move |range: Range<usize>, book: &Notebook, cx: &App| {
        range
            .map(|index| match &catalog.rows[index] {
                Row::Heading(group) => div()
                    .id(group.label())
                    .role(Role::Heading)
                    .aria_label(group.label())
                    .h(px(ROW_HEIGHT))
                    .w_full()
                    .flex()
                    .items_end()
                    .px_3()
                    .pb_1()
                    .text_size(px(11.))
                    .text_color(colors.muted)
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .child(group.label())
                    .into_any_element(),
                Row::Agent(group, entry) => render_entry(
                    *group,
                    entry,
                    &selection,
                    colors,
                    notebook.clone(),
                    book,
                    cx,
                ),
            })
            .collect::<Vec<_>>()
    };
    if option_env!("TURBOBOOK_BENCH_EAGER").is_some() {
        div()
            .id("project-agent-list")
            .overflow_y_scroll()
            .track_scroll(&scroll.0.borrow().base_handle)
            .flex_1()
            .min_h_0()
            .children(render(0..count, book, cx))
            .into_any_element()
    } else {
        uniform_list("project-agent-list", count, move |range, _, cx| {
            weak.upgrade()
                .map_or_else(Vec::new, |book| render(range, book.read(cx), cx))
        })
        .track_scroll(&scroll)
        .flex_1()
        .min_h_0()
        .w_full()
        .into_any_element()
    }
}

fn render_entry(
    group: Group,
    entry: &Entry,
    selection: &CatalogSelection,
    colors: Colors,
    notebook: WeakEntity<Notebook>,
    book: &Notebook,
    cx: &App,
) -> AnyElement {
    let target = entry.target.clone();
    let selected = selection.selected.as_ref() == Some(&target);
    let cursor = selection.highlighted.as_ref() == Some(&target);
    let ThreadId(id) = &target;
    let id = format!("project-agent-thread-{id}");
    let (label, detail) = match &entry.detail {
        Detail::Thread => (
            format!("{} · Project thread", entry.title),
            div().child("Project thread"),
        ),
        Detail::Cell {
            notebook,
            cell,
            captured,
        } => {
            let label = book
                .open_notebook_for(notebook, cx)
                .filter(|book| book.state.is_some())
                .map(|book| book.agent_cell_label(cell))
                .or_else(|| captured.clone())
                .unwrap_or_else(|| "Open cell".into());
            let name = notebook
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            (
                format!("{} · {name} · {label}", entry.title),
                div()
                    .flex()
                    .min_w_0()
                    .gap_1()
                    .child(div().min_w_0().truncate().child(name))
                    .child(div().flex_shrink_0().child(format!("· {label}"))),
            )
        }
    };
    div()
        .id(id.clone())
        .accessibility_id(id)
        .role(Role::ListBoxOption)
        .aria_label(label.clone())
        .aria_description(group.label())
        .aria_selected(selected)
        .when(cursor, |row| row.aria_active_descendant())
        .h(px(ROW_HEIGHT))
        .w_full()
        .px(px(6.))
        .py(px(1.))
        .cursor_pointer()
        .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
        .on_click(move |_, window, cx| {
            let _ = notebook.update(cx, |notebook, cx| {
                notebook.activate_agent(target.clone(), window, cx)
            });
        })
        .child(
            div()
                .size_full()
                .flex()
                .flex_col()
                .justify_center()
                .min_w_0()
                .px_2()
                .rounded(px(6.))
                .border_1()
                .border_color(if cursor {
                    colors.accent.opacity(0.55)
                } else {
                    gpui_kit::transparent_black()
                })
                .when(selected, |row| row.bg(colors.plate_fill(true)))
                .hover(|row| row.bg(colors.ink(0.07)))
                .child(
                    row()
                        .flex_nowrap()
                        .gap(px(6.))
                        .children((!matches!(group, Group::History)).then(|| {
                            div().flex_shrink_0().size(px(6.)).rounded_full().bg(
                                if matches!(group, Group::Attention) {
                                    colors.warning
                                } else {
                                    colors.accent
                                },
                            )
                        }))
                        .child(
                            div()
                                .min_w_0()
                                .text_size(px(12.))
                                .font_weight(if selected {
                                    gpui_kit::FontWeight::MEDIUM
                                } else {
                                    gpui_kit::FontWeight::NORMAL
                                })
                                .truncate()
                                .child(entry.title.clone()),
                        ),
                )
                .child(detail.text_size(px(11.)).text_color(colors.muted)),
        )
        .test_support()
        .into_any_element()
}
