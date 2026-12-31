use std::path::PathBuf;

use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, Focusable as _,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, ParentElement as _, Role,
    ScrollStrategy, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    UniformListScrollHandle, WeakEntity, Window,
    component::{
        ActiveTheme as _,
        input::{Input, InputEvent, InputState},
    },
    div,
    prelude::FluentBuilder as _,
    px, uniform_list,
};
use turbobook::protocol::{CellKind, RunScope};

use crate::{
    appearance::Colors,
    notebook::{BranchCommand, ExportFormat, Notebook},
    preferences::{EditingMode, Preferences, ThemePreference},
    workspace::{is_ipynb_path, same_notebook_path},
};

const PALETTE_WIDTH: f32 = 540.;
const ROW_HEIGHT: f32 = 32.;
const MAX_LIST_HEIGHT: f32 = 320.;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PaletteMode {
    Commands,
    QuickOpen,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PaletteAction {
    NewTab,
    NewWindow,
    NewCodeCell,
    NewMarkdownCell,
    Save,
    SaveAs,
    SaveClean,
    Export(ExportFormat),
    RunAll,
    RestartKernel,
    RestartAndRunAll,
    ClearOutputs,
    #[cfg(not(feature = "mac-app-store"))]
    SwitchInterpreter,
    ConnectColabDefault,
    SwitchLocalPython,
    OpenFromDrive,
    OpenColabUrl,
    PushToDrive,
    SyncWithDrive,
    MountColabDrive,
    UploadToColab,
    DownloadFromColab,
    ColabSettings,
    Branch(BranchCommand),
    SplitCell,
    MergeCellBelow,
    UndoStructure,
    RedoStructure,
    ToggleCellCollapse,
    ToggleProjects,
    ToggleOutline,
    ToggleRightPane,
    Find,
    FindReplace,
    SwitchTheme(ThemePreference),
    ToggleEditingMode,
    OpenFolder,
    OpenNotebook,
    Settings,
    SessionDetails,
    ZoomIn,
    ZoomOut,
    ResetZoom,
    SwitchTab(u64),
    OpenFile {
        path: PathBuf,
        project: Option<PathBuf>,
    },
    JumpHeading {
        cell_id: String,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct PaletteItem {
    pub label: String,
    pub detail: Option<String>,
    pub shortcut: Option<&'static str>,
    pub tag: Option<&'static str>,
    pub action: PaletteAction,
}

pub(crate) struct CommandPalette {
    pub mode: PaletteMode,
    pub input: Entity<InputState>,
    _subscription: Subscription,
    pub items: Vec<PaletteItem>,
    pub filtered: Vec<usize>,
    pub selected: usize,
    scroll: UniformListScrollHandle,
    return_focus: Option<FocusHandle>,
}

/// Case-insensitive fuzzy subsequence scorer.
/// Higher scores indicate better matches; returns `None` if `query` is not a subsequence.
pub(crate) fn fuzzy_score(query: &str, candidate: &str) -> Option<i32> {
    let query = query.trim();
    if query.is_empty() {
        return Some(0);
    }
    let q_chars: Vec<char> = query.to_lowercase().chars().collect();
    let c_chars: Vec<char> = candidate.to_lowercase().chars().collect();
    if q_chars.len() > c_chars.len() {
        return None;
    }

    let mut q_idx = 0_usize;
    let mut score = 0_i32;
    let mut prev_match: Option<usize> = None;
    for (c_idx, &ch) in c_chars.iter().enumerate() {
        if q_idx < q_chars.len() && ch == q_chars[q_idx] {
            score += 10;
            if c_idx == 0 {
                score += 24;
            } else {
                let prev = c_chars[c_idx - 1];
                if matches!(prev, ' ' | '/' | '_' | '-' | '.' | ':') {
                    score += 18;
                }
            }
            if let Some(prev_pos) = prev_match {
                if c_idx == prev_pos + 1 {
                    score += 16;
                } else {
                    score -= ((c_idx - prev_pos - 1) as i32).min(12);
                }
            }
            prev_match = Some(c_idx);
            q_idx += 1;
        }
    }
    if q_idx < q_chars.len() {
        return None;
    }
    let q_lower: String = q_chars.into_iter().collect();
    let c_lower: String = c_chars.into_iter().collect();
    if c_lower.starts_with(&q_lower) {
        score += 40;
    } else if c_lower.contains(&q_lower) {
        score += 24;
    }
    score -= (c_lower.len() as i32) / 4;
    Some(score)
}

pub(crate) fn filter_items(items: &[PaletteItem], query: &str) -> Vec<usize> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return (0..items.len()).collect();
    }
    let mut scored: Vec<(i32, usize)> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let label_score = fuzzy_score(trimmed, &item.label).map(|s| s + 30);
            let combined_score = item.detail.as_deref().and_then(|detail| {
                let combined = format!("{} {detail}", item.label);
                fuzzy_score(trimmed, &combined)
            });
            let tag_score = item.tag.and_then(|tag| {
                let combined = format!("{tag} {}", item.label);
                fuzzy_score(trimmed, &combined)
            });
            let best = [label_score, combined_score, tag_score]
                .into_iter()
                .flatten()
                .max()?;
            Some((best, index))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, index)| index).collect()
}

