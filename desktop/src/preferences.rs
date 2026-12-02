use std::{
    fs,
    io::ErrorKind,
    os::unix::fs::DirBuilderExt as _,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, ensure};
use gpui_kit::{App, Global};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Material {
    Frame,
    #[default]
    Workspace,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "u8", into = "u8")]
pub(crate) struct WorkspaceOpacity(u8);

impl WorkspaceOpacity {
    pub(crate) fn for_mode(dark: bool) -> Self {
        Self(if dark { 85 } else { 90 })
    }

    pub(crate) fn percent(self) -> u8 {
        self.0
    }
}

impl From<WorkspaceOpacity> for u8 {
    fn from(value: WorkspaceOpacity) -> Self {
        value.0
    }
}

impl TryFrom<u8> for WorkspaceOpacity {
    type Error = &'static str;

    fn try_from(percent: u8) -> Result<Self, Self::Error> {
        if percent <= 100 {
            Ok(Self(percent))
        } else {
            Err("Workspace opacity must be between 0 and 100 percent.")
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EditingMode {
    #[default]
    Vim,
    Standard,
}

impl EditingMode {
    pub(crate) fn current(cx: &App) -> Self {
        cx.try_global::<Preferences>()
            .map_or(Self::default(), |prefs| prefs.editing_mode)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct AdapterConfig {
    pub executable: PathBuf,
    pub arguments: Vec<String>,
}

impl AdapterConfig {
    pub(crate) fn from_fields(path: &str, arguments: Vec<String>) -> Result<Option<Self>> {
        if path.is_empty() {
            ensure!(
                arguments.is_empty(),
                "Choose an executable for these arguments."
            );
            return Ok(None);
        }
        Ok(Some(Self {
            executable: path.into(),
            arguments,
        }))
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub(crate) struct Preferences {
    #[serde(default)]
    pub material: Material,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_opacity: Option<WorkspaceOpacity>,
    #[serde(default)]
    pub editing_mode: EditingMode,
    pub adapter: Option<AdapterConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub project_folders: Vec<PathBuf>,
}

impl Global for Preferences {}

pub(crate) fn data_dir() -> Result<PathBuf> {
    let path = turbobook::state_dir()?.join("desktop");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&path)?;
    Ok(path)
}

struct PreferencesFile(PathBuf);
impl Global for PreferencesFile {}

pub(crate) fn init(cx: &mut App) -> Result<()> {
    load(data_dir()?.join("settings.json"), cx)
}

pub(crate) fn load(path: PathBuf, cx: &mut App) -> Result<()> {
    let prefs: Preferences = match fs::read(&path) {
        Ok(data) => {
            serde_json::from_slice(&data).with_context(|| format!("Read {}", path.display()))?
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Preferences::default(),
        Err(error) => return Err(error.into()),
    };
    cx.set_global(PreferencesFile(path));
    cx.set_global(prefs);
    Ok(())
}

impl Preferences {
    pub(crate) fn current(cx: &App) -> Self {
        cx.try_global::<Self>().cloned().unwrap_or_default()
    }

    pub(crate) fn project_root(&self, notebook: &Path, explicit: Option<&Path>) -> Result<PathBuf> {
        let selected = explicit.or_else(|| {
            self.project_folders
                .iter()
                .filter(|path| notebook.starts_with(path))
                .max_by_key(|p| p.components().count())
                .map(PathBuf::as_path)
        });
        project_for_notebook(notebook, selected)
    }

    pub(crate) fn remember_project(mut self, root: &Path, cx: &mut App) -> Result<()> {
        if self.project_folders.iter().any(|old| old == root) {
            return Ok(());
        }
        self.project_folders.push(root.into());
        self.save(cx)
    }

    pub(crate) fn save(self, cx: &mut App) -> Result<()> {
        let file = cx.try_global::<PreferencesFile>().context(
            "The settings file could not be loaded. Check settings.json and reopen Turbobook.",
        )?;
        if let Some(config) = &self.adapter {
            ensure!(
                !config.executable.as_os_str().is_empty(),
                "Choose an agent executable."
            );
            ensure!(
                !config
                    .executable
                    .as_os_str()
                    .as_encoded_bytes()
                    .contains(&0),
                "The executable path contains a null character."
            );
            ensure!(
                !config.arguments.iter().any(|arg| arg.contains('\0')),
                "An agent argument contains a null character."
            );
        }
        turbobook::write_atomic(&file.0, &serde_json::to_vec_pretty(&self)?)?;
        cx.set_global(self);
        Ok(())
    }
}

pub(crate) fn project_for_notebook(notebook: &Path, explicit: Option<&Path>) -> Result<PathBuf> {
    let folder = notebook
        .parent()
        .context("Notebook has no parent directory")?
        .canonicalize()?;
    if let Some(root) = explicit {
        let root = root.canonicalize()?;
        ensure!(
            folder.starts_with(&root),
            "The notebook is outside the selected project folder."
        );
        return Ok(root);
    }
    Ok(folder
        .ancestors()
        .find(|path| path.join(".git").exists())
        .unwrap_or(&folder)
        .to_path_buf())
}
