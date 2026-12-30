use super::*;
use crate::{
    agent_runtime::AgentThread,
    agent_ui::LiveTurn,
    appearance::{NavigatorTab, PANE_HEADER_HEIGHT, PANE_INSET, Shell, SidebarResize},
};
use gpui_kit::{
    Anchor, CursorStyle, FocusHandle, KeyDownEvent, MouseButton, Role, ScrollStrategy,
    UniformListScrollHandle, WeakEntity,
    assets::IconName,
    base::TestSupportExt as _,
    component::{
        ActiveTheme as _, Disableable as _, Icon, Selectable as _,
        input::{Input, InputEvent},
        menu::{DropdownMenu as _, PopupMenuItem},
        tooltip::Tooltip,
    },
    prelude::FluentBuilder as _,
    uniform_list,
};
use std::{array, ops::Range};

#[cfg(test)]
mod tests;

#[cfg(test)]
const WIDTH: f32 = crate::workspace_state::DEFAULT_LEFT_WIDTH;
const ROW_HEIGHT: f32 = 38.;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OutlineHeading {
    pub cell_id: String,
    pub cell_index: usize,
    pub level: u8,
    pub title: String,
}

pub(crate) fn extract_outline_from_cells(
    cells: &[(String, CellKind, String)],
) -> Vec<OutlineHeading> {
    let mut headings = Vec::new();
    for (cell_index, (cell_id, kind, source)) in cells.iter().enumerate() {
        if *kind != CellKind::Markdown {
            continue;
        }
        let mut in_fence = false;
        let mut fence_char = '`';
        let mut fence_len = 0_usize;
        for line in source.lines() {
            let trimmed_start = line.trim_start_matches(' ');
            let leading_spaces = line.len() - trimmed_start.len();
            if leading_spaces <= 3
                && let Some(first) = trimmed_start.chars().next()
                && (first == '`' || first == '~')
            {
                let count = trimmed_start.chars().take_while(|&c| c == first).count();
                if count >= 3 {
                    if !in_fence {
                        in_fence = true;
                        fence_char = first;
                        fence_len = count;
                        continue;
                    } else if first == fence_char
                        && count >= fence_len
                        && trimmed_start[count..].trim().is_empty()
                    {
                        in_fence = false;
                        continue;
                    }
                }
            }
            if in_fence || leading_spaces > 3 {
                continue;
            }
            let hashes = trimmed_start.bytes().take_while(|&b| b == b'#').count();
            if !(1..=6).contains(&hashes) {
                continue;
            }
            let rest = &trimmed_start[hashes..];
            if !rest.is_empty() && !rest.starts_with(' ') && !rest.starts_with('\t') {
                continue;
            }
            let mut title = rest.trim();
            // Strip optional ATX closing sequence (trailing '#' preceded by whitespace).
            let without_hashes = title.trim_end_matches('#');
            if without_hashes.len() < title.len()
                && (without_hashes.is_empty() || without_hashes.ends_with([' ', '\t']))
            {
                title = without_hashes.trim();
            }
            if !title.is_empty() {
                headings.push(OutlineHeading {
                    cell_id: cell_id.clone(),
                    cell_index,
                    level: hashes as u8,
                    title: title.to_owned(),
                });
            }
        }
    }
    headings
}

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
    rename_file: Option<(PathBuf, Entity<InputState>)>,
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
        self.rename_file = None;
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
            || self
                .rename_file
                .as_ref()
                .is_some_and(|(_, input)| input.read(cx).focus_handle(cx).is_focused(window))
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

    pub(crate) fn set_project_picker_open(&mut self, open: bool) {
        self.agents.navigator.open = open;
    }

    pub(crate) fn outline_headings(&self, cx: &App) -> Vec<OutlineHeading> {
        let Some(state) = &self.state else {
            return Vec::new();
        };
        let cells: Vec<(String, CellKind, String)> = state
            .cells
            .iter()
            .map(|cell| {
                let source = self
                    .fields
                    .get(&cell.id)
                    .map(|field| field.input.read(cx).value().to_string())
                    .unwrap_or_else(|| cell.source.clone());
                (cell.id.clone(), cell.kind, source)
            })
            .collect();
        extract_outline_from_cells(&cells)
    }

    pub(crate) fn show_outline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agents.navigator.open && self.shell.navigator_tab == NavigatorTab::Outline {
            self.close_project_picker(window, cx);
            return;
        }
        self.shell.navigator_tab = NavigatorTab::Outline;
        if !self.agents.navigator.open {
            self.show_project_picker(window, cx);
        } else {
            self.persist_workspace_chrome(cx);
            cx.notify();
        }
    }

    pub(crate) fn jump_to_cell(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.collapsed_cells.remove(id) {
            self.remeasure(id);
        }
        self.reveal_row(id, cx);
        self.select_cell_command_mode(id, window, cx);
        if self.agents.navigator.open && !Shell::navigator_pinned(window) {
            self.close_project_picker(window, cx);
        }
    }

    pub(super) fn show_conversations(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.shell.navigator_tab = NavigatorTab::Projects;
        if !self.agents.navigator.open {
            self.show_project_picker(window, cx);
        } else {
            self.agents.navigator.focus(window, cx);
            self.persist_workspace_chrome(cx);
            cx.notify();
        }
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
        self.persist_workspace_chrome(cx);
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
        navigator.rename_file = None;
        if !navigator
            .scope
            .as_ref()
            .is_some_and(|scope| scope.contains_focused(window, cx))
        {
            navigator.return_focus = None;
            self.persist_workspace_chrome(cx);
            cx.notify();
            return;
        }
        if let Some(focus) = navigator.return_focus.take() {
            focus.focus(window, cx);
        } else {
            self.focus_active_cell(window, cx);
        }
        self.persist_workspace_chrome(cx);
        cx.notify();
    }

    fn begin_rename_file(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let initial = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let input = cx.new(|cx| InputState::new(window, cx).default_value(initial));
        input.read(cx).focus_handle(cx).focus(window, cx);
        self.agents.navigator.rename_file = Some((path, input));
        cx.notify();
    }

    fn cancel_rename_file(&mut self, cx: &mut Context<Self>) {
        if self.agents.navigator.rename_file.take().is_some() {
            cx.notify();
        }
    }

    fn commit_rename_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((old_path, input)) = self.agents.navigator.rename_file.take() else {
            return;
        };
        let new_name = input.read(cx).value().to_string();
        if let Some(workspace) = self.workspace.as_ref().and_then(WeakEntity::upgrade) {
            let weak = cx.weak_entity();
            window.defer(cx, move |window, cx| {
                let result = workspace.update(cx, |ws, cx| {
                    ws.rename_notebook_file(&old_path, &new_name, window, cx)
                });
                if let Err(error) = result {
                    let _ = weak.update(cx, |this, cx| {
                        this.message = Some(error.to_string());
                        cx.notify();
                    });
                }
            });
        }
        cx.notify();
    }

    fn duplicate_file(
        &mut self,
        path: PathBuf,
        project: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(workspace) = self.workspace.as_ref().and_then(WeakEntity::upgrade) {
            let weak = cx.weak_entity();
            window.defer(cx, move |window, cx| {
                let result = workspace.update(cx, |ws, cx| {
                    ws.duplicate_notebook_file(&path, project, window, cx)
                });
                if let Err(error) = result {
                    let _ = weak.update(cx, |this, cx| {
                        this.message = Some(error.to_string());
                        cx.notify();
                    });
                }
            });
        }
    }

    fn reveal_file_in_finder(&mut self, path: &Path, cx: &mut Context<Self>) {
        #[cfg(target_os = "macos")]
        {
            if let Err(error) = std::process::Command::new("open")
                .arg("-R")
                .arg(path)
                .spawn()
            {
                self.message = Some(format!("Reveal failed: {error}"));
                cx.notify();
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (path, cx);
        }
    }

    fn confirm_delete_file(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let answer = window.prompt(
            PromptLevel::Warning,
            "Delete notebook?",
            Some(&name),
            &["Delete", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |weak, cx| {
            if answer.await.ok() != Some(0) {
                return;
            }
            let _ = weak.update_in(cx, |this, window, cx| {
                if let Some(workspace) = this.workspace.as_ref().and_then(WeakEntity::upgrade) {
                    let weak_nb = cx.weak_entity();
                    window.defer(cx, move |window, cx| {
                        let result = workspace
                            .update(cx, |ws, cx| ws.delete_notebook_file(&path, window, cx));
                        if let Err(error) = result {
                            let _ = weak_nb.update(cx, |this, cx| {
                                this.message = Some(error.to_string());
                                cx.notify();
                            });
                        }
                    });
                }
            });
        })
        .detach();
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
        self.retry_failed_experiment_history(window, cx);
        if self.agents.navigator.open && !Shell::navigator_pinned(window) {
            self.close_project_picker(window, cx);
        } else {
            self.persist_workspace_chrome(cx);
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

    fn render_file_menu_button(
        &self,
        id: impl Into<ElementId>,
        row_group: SharedString,
        file_path: PathBuf,
        project: Option<PathBuf>,
        cx: &Context<Self>,
    ) -> Div {
        let weak = cx.weak_entity();
        div()
            .flex_shrink_0()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                Button::new(id)
                    .xsmall()
                    .ghost()
                    .icon(IconName::Ellipsis)
                    .accessibility_label("Notebook actions")
                    .opacity(0.)
                    .group_hover(row_group, |el| el.opacity(1.))
                    .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                        let p1 = file_path.clone();
                        let p2 = file_path.clone();
                        let p3 = file_path.clone();
                        let p4 = file_path.clone();
                        let proj = project.clone();
                        let w1 = weak.clone();
                        let w2 = weak.clone();
                        let w3 = weak.clone();
                        let w4 = weak.clone();
                        menu.item(
                            PopupMenuItem::new("Rename…").on_click(move |_, window, cx| {
                                let _ = w1.update(cx, |this, cx| {
                                    this.begin_rename_file(p1.clone(), window, cx)
                                });
                            }),
                        )
                        .item(
                            PopupMenuItem::new("Duplicate").on_click(move |_, window, cx| {
                                let _ = w2.update(cx, |this, cx| {
                                    this.duplicate_file(p2.clone(), proj.clone(), window, cx)
                                });
                            }),
                        )
                        .item(
                            PopupMenuItem::new("Reveal in Finder").on_click(move |_, _, cx| {
                                let _ =
                                    w3.update(cx, |this, cx| this.reveal_file_in_finder(&p3, cx));
                            }),
                        )
                        .separator()
                        .item(
                            PopupMenuItem::new("Delete…").on_click(move |_, window, cx| {
                                let _ = w4.update(cx, |this, cx| {
                                    this.confirm_delete_file(p4.clone(), window, cx)
                                });
                            }),
                        )
                    }),
            )
    }

    fn render_inline_rename(
        &self,
        input: &Entity<InputState>,
        colors: Colors,
        cx: &Context<Self>,
    ) -> Div {
        div()
            .flex_1()
            .min_w_0()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if !event.keystroke.modifiers.modified() {
                    if event.keystroke.key == "enter" {
                        this.commit_rename_file(window, cx);
                        window.prevent_default();
                        cx.stop_propagation();
                    } else if event.keystroke.key == "escape" {
                        this.cancel_rename_file(cx);
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                }
            }))
            .child(
                Input::new(input)
                    .small()
                    .bg(colors.ink(0.05))
                    .aria_label("Rename notebook"),
            )
    }

    fn render_outline(&self, colors: Colors, cx: &Context<Self>) -> gpui_kit::Stateful<Div> {
        let headings = self.outline_headings(cx);
        if headings.is_empty() {
            return div()
                .id("notebook-outline-empty")
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .px_3()
                .child(
                    div()
                        .size(px(28.))
                        .bg(colors.ink(0.05))
                        .rounded(px(9.))
                        .border_1()
                        .border_color(colors.stroke())
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(colors.muted)
                        .child(Icon::new(IconName::BookOpen).xsmall()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(colors.muted)
                        .child("No headings"),
                );
        }
        let mut list = div()
            .id("notebook-outline-list")
            .role(Role::List)
            .aria_label("Document outline")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_2()
            .py_2()
            .flex()
            .flex_col()
            .gap(px(1.));
        for (idx, heading) in headings.into_iter().enumerate() {
            let active = self.active == heading.cell_id;
            let cell_id = heading.cell_id.clone();
            let indent = px(6. + f32::from(heading.level.saturating_sub(1).min(3)) * 12.);
            let level_tag = match heading.level {
                1 => "#",
                2 => "##",
                3 => "###",
                _ => "####",
            };
            let cell_badge = format!("{:02}", heading.cell_index + 1);
            list = list.child(
                div()
                    .id(("outline-heading", idx))
                    .h(px(26.))
                    .pl(indent)
                    .pr(px(8.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .cursor_pointer()
                    .rounded(px(7.))
                    .when(active, |el| el.bg(colors.plate_fill(true)))
                    .hover(|el| el.bg(colors.ink(0.07)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.jump_to_cell(&cell_id, window, cx);
                    }))
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_size(px(10.))
                            .text_color(if active {
                                colors.accent
                            } else {
                                colors.ink(0.38)
                            })
                            .child(level_tag),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.))
                            .font_weight(if heading.level == 1 || active {
                                gpui_kit::FontWeight::MEDIUM
                            } else {
                                gpui_kit::FontWeight::NORMAL
                            })
                            .text_color(if active {
                                colors.foreground
                            } else {
                                colors.ink(0.84)
                            })
                            .child(heading.title),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_size(px(10.))
                            .text_color(colors.muted)
                            .child(cell_badge),
                    ),
            );
        }
        list
    }

    pub(crate) fn render_project_picker(
        &mut self,
        colors: Colors,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.bind_project(window, cx);
        let pinned = Shell::navigator_pinned(window);
        let agent_left = crate::preferences::AgentSide::on_left(cx);
        let left_width = self.shell.effective_left_width();
        let left_resizing = self.shell.resizing == Some(SidebarResize::Left);
        let nav_tab = self.shell.navigator_tab;
        let remote_new_thread = (nav_tab == NavigatorTab::Projects
            && self.agents.project.is_some()
            && self.agent_config(cx).is_none()
            && self.has_remote_agent_choices(cx))
        .then(|| self.agent_picker("new-thread", true, None, cx));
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
                    this.agents.navigator.rename_file = None;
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
                    if this.agents.navigator.rename_file.is_some() {
                        this.cancel_rename_file(cx);
                    } else {
                        this.close_project_picker(window, cx);
                    }
                    window.prevent_default();
                    cx.stop_propagation();
                }
            }))
            .occlude()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .min_h_0()
            .w(left_width)
            .h_full()
            .when(agent_left, |p| p.border_l_1())
            .when(!agent_left, |p| p.border_r_1())
            .border_color(colors.stroke())
            .bg(colors.frame)
            .when(pinned, |pane| pane.relative())
            .when(!pinned, |pane| {
                pane.absolute()
                    .when(agent_left, |p| p.right_0())
                    .when(!agent_left, |p| p.left_0())
                    .top_0()
                    .bg(colors.overlay)
                    .shadow_md()
            });
        let project_meta = self.agents.project.as_ref().map(|entity| {
            let p = entity.read(cx);
            (p.root.clone(), p.creating, p.catalog_revision)
        });
        let workspace = self.workspace.as_ref().and_then(WeakEntity::upgrade);
        let nav_tabs = [
            (NavigatorTab::Projects, "nav-tab-projects", "Projects"),
            (NavigatorTab::Outline, "nav-tab-outline", "Outline"),
        ];
        let segmented = nav_tabs.into_iter().fold(
            row()
                .gap(px(2.))
                .p(px(2.))
                .rounded(px(9.))
                .bg(colors.ink(0.05)),
            |bar, (tab, id, name)| {
                let active_tab = nav_tab == tab;
                bar.child(
                    Button::new(id)
                        .small()
                        .ghost()
                        .h(px(22.))
                        .px(px(6.))
                        .when(active_tab, |b| b.bg(colors.plate_fill(true)))
                        .selected(active_tab)
                        .toggled(active_tab)
                        .accessibility_label(name)
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(if active_tab {
                                    gpui_kit::FontWeight::MEDIUM
                                } else {
                                    gpui_kit::FontWeight::NORMAL
                                })
                                .text_color(if active_tab {
                                    colors.foreground
                                } else {
                                    colors.muted
                                })
                                .child(name),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.shell.navigator_tab = tab;
                            this.persist_workspace_chrome(cx);
                            cx.notify();
                        })),
                )
            },
        );
        let mut header = row()
            .flex_nowrap()
            .h(px(PANE_HEADER_HEIGHT))
            .flex_shrink_0()
            .px(px(PANE_INSET))
            .border_b_1()
            .border_color(colors.stroke())
            .justify_between()
            .child(segmented)
            .child(div().flex_1());
        if nav_tab == NavigatorTab::Projects {
            header = header.child(
                Button::new("open-project-folder")
                    .small()
                    .ghost()
                    .icon(IconName::FolderOpen)
                    .accessibility_label("Open project folder")
                    .tooltip("Add Project Folder (⌘⇧O)")
                    .on_click(cx.listener(|this, _, window, cx| this.pick_project(window, cx))),
            );
            if let Some((_, creating, _)) = project_meta {
                if let Some(picker) = remote_new_thread {
                    header = header.child(picker);
                } else {
                    header = header.child(
                        Button::new("new-thread")
                            .small()
                            .ghost()
                            .icon(IconName::Plus)
                            .accessibility_label("New project thread")
                            .tooltip("New Thread")
                            .disabled(creating)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.create_thread(window, cx)),
                            ),
                    );
                }
            }
        }
        if let Some((_, _, catalog_revision)) = project_meta
            && navigator.revision != Some(catalog_revision)
            && let Some(entity) = &self.agents.project
        {
            let project = entity.read(cx);
            navigator.catalog = Arc::new(Catalog::from_project(project, &navigator.query));
            navigator.revision = Some(catalog_revision);
        }
        if !pinned {
            header = header.child(
                Button::new("close-project-picker")
                    .small()
                    .ghost()
                    .icon(IconName::Close)
                    .accessibility_label("Close project agents")
                    .tooltip("Close")
                    .on_click(
                        cx.listener(|this, _, window, cx| this.close_project_picker(window, cx)),
                    ),
            );
        }

        let resize_handle = div()
            .id("left-sidebar-resize-handle")
            .accessibility_id("left-sidebar-resize-handle")
            .test_support()
            .absolute()
            .top_0()
            .bottom_0()
            .when(agent_left, |p| p.left_0())
            .when(!agent_left, |p| p.right_0())
            .w(px(4.))
            .cursor(CursorStyle::ResizeLeftRight)
            .when(left_resizing, |el| el.bg(colors.accent.opacity(0.45)))
            .hover(|s| s.bg(colors.accent.opacity(0.35)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.shell.resizing = Some(SidebarResize::Left);
                    cx.stop_propagation();
                    cx.notify();
                }),
            );

        if nav_tab == NavigatorTab::Outline {
            pane = pane
                .child(header)
                .child(self.render_outline(colors, cx))
                .child(resize_handle);
            let pane = pane.test_support().track_focus(&scope);
            return if pinned {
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
            };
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
        let rename_target = navigator.rename_file.clone();
        let body = if self.agents.project.is_none() {
            div().into_any_element()
        } else if rows.rows.is_empty() {
            div()
                .px_3()
                .py_3()
                .text_xs()
                .text_color(colors.muted)
                .child(if searching {
                    "No matches"
                } else {
                    "No threads"
                })
                .into_any_element()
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
        let projects_section = if let Some(workspace) = workspace {
            let projects = workspace.read(cx).projects(cx);
            let active_project = workspace.read(cx).active_project().map(Path::to_path_buf);
            let has_scratch = workspace.read(cx).has_scratch_tabs();
            let mut tree = div()
                .id("workspace-projects-tree")
                .role(Role::List)
                .aria_label("Projects")
                .max_h(px(260.))
                .overflow_y_scroll()
                .px_2()
                .py_2()
                .flex()
                .flex_col()
                .gap(px(2.));
            for (project_idx, root) in projects.into_iter().enumerate() {
                let is_active_project = active_project.as_ref() == Some(&root);
                let collapsed = workspace.read(cx).is_project_collapsed(&root);
                let name = root.file_name().map_or_else(
                    || root.display().to_string(),
                    |n| n.to_string_lossy().into_owned(),
                );
                let open_tabs = workspace.read(cx).tabs_for_project_for(
                    Some(&root),
                    cx.entity().entity_id(),
                    self,
                    cx,
                );
                let disk_files = if collapsed {
                    Vec::new()
                } else {
                    workspace.update(cx, |ws, _| ws.project_notebooks(&root))
                };
                let ws_toggle = workspace.clone();
                let ws_select = workspace.clone();
                let ws_new_tab = workspace.clone();
                let ws_remove = workspace.clone();
                let root_toggle = root.clone();
                let root_select = root.clone();
                let root_new = root.clone();
                let root_remove = root.clone();
                let group = SharedString::from(format!("proj-row-{project_idx}"));
                let tooltip_root = root.display().to_string();
                tree = tree.child(
                    div()
                        .id(("project-group-row", project_idx))
                        .group(group.clone())
                        .h(px(28.))
                        .px(px(6.))
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .cursor_pointer()
                        .rounded(px(7.))
                        .when(is_active_project, |el| el.bg(colors.ink(0.06)))
                        .hover(|el| el.bg(colors.ink(0.08)))
                        .tooltip(move |w, cx| Tooltip::new(tooltip_root.clone()).build(w, cx))
                        .on_click(move |_, window, cx| {
                            ws_select.update(cx, |ws, cx| {
                                ws.select_project(Some(root_select.clone()), window, cx);
                            });
                        })
                        .child(
                            div()
                                .id(("project-chevron", project_idx))
                                .size(px(16.))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(colors.muted)
                                .hover(|s| s.bg(colors.ink(0.1)).text_color(colors.foreground))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    ws_toggle.update(cx, |ws, cx| {
                                        ws.toggle_project_collapsed(root_toggle.clone(), cx);
                                    });
                                })
                                .child(
                                    Icon::new(if collapsed {
                                        IconName::ChevronRight
                                    } else {
                                        IconName::ChevronDown
                                    })
                                    .xsmall(),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_color(if is_active_project {
                                    colors.accent
                                } else {
                                    colors.muted
                                })
                                .child(
                                    Icon::new(if collapsed {
                                        IconName::Folder
                                    } else {
                                        IconName::FolderOpen
                                    })
                                    .xsmall(),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.))
                                .font_weight(if is_active_project {
                                    gpui_kit::FontWeight::MEDIUM
                                } else {
                                    gpui_kit::FontWeight::NORMAL
                                })
                                .text_color(if is_active_project {
                                    colors.foreground
                                } else {
                                    colors.ink(0.8)
                                })
                                .child(name),
                        )
                        .child(
                            div()
                                .id(("project-new-tab", project_idx))
                                .size(px(18.))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(colors.muted)
                                .opacity(0.)
                                .group_hover(group.clone(), |d| d.opacity(1.))
                                .hover(|s| s.bg(colors.ink(0.12)).text_color(colors.foreground))
                                .tooltip(|w, cx| Tooltip::new("New Notebook Tab").build(w, cx))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(move |_, window, cx| {
                                    cx.stop_propagation();
                                    ws_new_tab.update(cx, |ws, cx| {
                                        ws.new_tab(None, Some(root_new.clone()), window, cx);
                                    });
                                })
                                .child(Icon::new(IconName::Plus).xsmall()),
                        )
                        .child(
                            div()
                                .id(("project-remove", project_idx))
                                .size(px(18.))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(colors.muted)
                                .opacity(0.)
                                .group_hover(group, |d| d.opacity(1.))
                                .hover(|s| s.bg(colors.ink(0.12)).text_color(colors.foreground))
                                .tooltip(|w, cx| Tooltip::new("Remove project").build(w, cx))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    ws_remove.update(cx, |ws, cx| {
                                        ws.remove_project_folder(root_remove.clone(), cx);
                                    });
                                })
                                .child(Icon::new(IconName::Close).xsmall()),
                        ),
                );
                if !collapsed {
                    for tab in &open_tabs {
                        let ws_tab = workspace.clone();
                        let tab_id = tab.id;
                        let is_active = tab.active;
                        let is_ipynb = tab
                            .path
                            .as_deref()
                            .is_some_and(crate::workspace::is_ipynb_path);
                        let row_group = SharedString::from(format!("sidebar-tab-grp-{tab_id}"));
                        let renaming = tab.path.as_ref().and_then(|p| {
                            rename_target
                                .as_ref()
                                .filter(|(rp, _)| {
                                    crate::workspace::same_notebook_path(Some(rp.as_path()), p)
                                })
                                .map(|(_, input)| input)
                        });
                        if let Some(rename_input) = renaming {
                            tree = tree.child(
                                div()
                                    .id(("sidebar-tab-rename", tab_id))
                                    .h(px(28.))
                                    .pl(px(22.))
                                    .pr(px(6.))
                                    .flex()
                                    .items_center()
                                    .child(self.render_inline_rename(rename_input, colors, cx)),
                            );
                            continue;
                        }
                        let menu_btn = tab.path.clone().map(|file_path| {
                            self.render_file_menu_button(
                                ("sidebar-tab-menu", tab_id),
                                row_group.clone(),
                                file_path,
                                Some(root.clone()),
                                cx,
                            )
                        });
                        tree = tree.child(
                            div()
                                .id(("sidebar-tab", tab_id))
                                .group(row_group)
                                .h(px(26.))
                                .pl(px(22.))
                                .pr(px(6.))
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .cursor_pointer()
                                .rounded(px(7.))
                                .when(is_active, |el| el.bg(colors.plate_fill(true)))
                                .hover(|el| el.bg(colors.ink(0.07)))
                                .on_click(move |_, window, cx| {
                                    ws_tab.update(cx, |ws, cx| {
                                        ws.select_tab(tab_id, window, cx);
                                    });
                                })
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_color(if is_active {
                                            colors.accent
                                        } else {
                                            colors.muted
                                        })
                                        .child(Icon::new(IconName::FileText).xsmall()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(12.))
                                        .font_weight(if is_active {
                                            gpui_kit::FontWeight::MEDIUM
                                        } else {
                                            gpui_kit::FontWeight::NORMAL
                                        })
                                        .text_color(if is_active {
                                            colors.foreground
                                        } else {
                                            colors.ink(0.82)
                                        })
                                        .child(tab.title.clone()),
                                )
                                .when(is_ipynb, |el| {
                                    el.child(
                                        div()
                                            .flex_shrink_0()
                                            .px(px(4.))
                                            .bg(colors.ink(0.06))
                                            .font_family(cx.theme().mono_font_family.clone())
                                            .text_size(px(9.))
                                            .text_color(colors.muted)
                                            .child("ipynb"),
                                    )
                                })
                                .when(tab.dirty, |el| {
                                    el.child(
                                        div()
                                            .size(px(6.))
                                            .flex_shrink_0()
                                            .rounded_full()
                                            .bg(colors.accent),
                                    )
                                })
                                .children(menu_btn),
                        );
                    }
                    for (file_idx, file_path) in disk_files.into_iter().enumerate() {
                        if open_tabs.iter().any(|tab| {
                            crate::workspace::same_notebook_path(tab.path.as_deref(), &file_path)
                        }) {
                            continue;
                        }
                        let file_key = project_idx * 1024 + file_idx;
                        let renaming = rename_target
                            .as_ref()
                            .filter(|(rp, _)| {
                                crate::workspace::same_notebook_path(Some(rp.as_path()), &file_path)
                            })
                            .map(|(_, input)| input);
                        if let Some(rename_input) = renaming {
                            tree = tree.child(
                                div()
                                    .id(("sidebar-file-rename", file_key))
                                    .h(px(28.))
                                    .pl(px(22.))
                                    .pr(px(6.))
                                    .flex()
                                    .items_center()
                                    .child(self.render_inline_rename(rename_input, colors, cx)),
                            );
                            continue;
                        }
                        let file_name = file_path.file_name().map_or_else(
                            || file_path.display().to_string(),
                            |n| n.to_string_lossy().into_owned(),
                        );
                        let is_ipynb = crate::workspace::is_ipynb_path(&file_path);
                        let ws_open = workspace.clone();
                        let open_path = file_path.clone();
                        let open_root = root.clone();
                        let row_group = SharedString::from(format!("sidebar-file-grp-{file_key}"));
                        let menu_btn = self.render_file_menu_button(
                            ("sidebar-file-menu", file_key),
                            row_group.clone(),
                            file_path,
                            Some(root.clone()),
                            cx,
                        );
                        tree = tree.child(
                            div()
                                .id(("sidebar-file", file_key))
                                .group(row_group)
                                .h(px(26.))
                                .pl(px(22.))
                                .pr(px(6.))
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .cursor_pointer()
                                .hover(|el| el.bg(colors.ink(0.06)))
                                .on_click(move |_, window, cx| {
                                    ws_open.update(cx, |ws, cx| {
                                        ws.open_path_in_tab(
                                            open_path.clone(),
                                            Some(open_root.clone()),
                                            window,
                                            cx,
                                        );
                                    });
                                })
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_color(colors.ink(0.35))
                                        .child(Icon::new(IconName::FileText).xsmall()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(12.))
                                        .text_color(colors.muted)
                                        .child(file_name),
                                )
                                .when(is_ipynb, |el| {
                                    el.child(
                                        div()
                                            .flex_shrink_0()
                                            .px(px(4.))
                                            .bg(colors.ink(0.06))
                                            .font_family(cx.theme().mono_font_family.clone())
                                            .text_size(px(9.))
                                            .text_color(colors.muted)
                                            .child("ipynb"),
                                    )
                                })
                                .child(menu_btn),
                        );
                    }
                }
            }
            if has_scratch {
                let scratch_tabs = workspace.read(cx).tabs_for_project_for(
                    None,
                    cx.entity().entity_id(),
                    self,
                    cx,
                );
                let ws_scratch_new = workspace.clone();
                tree = tree.child(
                    row()
                        .justify_between()
                        .px(px(6.))
                        .pt(px(4.))
                        .pb(px(2.))
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(colors.muted)
                                .child("Scratch"),
                        )
                        .child(
                            div()
                                .id("scratch-new-tab")
                                .size(px(18.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .text_color(colors.muted)
                                .hover(|s| s.bg(colors.ink(0.1)).text_color(colors.foreground))
                                .tooltip(|w, cx| Tooltip::new("New Tab (⌘T)").build(w, cx))
                                .on_click(move |_, window, cx| {
                                    ws_scratch_new.update(cx, |ws, cx| {
                                        ws.new_tab(None, None, window, cx);
                                    });
                                })
                                .child(Icon::new(IconName::Plus).xsmall()),
                        ),
                );
                for tab in scratch_tabs {
                    let ws_tab = workspace.clone();
                    let tab_id = tab.id;
                    let is_active = tab.active;
                    tree = tree.child(
                        div()
                            .id(("scratch-tab", tab_id))
                            .h(px(26.))
                            .px(px(8.))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .cursor_pointer()
                            .rounded(px(7.))
                            .when(is_active, |el| el.bg(colors.plate_fill(true)))
                            .hover(|el| el.bg(colors.ink(0.07)))
                            .on_click(move |_, window, cx| {
                                ws_tab.update(cx, |ws, cx| {
                                    ws.select_tab(tab_id, window, cx);
                                });
                            })
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_color(if is_active {
                                        colors.accent
                                    } else {
                                        colors.muted
                                    })
                                    .child(Icon::new(IconName::FileText).xsmall()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.))
                                    .font_weight(if is_active {
                                        gpui_kit::FontWeight::MEDIUM
                                    } else {
                                        gpui_kit::FontWeight::NORMAL
                                    })
                                    .text_color(if is_active {
                                        colors.foreground
                                    } else {
                                        colors.ink(0.82)
                                    })
                                    .child(tab.title),
                            )
                            .when(tab.dirty, |el| {
                                el.child(
                                    div()
                                        .size(px(6.))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(colors.accent),
                                )
                            }),
                    );
                }
            }
            if self.agents.project.is_none() {
                tree = tree.child(
                    div()
                        .id("navigator-open-folder")
                        .mt_1()
                        .h(px(28.))
                        .px(px(8.))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .cursor_pointer()
                        .text_size(px(12.))
                        .text_color(colors.muted)
                        .hover(|s| s.bg(colors.ink(0.07)).text_color(colors.foreground))
                        .on_click(cx.listener(|this, _, window, cx| this.pick_project(window, cx)))
                        .child(Icon::new(IconName::FolderOpen).xsmall())
                        .child("Open folder…"),
                );
            }
            Some(tree)
        } else {
            let project_root = project_meta.as_ref().map(|(root, _, _)| root);
            let notebooks = crate::notebook_windows(cx)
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
                    .h(px(26.))
                    .px_2()
                    .justify_start()
                    .when(current, |button| button.bg(colors.plate_fill(true)))
                    .accessibility_label(title.clone())
                    .child(
                        row()
                            .gap(px(6.))
                            .min_w_0()
                            .w_full()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_color(if current { colors.accent } else { colors.muted })
                                    .child(Icon::new(IconName::FileText).xsmall()),
                            )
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
            (!notebooks.is_empty()).then(|| {
                div()
                    .id("open-notebooks")
                    .role(Role::List)
                    .aria_label("Open notebooks")
                    .max_h(px(140.))
                    .overflow_y_scroll()
                    .px_2()
                    .py_2()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .children(notebooks)
            })
        };
        let threads_header = project_meta.as_ref().map(|(_, creating, _)| {
            let new_button = if self.agent_config(cx).is_none() && self.has_remote_agent_choices(cx)
            {
                self.agent_picker("threads-section-new", true, None, cx)
                    .into_any_element()
            } else {
                Button::new("threads-section-new")
                    .small()
                    .ghost()
                    .icon(IconName::Plus)
                    .accessibility_label("New thread")
                    .tooltip("New Thread")
                    .disabled(*creating)
                    .on_click(cx.listener(|this, _, window, cx| this.create_thread(window, cx)))
                    .into_any_element()
            };
            row()
                .h(px(28.))
                .px_3()
                .justify_between()
                .border_t_1()
                .border_color(colors.stroke())
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(colors.muted)
                        .child("Threads"),
                )
                .child(new_button)
        });
        pane = pane
            .child(header)
            .children(projects_section)
            .child(self.branch_navigator(colors, cx))
            .children(threads_header)
            .children(search.map(|input| {
                div()
                    .px(px(PANE_INSET))
                    .pb_1()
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
            )
            .child(resize_handle);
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
        .px_2()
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
                .rounded(px(9.))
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