fn branch_item(command: BranchCommand) -> PaletteItem {
    PaletteItem {
        label: command.label().into(),
        detail: None,
        shortcut: None,
        tag: Some("Branches"),
        action: PaletteAction::Branch(command),
    }
}

pub(crate) fn command_catalog() -> Vec<PaletteItem> {
    vec![
        PaletteItem {
            label: "New Tab".into(),
            detail: None,
            shortcut: Some("⌘T"),
            tag: None,
            action: PaletteAction::NewTab,
        },
        PaletteItem {
            label: "New Window".into(),
            detail: None,
            shortcut: Some("⌘N"),
            tag: None,
            action: PaletteAction::NewWindow,
        },
        PaletteItem {
            label: "New Code Cell".into(),
            detail: None,
            shortcut: None,
            tag: None,
            action: PaletteAction::NewCodeCell,
        },
        PaletteItem {
            label: "New Markdown Cell".into(),
            detail: None,
            shortcut: None,
            tag: None,
            action: PaletteAction::NewMarkdownCell,
        },
        PaletteItem {
            label: "Save".into(),
            detail: None,
            shortcut: Some("⌘S"),
            tag: None,
            action: PaletteAction::Save,
        },
        PaletteItem {
            label: "Save As…".into(),
            detail: None,
            shortcut: Some("⌘⇧S"),
            tag: None,
            action: PaletteAction::SaveAs,
        },
        PaletteItem {
            label: "Save Clean (Strip Outputs)".into(),
            detail: None,
            shortcut: None,
            tag: None,
            action: PaletteAction::SaveClean,
        },
        PaletteItem {
            label: "Export as Jupyter (.ipynb)".into(),
            detail: None,
            shortcut: None,
            tag: Some("Export"),
            action: PaletteAction::Export(ExportFormat::Ipynb),
        },
        PaletteItem {
            label: "Export as Python (.py)".into(),
            detail: None,
            shortcut: None,
            tag: Some("Export"),
            action: PaletteAction::Export(ExportFormat::Py),
        },
        PaletteItem {
            label: "Export as Markdown (.md)".into(),
            detail: None,
            shortcut: None,
            tag: Some("Export"),
            action: PaletteAction::Export(ExportFormat::Md),
        },
        PaletteItem {
            label: "Export as HTML (.html)".into(),
            detail: None,
            shortcut: None,
            tag: Some("Export"),
            action: PaletteAction::Export(ExportFormat::Html),
        },
        PaletteItem {
            label: "Run All Cells".into(),
            detail: None,
            shortcut: Some("⌘⌥R"),
            tag: Some("Kernel"),
            action: PaletteAction::RunAll,
        },
        PaletteItem {
            label: "Restart Kernel".into(),
            detail: None,
            shortcut: None,
            tag: Some("Kernel"),
            action: PaletteAction::RestartKernel,
        },
        PaletteItem {
            label: "Restart Kernel & Run All".into(),
            detail: None,
            shortcut: None,
            tag: Some("Kernel"),
            action: PaletteAction::RestartAndRunAll,
        },
        PaletteItem {
            label: "Clear All Outputs".into(),
            detail: None,
            shortcut: None,
            tag: Some("Kernel"),
            action: PaletteAction::ClearOutputs,
        },
        #[cfg(not(feature = "mac-app-store"))]
        PaletteItem {
            label: "Switch Interpreter…".into(),
            detail: None,
            shortcut: None,
            tag: Some("Kernel"),
            action: PaletteAction::SwitchInterpreter,
        },
        PaletteItem {
            label: "Connect Google Colab Runtime".into(),
            detail: None,
            shortcut: None,
            tag: Some("Colab"),
            action: PaletteAction::ConnectColabDefault,
        },
        PaletteItem {
            label: "Switch to Local Python".into(),
            detail: None,
            shortcut: None,
            tag: Some("Colab"),
            action: PaletteAction::SwitchLocalPython,
        },
        PaletteItem {
            label: "Open from Google Drive…".into(),
            detail: None,
            shortcut: None,
            tag: Some("Drive"),
            action: PaletteAction::OpenFromDrive,
        },
        PaletteItem {
            label: "Open Google Colab URL…".into(),
            detail: None,
            shortcut: None,
            tag: Some("Drive"),
            action: PaletteAction::OpenColabUrl,
        },
        PaletteItem {
            label: "Push Notebook to Google Drive…".into(),
            detail: None,
            shortcut: None,
            tag: Some("Drive"),
            action: PaletteAction::PushToDrive,
        },
        PaletteItem {
            label: "Sync with Google Drive".into(),
            detail: None,
            shortcut: None,
            tag: Some("Drive"),
            action: PaletteAction::SyncWithDrive,
        },
        PaletteItem {
            label: "Mount Google Drive Cell (Colab)".into(),
            detail: None,
            shortcut: None,
            tag: Some("Colab"),
            action: PaletteAction::MountColabDrive,
        },
        PaletteItem {
            label: "Upload File to Colab…".into(),
            detail: None,
            shortcut: None,
            tag: Some("Colab"),
            action: PaletteAction::UploadToColab,
        },
        PaletteItem {
            label: "Download File from Colab…".into(),
            detail: None,
            shortcut: None,
            tag: Some("Colab"),
            action: PaletteAction::DownloadFromColab,
        },
        PaletteItem {
            label: "Colab Settings…".into(),
            detail: None,
            shortcut: None,
            tag: Some("Colab"),
            action: PaletteAction::ColabSettings,
        },
        branch_item(BranchCommand::Library),
        branch_item(BranchCommand::Mark),
        branch_item(BranchCommand::Save),
        branch_item(BranchCommand::Fork),
        branch_item(BranchCommand::Compare),
        PaletteItem {
            label: "Split Cell at Cursor".into(),
            detail: None,
            shortcut: Some("⌘⇧-"),
            tag: Some("Cell"),
            action: PaletteAction::SplitCell,
        },
        PaletteItem {
            label: "Merge Cell Below".into(),
            detail: None,
            shortcut: Some("⌘⇧M"),
            tag: Some("Cell"),
            action: PaletteAction::MergeCellBelow,
        },
        PaletteItem {
            label: "Undo Cell Structure".into(),
            detail: None,
            shortcut: None,
            tag: Some("Cell"),
            action: PaletteAction::UndoStructure,
        },
        PaletteItem {
            label: "Redo Cell Structure".into(),
            detail: None,
            shortcut: None,
            tag: Some("Cell"),
            action: PaletteAction::RedoStructure,
        },
        PaletteItem {
            label: "Toggle Collapse Cell".into(),
            detail: None,
            shortcut: Some("zc / zo"),
            tag: Some("Cell"),
            action: PaletteAction::ToggleCellCollapse,
        },
        PaletteItem {
            label: "Toggle Projects Sidebar".into(),
            detail: None,
            shortcut: Some("⌘B"),
            tag: Some("View"),
            action: PaletteAction::ToggleProjects,
        },
        PaletteItem {
            label: "Toggle Outline".into(),
            detail: None,
            shortcut: None,
            tag: Some("View"),
            action: PaletteAction::ToggleOutline,
        },
        PaletteItem {
            label: "Toggle Right Pane".into(),
            detail: None,
            shortcut: Some("⌘⌥B"),
            tag: Some("View"),
            action: PaletteAction::ToggleRightPane,
        },
        PaletteItem {
            label: "Find".into(),
            detail: None,
            shortcut: Some("⌘F"),
            tag: None,
            action: PaletteAction::Find,
        },
        PaletteItem {
            label: "Find and Replace".into(),
            detail: None,
            shortcut: Some("⌘⌥F"),
            tag: None,
            action: PaletteAction::FindReplace,
        },
        PaletteItem {
            label: "Switch Theme: System".into(),
            detail: None,
            shortcut: None,
            tag: Some("Theme"),
            action: PaletteAction::SwitchTheme(ThemePreference::System),
        },
        PaletteItem {
            label: "Switch Theme: Light".into(),
            detail: None,
            shortcut: None,
            tag: Some("Theme"),
            action: PaletteAction::SwitchTheme(ThemePreference::Light),
        },
        PaletteItem {
            label: "Switch Theme: Dark".into(),
            detail: None,
            shortcut: None,
            tag: Some("Theme"),
            action: PaletteAction::SwitchTheme(ThemePreference::Dark),
        },
        PaletteItem {
            label: "Toggle Vim / Standard Mode".into(),
            detail: None,
            shortcut: None,
            tag: Some("Editor"),
            action: PaletteAction::ToggleEditingMode,
        },
        PaletteItem {
            label: "Open Folder…".into(),
            detail: None,
            shortcut: Some("⌘⇧O"),
            tag: None,
            action: PaletteAction::OpenFolder,
        },
        PaletteItem {
            label: "Open Notebook…".into(),
            detail: None,
            shortcut: Some("⌘O"),
            tag: None,
            action: PaletteAction::OpenNotebook,
        },
        PaletteItem {
            label: "Settings…".into(),
            detail: None,
            shortcut: Some("⌘,"),
            tag: None,
            action: PaletteAction::Settings,
        },
        PaletteItem {
            label: "Session Details…".into(),
            detail: None,
            shortcut: None,
            tag: None,
            action: PaletteAction::SessionDetails,
        },
        PaletteItem {
            label: "Zoom In".into(),
            detail: None,
            shortcut: Some("⌘="),
            tag: Some("View"),
            action: PaletteAction::ZoomIn,
        },
        PaletteItem {
            label: "Zoom Out".into(),
            detail: None,
            shortcut: Some("⌘-"),
            tag: Some("View"),
            action: PaletteAction::ZoomOut,
        },
        PaletteItem {
            label: "Reset Zoom".into(),
            detail: None,
            shortcut: Some("⌘0"),
            tag: Some("View"),
            action: PaletteAction::ResetZoom,
        },
    ]
}

