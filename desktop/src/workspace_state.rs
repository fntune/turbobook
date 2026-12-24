use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result};
use gpui_kit::{App, Global};
use serde::{Deserialize, Serialize};

pub(crate) const DEFAULT_LEFT_WIDTH: f32 = 248.;
pub(crate) const MIN_LEFT_WIDTH: f32 = 180.;
pub(crate) const MAX_LEFT_WIDTH: f32 = 420.;

pub(crate) const DEFAULT_RIGHT_WIDTH: f32 = 360.;
pub(crate) const MIN_RIGHT_WIDTH: f32 = 260.;
pub(crate) const MAX_RIGHT_WIDTH: f32 = 520.;

fn default_left_width() -> f32 {
    DEFAULT_LEFT_WIDTH
}

fn default_right_width() -> f32 {
    DEFAULT_RIGHT_WIDTH
}

pub(crate) fn clamp_left_width(width: f32) -> f32 {
    if width.is_finite() {
        width.clamp(MIN_LEFT_WIDTH, MAX_LEFT_WIDTH)
    } else {
        DEFAULT_LEFT_WIDTH
    }
}

pub(crate) fn clamp_right_width(width: f32) -> f32 {
    if width.is_finite() {
        width.clamp(MIN_RIGHT_WIDTH, MAX_RIGHT_WIDTH)
    } else {
        DEFAULT_RIGHT_WIDTH
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct RemoteTab {
    pub connection: turbobook::hosting::SshConnection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct SavedTab {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteTab>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct WorkspaceState {
    #[serde(default)]
    pub left_sidebar_open: bool,
    #[serde(default)]
    pub right_sidebar_open: bool,
    #[serde(default = "default_left_width")]
    pub left_sidebar_width: f32,
    #[serde(default = "default_right_width")]
    pub right_sidebar_width: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_project: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub collapsed_projects: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_tabs: Vec<SavedTab>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tab_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_remote: Option<RemoteTab>,
}

impl Default for WorkspaceState {
    fn default() -> Self {
        Self {
            left_sidebar_open: false,
            right_sidebar_open: false,
            left_sidebar_width: DEFAULT_LEFT_WIDTH,
            right_sidebar_width: DEFAULT_RIGHT_WIDTH,
            active_project: None,
            collapsed_projects: Vec::new(),
            open_tabs: Vec::new(),
            active_tab_path: None,
            active_remote: None,
        }
    }
}

impl Global for WorkspaceState {}

struct WorkspaceStateFile(PathBuf);
impl Global for WorkspaceStateFile {}

impl WorkspaceState {
    pub(crate) fn normalized(mut self) -> Self {
        self.left_sidebar_width = clamp_left_width(self.left_sidebar_width);
        self.right_sidebar_width = clamp_right_width(self.right_sidebar_width);
        self
    }

    pub(crate) fn current(cx: &App) -> Self {
        cx.try_global::<Self>().cloned().unwrap_or_default()
    }

    pub(crate) fn has_persistence(cx: &App) -> bool {
        cx.has_global::<WorkspaceStateFile>()
    }

    pub(crate) fn save(self, cx: &mut App) -> Result<()> {
        let normalized = self.normalized();
        if let Some(file) = cx.try_global::<WorkspaceStateFile>() {
            save_to_path(&normalized, &file.0)?;
        }
        cx.set_global(normalized);
        Ok(())
    }
}

pub(crate) fn load_from_path(path: &Path) -> Result<WorkspaceState> {
    let state: WorkspaceState = match fs::read(path) {
        Ok(data) => {
            serde_json::from_slice(&data).with_context(|| format!("Read {}", path.display()))?
        }
        Err(error) if error.kind() == ErrorKind::NotFound => WorkspaceState::default(),
        Err(error) => return Err(error.into()),
    };
    Ok(state.normalized())
}

pub(crate) fn save_to_path(state: &WorkspaceState, path: &Path) -> Result<()> {
    let normalized = state.clone().normalized();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(&normalized)?;
    turbobook::write_atomic(path, &bytes)?;
    Ok(())
}

pub(crate) fn init(cx: &mut App) -> Result<()> {
    load(
        crate::preferences::data_dir()?.join("workspace_state.json"),
        cx,
    )
}

pub(crate) fn load(path: PathBuf, cx: &mut App) -> Result<()> {
    let state = load_from_path(&path)?;
    cx.set_global(WorkspaceStateFile(path));
    cx.set_global(state);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_and_load_round_trips_and_clamps_sidebar_widths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace_state.json");

        // Missing file loads default state cleanly.
        let missing = load_from_path(&path).unwrap();
        assert_eq!(missing, WorkspaceState::default());
        assert_eq!(missing.left_sidebar_width, DEFAULT_LEFT_WIDTH);
        assert_eq!(missing.right_sidebar_width, DEFAULT_RIGHT_WIDTH);

        // Save full workspace state with out-of-range widths.
        let project = dir.path().join("proj");
        let tab_a = project.join("a.tb");
        let tab_b = project.join("b.ipynb");
        let state = WorkspaceState {
            left_sidebar_open: true,
            right_sidebar_open: true,
            left_sidebar_width: 999.,
            right_sidebar_width: 40.,
            active_project: Some(project.clone()),
            collapsed_projects: vec![dir.path().join("collapsed")],
            open_tabs: vec![
                SavedTab {
                    path: Some(tab_a.clone()),
                    project: Some(project.clone()),
                    remote: None,
                },
                SavedTab {
                    path: Some(tab_b.clone()),
                    project: Some(project.clone()),
                    remote: None,
                },
            ],
            active_tab_path: Some(tab_b.clone()),
            active_remote: None,
        };
        save_to_path(&state, &path).unwrap();

        let loaded = load_from_path(&path).unwrap();
        assert!(loaded.left_sidebar_open);
        assert!(loaded.right_sidebar_open);
        assert_eq!(loaded.left_sidebar_width, MAX_LEFT_WIDTH);
        assert_eq!(loaded.right_sidebar_width, MIN_RIGHT_WIDTH);
        assert_eq!(loaded.active_project, Some(project));
        assert_eq!(
            loaded.collapsed_projects,
            vec![dir.path().join("collapsed")]
        );
        assert_eq!(loaded.open_tabs.len(), 2);
        assert_eq!(loaded.active_tab_path, Some(tab_b));
    }

    #[gpui_kit::test]
    fn workspace_restores_remote_notebook_without_a_local_file(cx: &mut gpui_kit::TestAppContext) {
        use crate::workspace::Workspace;
        use gpui_kit::{AppContext as _, WindowOptions};

        let path = PathBuf::from("/host-project/training.tb");
        let remote = RemoteTab {
            connection: turbobook::hosting::SshConnection {
                destination: "training-host".into(),
                executable: "/usr/local/bin/turbobook".into(),
            },
            session: Some("0123456789abcdef0123456789abcdef".into()),
        };
        let state = WorkspaceState {
            active_tab_path: Some(path.clone()),
            active_remote: Some(remote.clone()),
            open_tabs: vec![SavedTab {
                path: Some(path.clone()),
                project: None,
                remote: Some(remote.clone()),
            }],
            ..WorkspaceState::default()
        };
        let handle = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::appearance::init(cx);
            crate::appearance::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Workspace::new_restored_offline(state, window, cx))
            })
            .unwrap()
        });
        cx.update_window(handle, |root, _, cx| {
            let root = root.downcast::<gpui_kit::base::Root>().unwrap();
            let workspace = root
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            let workspace = workspace.read(cx);
            let book = workspace.active_notebook();
            let book = book.read(cx);
            assert_eq!(book.path.as_ref(), Some(&path));
            assert_eq!(book.remote.as_ref(), Some(&remote));
            assert!(workspace.find_notebook_by_path(&path, cx).is_none());
            assert_eq!(workspace.snapshot_state(cx).active_remote, Some(remote));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn workspace_restore_skips_missing_files_and_persists_changes(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use crate::workspace::Workspace;
        use gpui_kit::{AppContext as _, Bounds, WindowBounds, WindowOptions, point, px, size};

        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("workspace_state.json");
        let prefs_path = dir.path().join("settings.json");
        let proj = dir.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        let proj = proj.canonicalize().unwrap();
        let existing = proj.join("existing.tb");
        let second = proj.join("second.ipynb");
        let missing = proj.join("gone.tb");
        fs::write(&existing, b"").unwrap();
        fs::write(&second, b"").unwrap();

        let initial = WorkspaceState {
            left_sidebar_open: true,
            right_sidebar_open: true,
            left_sidebar_width: 300.,
            right_sidebar_width: 380.,
            active_project: Some(proj.clone()),
            collapsed_projects: vec![],
            open_tabs: vec![
                SavedTab {
                    path: Some(missing),
                    project: Some(proj.clone()),
                    remote: None,
                },
                SavedTab {
                    path: Some(existing.clone()),
                    project: Some(proj.clone()),
                    remote: None,
                },
                SavedTab {
                    path: Some(second.clone()),
                    project: Some(proj.clone()),
                    remote: None,
                },
            ],
            active_tab_path: Some(second.clone()),
            active_remote: None,
        };
        save_to_path(&initial, &state_path).unwrap();

        let handle = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::preferences::load(prefs_path, cx).unwrap();
            load(state_path.clone(), cx).unwrap();
            crate::appearance::init(cx);
            crate::appearance::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(0.), px(0.)),
                        size(px(1200.), px(760.)),
                    ))),
                    ..WindowOptions::default()
                },
                cx,
                |window, cx| {
                    cx.new(|cx| {
                        Workspace::new_restored_offline(WorkspaceState::current(cx), window, cx)
                    })
                },
            )
            .unwrap()
        });

        cx.update_window(handle, |root, _, cx| {
            let root = root.downcast::<gpui_kit::base::Root>().unwrap();
            let ws = root
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            let ws_ref = ws.read(cx);
            // Missing file was skipped; 2 existing tabs restored.
            assert_eq!(ws_ref.tab_count(), 2);
            let active_book = ws_ref.active_notebook();
            let book = active_book.read(cx);
            assert_eq!(book.path.as_deref(), Some(second.as_path()));
            assert!(book.project_picker_open());
            assert!(book.shell.pane_open);
            assert_eq!(book.shell.left_width, 300.);
            assert_eq!(book.shell.right_width, 380.);
        })
        .unwrap();

        // Collapsing project & updating widths persists atomically to workspace_state.json.
        cx.update_window(handle, |root, _, cx| {
            let root = root.downcast::<gpui_kit::base::Root>().unwrap();
            let ws = root
                .read(cx)
                .view()
                .clone()
                .downcast::<Workspace>()
                .unwrap();
            ws.update(cx, |ws, cx| {
                ws.toggle_project_collapsed(proj.clone(), cx);
                ws.set_sidebar_widths(260., 400., cx);
            });
        })
        .unwrap();

        let persisted = load_from_path(&state_path).unwrap();
        assert_eq!(persisted.left_sidebar_width, 260.);
        assert_eq!(persisted.right_sidebar_width, 400.);
        assert_eq!(persisted.collapsed_projects, vec![proj]);
        assert_eq!(persisted.open_tabs.len(), 2);
    }
}