impl CommandPalette {
    pub(crate) fn has_focus(&self, window: &Window, cx: &App) -> bool {
        self.input.read(cx).focus_handle(cx).is_focused(window)
    }

    pub(crate) fn update_query(&mut self, query: &str) {
        self.filtered = filter_items(&self.items, query);
        self.selected = 0;
        self.scroll = UniformListScrollHandle::new();
    }

    pub(crate) fn move_selection(&mut self, delta: isize) {
        if self.filtered.is_empty() {
            self.selected = 0;
            return;
        }
        let len = self.filtered.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(len) as usize;
        self.scroll
            .scroll_to_item(self.selected, ScrollStrategy::Nearest);
    }

    pub(crate) fn selected_action(&self) -> Option<PaletteAction> {
        let idx = *self.filtered.get(self.selected)?;
        self.items.get(idx).map(|item| item.action.clone())
    }
}

impl Notebook {
    pub(crate) fn open_palette(
        &mut self,
        mode: PaletteMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(existing) = &self.palette
            && existing.mode == mode
        {
            self.close_palette(window, cx);
            return;
        }
        let return_focus = self
            .palette
            .as_ref()
            .and_then(|p| p.return_focus.clone())
            .or_else(|| window.focused(cx));
        let items = match mode {
            PaletteMode::Commands => command_catalog(),
            PaletteMode::QuickOpen => self.quick_open_catalog(cx),
        };
        let placeholder = match mode {
            PaletteMode::Commands => "Command…",
            PaletteMode::QuickOpen => "File, tab, heading…",
        };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let subscription = cx.subscribe(&input, |notebook, input, event: &InputEvent, cx| {
            if !matches!(event, InputEvent::Change) {
                return;
            }
            let query = input.read(cx).value().to_string();
            if let Some(palette) = &mut notebook.palette {
                palette.update_query(&query);
                cx.notify();
            }
        });
        input.read(cx).focus_handle(cx).focus(window, cx);
        let filtered = (0..items.len()).collect();
        self.palette = Some(CommandPalette {
            mode,
            input,
            _subscription: subscription,
            items,
            filtered,
            selected: 0,
            scroll: UniformListScrollHandle::new(),
            return_focus,
        });
        cx.notify();
    }

    pub(crate) fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(palette) = self.palette.take() else {
            return;
        };
        if let Some(focus) = palette.return_focus {
            focus.focus(window, cx);
        } else {
            self.focus_active_cell(window, cx);
        }
        cx.notify();
    }

    fn quick_open_catalog(&self, cx: &mut Context<Self>) -> Vec<PaletteItem> {
        let mut items = Vec::new();
        let mut open_paths: Vec<PathBuf> = Vec::new();
        if let Some(workspace) = self.workspace.as_ref().and_then(WeakEntity::upgrade) {
            let tabs = workspace
                .read(cx)
                .all_tabs_for(cx.entity().entity_id(), self, cx);
            for tab in tabs {
                if let Some(path) = &tab.path {
                    open_paths.push(path.clone());
                }
                let detail = tab
                    .path
                    .as_deref()
                    .and_then(|p| p.parent())
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().into_owned());
                items.push(PaletteItem {
                    label: tab.title,
                    detail,
                    shortcut: None,
                    tag: Some("Tab"),
                    action: PaletteAction::SwitchTab(tab.id),
                });
            }
            let files = workspace.update(cx, |ws, cx| ws.all_discovered_files(cx));
            for (root, path) in files {
                if open_paths
                    .iter()
                    .any(|open| same_notebook_path(Some(open.as_path()), &path))
                {
                    continue;
                }
                let label = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                let detail = path
                    .strip_prefix(&root)
                    .ok()
                    .and_then(|rel| rel.parent())
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(|p| p.display().to_string())
                    .or_else(|| root.file_name().map(|n| n.to_string_lossy().into_owned()));
                let tag = if is_ipynb_path(&path) {
                    Some("ipynb")
                } else {
                    Some("File")
                };
                items.push(PaletteItem {
                    label,
                    detail,
                    shortcut: None,
                    tag,
                    action: PaletteAction::OpenFile {
                        path,
                        project: Some(root),
                    },
                });
            }
        }
        for heading in self.outline_headings(cx) {
            let tag = match heading.level {
                1 => Some("H1"),
                2 => Some("H2"),
                3 => Some("H3"),
                _ => Some("H4"),
            };
            items.push(PaletteItem {
                label: heading.title,
                detail: Some(format!("Cell {:02}", heading.cell_index + 1)),
                shortcut: None,
                tag,
                action: PaletteAction::JumpHeading {
                    cell_id: heading.cell_id,
                },
            });
        }
        items
    }

    pub(crate) fn execute_palette_action(
        &mut self,
        action: PaletteAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_palette(window, cx);
        match action {
            PaletteAction::NewTab => {
                if let Some(workspace) = self.workspace.as_ref().and_then(WeakEntity::upgrade) {
                    window.defer(cx, move |window, cx| {
                        workspace.update(cx, |ws, cx| ws.new_tab(None, None, window, cx));
                    });
                }
            }
            PaletteAction::NewWindow => crate::open_new_window(cx),
            PaletteAction::NewCodeCell => {
                self.add_cell_with_kind(None, CellKind::Code, window, cx);
            }
            PaletteAction::NewMarkdownCell => {
                self.add_cell_with_kind(None, CellKind::Markdown, window, cx);
            }
            PaletteAction::Save => self.save(false, false, window, cx),
            PaletteAction::SaveAs => self.save(true, false, window, cx),
            PaletteAction::SaveClean => self.save_clean(window, cx),
            PaletteAction::Export(format) => self.export_as(format, window, cx),
            PaletteAction::RunAll => self.run_range(RunScope::All, None, window, cx),
            PaletteAction::RestartKernel => self.restart_kernel(None, window, cx),
            PaletteAction::RestartAndRunAll => self.restart_and_run_all(window, cx),
            PaletteAction::ClearOutputs => self.clear_outputs(None, window, cx),
            #[cfg(not(feature = "mac-app-store"))]
            PaletteAction::SwitchInterpreter => self.switch_interpreter(window, cx),
            PaletteAction::ConnectColabDefault => self.connect_colab_default(window, cx),
            PaletteAction::SwitchLocalPython => self.switch_backend(
                turbobook::colab::KernelTarget::Local { python: None },
                window,
                cx,
            ),
            PaletteAction::OpenFromDrive => self.open_drive_modal(false, window, cx),
            PaletteAction::OpenColabUrl => self.open_drive_modal(true, window, cx),
            PaletteAction::PushToDrive => self.push_notebook_to_drive(window, cx),
            PaletteAction::SyncWithDrive => self.sync_notebook_with_drive(false, false, window, cx),
            PaletteAction::MountColabDrive => self.insert_mount_drive_cell(window, cx),
            PaletteAction::UploadToColab => self.upload_file_to_colab(window, cx),
            PaletteAction::DownloadFromColab => self.open_colab_download_modal(window, cx),
            PaletteAction::ColabSettings => cx.defer(crate::appearance::open_colab_settings),
            PaletteAction::Branch(command) => {
                self.branch_command(command, self.active.clone(), window, cx)
            }
            PaletteAction::SplitCell => self.split_active_cell(window, cx),
            PaletteAction::MergeCellBelow => self.merge_active_cell_below(window, cx),
            PaletteAction::UndoStructure => self.undo_structure(window, cx),
            PaletteAction::RedoStructure => self.redo_structure(window, cx),
            PaletteAction::ToggleCellCollapse => {
                let id = self.active.clone();
                if !id.is_empty() {
                    self.toggle_cell_collapsed(&id, cx);
                }
            }
            PaletteAction::ToggleProjects => self.show_project_picker(window, cx),
            PaletteAction::ToggleOutline => self.show_outline(window, cx),
            PaletteAction::ToggleRightPane => self.toggle_pane(window, cx),
            PaletteAction::Find => self.open_find_bar(false, window, cx),
            PaletteAction::FindReplace => self.open_find_bar(true, window, cx),
            PaletteAction::SwitchTheme(theme) => {
                let mut prefs = Preferences::current(cx);
                if prefs.theme != theme {
                    prefs.theme = theme;
                    match prefs.save(cx) {
                        Ok(outcome) => {
                            if let Some(warning) = outcome.into_durability_warning() {
                                self.message = Some(warning);
                                cx.notify();
                            }
                        }
                        Err(error) => {
                            self.message = Some(error.to_string());
                            cx.notify();
                        }
                    }
                }
            }
            PaletteAction::ToggleEditingMode => {
                let mut prefs = Preferences::current(cx);
                prefs.editing_mode = match prefs.editing_mode {
                    EditingMode::Vim => EditingMode::Standard,
                    EditingMode::Standard => EditingMode::Vim,
                };
                let _ = prefs.save(cx);
                self.refresh_editing_mode(cx);
                cx.notify();
            }
            PaletteAction::OpenFolder => self.pick_project(window, cx),
            PaletteAction::OpenNotebook => crate::pick_notebook_dialog(cx),
            PaletteAction::Settings => cx.defer(crate::appearance::open_settings),
            PaletteAction::SessionDetails => self.session_details(window, cx),
            PaletteAction::ZoomIn => crate::adjust_font_size(Some(1), cx),
            PaletteAction::ZoomOut => crate::adjust_font_size(Some(-1), cx),
            PaletteAction::ResetZoom => crate::adjust_font_size(None, cx),
            PaletteAction::SwitchTab(tab_id) => {
                if let Some(workspace) = self.workspace.as_ref().and_then(WeakEntity::upgrade) {
                    window.defer(cx, move |window, cx| {
                        workspace.update(cx, |ws, cx| ws.select_tab(tab_id, window, cx));
                    });
                }
            }
            PaletteAction::OpenFile { path, project } => {
                if let Some(workspace) = self.workspace.as_ref().and_then(WeakEntity::upgrade) {
                    window.defer(cx, move |window, cx| {
                        workspace.update(cx, |ws, cx| {
                            ws.open_path_in_tab(path, project, window, cx);
                        });
                    });
                }
            }
            PaletteAction::JumpHeading { cell_id } => {
                self.jump_to_cell(&cell_id, window, cx);
            }
        }
    }

    pub(crate) fn render_palette(
        &self,
        colors: Colors,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let palette = self.palette.as_ref()?;
        let mode_badge = match palette.mode {
            PaletteMode::Commands => ">",
            PaletteMode::QuickOpen => "⌘P",
        };
        let count = palette.filtered.len();
        let scroll = palette.scroll.clone();
        let weak = cx.weak_entity();
        let list_height = ((count.max(1) as f32) * ROW_HEIGHT).min(MAX_LIST_HEIGHT);
        let results: AnyElement = if count == 0 {
            div()
                .id("command-palette-empty")
                .h(px(40.))
                .px_3()
                .flex()
                .items_center()
                .text_xs()
                .text_color(colors.muted)
                .child("No matches")
                .into_any_element()
        } else {
            uniform_list("command-palette-list", count, move |range, _, cx| {
                let Some(book_entity) = weak.upgrade() else {
                    return Vec::new();
                };
                let book = book_entity.read(cx);
                let Some(palette) = book.palette.as_ref() else {
                    return Vec::new();
                };
                let mono = cx.theme().mono_font_family.clone();
                range
                    .filter_map(|row_idx| {
                        let item_idx = *palette.filtered.get(row_idx)?;
                        let item = palette.items.get(item_idx)?;
                        let selected = row_idx == palette.selected;
                        let action = item.action.clone();
                        let click_weak = weak.clone();
                        Some(
                            div()
                                .id(("palette-row", row_idx))
                                .role(Role::ListBoxOption)
                                .aria_selected(selected)
                                .h(px(ROW_HEIGHT))
                                .w_full()
                                .px_3()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .cursor_pointer()
                                .border_l_2()
                                .border_color(if selected {
                                    colors.accent
                                } else {
                                    gpui_kit::transparent_black()
                                })
                                .when(selected, |el| el.bg(colors.plate_fill(true)))
                                .hover(|el| el.bg(colors.ink(0.06)))
                                .on_click(move |_, window, cx| {
                                    let _ = click_weak.update(cx, |this, cx| {
                                        this.execute_palette_action(action.clone(), window, cx);
                                    });
                                })
                                .children(item.tag.map(|tag| {
                                    div()
                                        .flex_shrink_0()
                                        .px(px(5.))
                                        .py(px(1.))
                                        .bg(colors.ink(0.06))
                                        .font_family(mono.clone())
                                        .text_size(px(10.))
                                        .text_color(colors.muted)
                                        .child(tag)
                                }))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .truncate()
                                                .text_size(px(12.))
                                                .font_weight(if selected {
                                                    gpui_kit::FontWeight::MEDIUM
                                                } else {
                                                    gpui_kit::FontWeight::NORMAL
                                                })
                                                .text_color(colors.foreground)
                                                .child(SharedString::from(item.label.clone())),
                                        )
                                        .children(item.detail.as_ref().map(|detail| {
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_size(px(11.))
                                                .text_color(colors.muted)
                                                .child(SharedString::from(detail.clone()))
                                        })),
                                )
                                .children(item.shortcut.map(|keycap| {
                                    div()
                                        .flex_shrink_0()
                                        .px(px(5.))
                                        .py(px(1.))
                                        .rounded(px(9.))
                                        .border_1()
                                        .border_color(colors.stroke())
                                        .bg(colors.ink(0.04))
                                        .font_family(mono.clone())
                                        .text_size(px(10.))
                                        .text_color(colors.muted)
                                        .child(keycap)
                                }))
                                .into_any_element(),
                        )
                    })
                    .collect()
            })
            .track_scroll(&scroll)
            .h(px(list_height))
            .w_full()
            .into_any_element()
        };

        let mono = cx.theme().mono_font_family.clone();
        let modal = div()
            .id("command-palette")
            .role(Role::Dialog)
            .aria_label(match palette.mode {
                PaletteMode::Commands => "Command Palette",
                PaletteMode::QuickOpen => "Quick Open",
            })
            .w(px(PALETTE_WIDTH))
            .max_w_full()
            .bg(colors.overlay)
            .rounded(px(9.))
            .border_1()
            .border_color(colors.border)
            .shadow_lg()
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let key = &event.keystroke;
                let no_mods = !key.modifiers.modified();
                if no_mods && key.key == "escape" {
                    this.close_palette(window, cx);
                    window.prevent_default();
                    cx.stop_propagation();
                } else if (no_mods && key.key == "down")
                    || (key.modifiers.control && !key.modifiers.platform && key.key == "n")
                {
                    if let Some(palette) = &mut this.palette {
                        palette.move_selection(1);
                        cx.notify();
                    }
                    window.prevent_default();
                    cx.stop_propagation();
                } else if (no_mods && key.key == "up")
                    || (key.modifiers.control && !key.modifiers.platform && key.key == "p")
                {
                    if let Some(palette) = &mut this.palette {
                        palette.move_selection(-1);
                        cx.notify();
                    }
                    window.prevent_default();
                    cx.stop_propagation();
                } else if no_mods && key.key == "enter" {
                    if let Some(action) = this.palette.as_ref().and_then(|p| p.selected_action()) {
                        this.execute_palette_action(action, window, cx);
                    } else {
                        this.close_palette(window, cx);
                    }
                    window.prevent_default();
                    cx.stop_propagation();
                }
            }))
            .child(
                div()
                    .h(px(40.))
                    .px_3()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .border_b_1()
                    .border_color(colors.stroke())
                    .child(
                        div()
                            .flex_shrink_0()
                            .px(px(5.))
                            .py(px(2.))
                            .bg(colors.ink(0.06))
                            .font_family(mono.clone())
                            .text_size(px(11.))
                            .text_color(colors.accent)
                            .child(mode_badge),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&palette.input)
                                .appearance(false)
                                .bordered(false)
                                .aria_label("Filter"),
                        ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .px(px(5.))
                            .py(px(1.))
                            .rounded(px(9.))
                            .border_1()
                            .border_color(colors.stroke())
                            .bg(colors.ink(0.04))
                            .font_family(mono)
                            .text_size(px(10.))
                            .text_color(colors.muted)
                            .child("Esc"),
                    ),
            )
            .child(results);

        Some(
            div()
                .id("command-palette-backdrop")
                .absolute()
                .inset_0()
                .occlude()
                .bg(gpui_kit::black().opacity(if colors.dark { 0.42 } else { 0.16 }))
                .flex()
                .justify_center()
                .items_start()
                .pt(px(64.))
                .px_4()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.close_palette(window, cx)),
                )
                .child(modal)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_matcher_ranks_prefix_and_word_boundary_matches_first() {
        let items = command_catalog();
        let all = filter_items(&items, "");
        assert_eq!(all.len(), items.len());

        let export = filter_items(&items, "exip");
        assert!(!export.is_empty());
        assert_eq!(
            items[export[0]].action,
            PaletteAction::Export(ExportFormat::Ipynb)
        );

        let restart = filter_items(&items, "rk");
        assert!(
            restart
                .iter()
                .any(|&i| items[i].action == PaletteAction::RestartKernel)
        );

        assert!(filter_items(&items, "zzzznotacommand").is_empty());
        assert!(fuzzy_score("sc", "Save Clean") > fuzzy_score("sc", "Switch Theme: Light"));
    }

    #[gpui_kit::test]
    fn command_palette_and_quick_open_shortcuts_filter_and_execute(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use crate::{appearance::NavigatorTab, workspace::Workspace};
        use gpui_kit::{
            Bounds, WindowBounds, WindowOptions, point, size, test::TestWindowExt as _,
        };
        use turbobook::protocol::Cell;

        let dir = tempfile::tempdir().unwrap();
        let prefs_path = dir.path().join("settings.json");
        let proj = dir.path().join("demo_proj");
        std::fs::create_dir_all(&proj).unwrap();
        let nb_tb = proj.join("analysis.tb");
        let nb_ipynb = proj.join("explore.ipynb");
        std::fs::write(&nb_tb, b"").unwrap();
        std::fs::write(&nb_ipynb, b"{}").unwrap();

        let handle = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::preferences::load(prefs_path, cx).unwrap();
            crate::appearance::init(cx);
            crate::menu(cx);
            crate::appearance::open_window(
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

        // Attach project & populate notebook with a Markdown heading cell.
        cx.update_window(handle, |root, window, cx| {
            let root = root.downcast::<gpui_kit::base::Root>().unwrap();
            let ws = root
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            ws.update(cx, |ws, cx| {
                ws.add_project_folder(proj.clone(), window, cx);
            });
            let book = ws.read(cx).active_notebook();
            book.update(cx, |book, cx| {
                let mut snapshot = crate::notebook::tests::state(1, "x = 1");
                snapshot.cells.push(Cell {
                    id: "heading-cell".into(),
                    kind: CellKind::Markdown,
                    source: "# Findings\n## Quarterly Results".into(),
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
                book.receive(snapshot, window, cx);
                book.enter_now("cell", false, false, window, cx);
            });
        })
        .unwrap();

        // Cmd+Shift+P opens Command Palette; typing "toggle outline" + Enter toggles Outline sidebar.
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.press("cmd-shift-p", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |root, window, cx| {
            window.render_frame(cx);
            let root = root.downcast::<gpui_kit::base::Root>().unwrap();
            let ws = root
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            let book = ws.read(cx).active_notebook();
            let palette = book.read(cx).palette.as_ref().expect("palette open");
            assert_eq!(palette.mode, PaletteMode::Commands);
        })
        .unwrap();
        cx.simulate_input(handle, "toggle outline");
        cx.run_until_parked();
        cx.update_window(handle, |root, window, cx| {
            let root = root.downcast::<gpui_kit::base::Root>().unwrap();
            let ws = root
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            let book = ws.read(cx).active_notebook();
            assert_eq!(
                book.read(cx).palette.as_ref().unwrap().selected_action(),
                Some(PaletteAction::ToggleOutline)
            );
            window.render_frame(cx);
            window.press("enter", cx);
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
            let book = ws.read(cx).active_notebook();
            let book = book.read(cx);
            assert!(book.palette.is_none());
            assert!(book.project_picker_open());
            assert_eq!(book.shell.navigator_tab, NavigatorTab::Outline);
        })
        .unwrap();

        // Cmd+P opens Quick Open showing tabs, discovered .ipynb file, and Markdown headings!
        cx.update_window(handle, |_, window, cx| {
            window.press("cmd-p", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |root, window, cx| {
            window.render_frame(cx);
            let root = root.downcast::<gpui_kit::base::Root>().unwrap();
            let ws = root
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            let book = ws.read(cx).active_notebook();
            let palette = book.read(cx).palette.as_ref().expect("quick open visible");
            assert_eq!(palette.mode, PaletteMode::QuickOpen);
            assert!(palette.items.iter().any(|item| item.tag == Some("Tab")));
            assert!(
                palette
                    .items
                    .iter()
                    .any(|item| item.label == "explore.ipynb" && item.tag == Some("ipynb"))
            );
            assert!(
                palette
                    .items
                    .iter()
                    .any(|item| item.label == "Quarterly Results" && item.tag == Some("H2"))
            );
        })
        .unwrap();
        cx.simulate_input(handle, "Quarterly");
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.press("enter", cx);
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
            let book = ws.read(cx).active_notebook();
            assert_eq!(book.read(cx).active, "heading-cell");
        })
        .unwrap();
    }
}
