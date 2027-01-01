use std::{
    fs,
    io::ErrorKind,
    os::unix::fs::DirBuilderExt as _,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, ensure};
use gpui_kit::{App, Global, Pixels, px};
use serde::{Deserialize, Serialize};
use turbobook::lsp::LspBackend;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PersistOutcome {
    /// Preferences were atomically replaced on disk and the parent directory was fsynced cleanly.
    Synced,
    /// Preferences were atomically replaced on disk (`replaced == true`), so the newly saved
    /// settings are committed on disk and in memory even though parent-directory `sync_all` failed.
    ReplacedWithoutDirSync(String),
}

impl PersistOutcome {
    pub(crate) fn durability_warning(&self) -> Option<&str> {
        match self {
            Self::Synced => None,
            Self::ReplacedWithoutDirSync(warning) => Some(warning.as_str()),
        }
    }

    pub(crate) fn into_durability_warning(self) -> Option<String> {
        match self {
            Self::Synced => None,
            Self::ReplacedWithoutDirSync(warning) => Some(warning),
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PreferencesSaveFault {
    /// Fail before atomic file replacement (`replaced == false`).
    PreReplace,
    /// Atomically replace the preferences file on disk (`replaced == true`), then fail
    /// parent-directory `sync_all()`.
    PostReplaceDirSync,
}

#[cfg(test)]
std::thread_local! {
    static PREFERENCES_SAVE_FAULT: std::cell::RefCell<Option<(PathBuf, PreferencesSaveFault)>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn inject_preferences_save_fault(path: PathBuf, fault: PreferencesSaveFault) {
    PREFERENCES_SAVE_FAULT.with(|slot| {
        *slot.borrow_mut() = Some((path, fault));
    });
}

#[cfg(test)]
fn take_preferences_save_fault(path: &Path) -> Option<PreferencesSaveFault> {
    PREFERENCES_SAVE_FAULT.with(|slot| {
        let matches = slot
            .borrow()
            .as_ref()
            .is_some_and(|(target, _)| target == path);
        if matches {
            slot.borrow_mut().take().map(|(_, fault)| fault)
        } else {
            None
        }
    })
}

fn write_preferences_checked(
    path: &Path,
    bytes: &[u8],
) -> std::result::Result<(), turbobook::storage::AtomicWriteError> {
    #[cfg(test)]
    if let Some(fault) = take_preferences_save_fault(path) {
        match fault {
            PreferencesSaveFault::PreReplace => {
                return Err(turbobook::storage::AtomicWriteError {
                    replaced: false,
                    external_conflict: false,
                    source: anyhow::anyhow!(
                        "injected pre-replace failure writing {}",
                        path.display()
                    ),
                });
            }
            PreferencesSaveFault::PostReplaceDirSync => {
                turbobook::storage::write_atomic_checked(path, bytes)?;
                return Err(turbobook::storage::AtomicWriteError {
                    replaced: true,
                    external_conflict: false,
                    source: anyhow::anyhow!(
                        "injected post-replace parent-dir sync_all failure for {}",
                        path.display()
                    ),
                });
            }
        }
    }
    turbobook::storage::write_atomic_checked(path, bytes)
}

pub(crate) const DEFAULT_FONT_SIZE: u8 = 13;
pub(crate) const MIN_FONT_SIZE: u8 = 11;
pub(crate) const MAX_FONT_SIZE: u8 = 24;
pub(crate) const DEFAULT_COLAB_ACCELERATOR: &str = "T4";

fn default_colab_accelerator() -> String {
    DEFAULT_COLAB_ACCELERATOR.to_owned()
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Material {
    Frame,
    #[default]
    Workspace,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePreference {
    pub(crate) fn current(cx: &App) -> Self {
        cx.try_global::<Preferences>()
            .map_or(Self::default(), |prefs| prefs.theme)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "u8", into = "u8")]
pub(crate) struct FontSize(u8);

impl Default for FontSize {
    fn default() -> Self {
        Self(DEFAULT_FONT_SIZE)
    }
}

impl FontSize {
    pub(crate) fn current(cx: &App) -> Self {
        cx.try_global::<Preferences>()
            .and_then(|prefs| prefs.font_size)
            .unwrap_or_default()
    }

    pub(crate) fn points(self) -> u8 {
        self.0
    }

    pub(crate) fn px(self) -> Pixels {
        px(f32::from(self.0))
    }

    pub(crate) fn stepped(self, delta: i8) -> Self {
        let next = (i16::from(self.0) + i16::from(delta))
            .clamp(i16::from(MIN_FONT_SIZE), i16::from(MAX_FONT_SIZE)) as u8;
        Self(next)
    }
}

impl From<FontSize> for u8 {
    fn from(value: FontSize) -> Self {
        value.0
    }
}

impl TryFrom<u8> for FontSize {
    type Error = &'static str;

    fn try_from(points: u8) -> Result<Self, Self::Error> {
        if (MIN_FONT_SIZE..=MAX_FONT_SIZE).contains(&points) {
            Ok(Self(points))
        } else {
            Err("Font size must be between 11 and 24 px.")
        }
    }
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

pub(crate) use turbobook::agent_runtime::AdapterConfig;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AgentSide {
    Left,
    #[default]
    Right,
}

impl AgentSide {
    pub fn on_left(cx: &App) -> bool {
        cx.try_global::<Preferences>()
            .is_some_and(|p| p.agent_side == Self::Left)
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Preferences {
    #[serde(default)]
    pub material: Material,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_opacity: Option<WorkspaceOpacity>,
    #[serde(default)]
    pub theme: ThemePreference,
    #[serde(default)]
    pub agent_side: AgentSide,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_size: Option<FontSize>,
    #[serde(default)]
    pub editing_mode: EditingMode,
    #[serde(default)]
    pub lsp_backend: LspBackend,
    pub adapter: Option<AdapterConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_cli: Option<turbobook::agent_runtime::CliAgent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<turbobook::hosting::SshConnection>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub agent_policies: std::collections::BTreeMap<String, turbobook::guided::Policy>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub project_folders: Vec<PathBuf>,
    #[serde(default = "default_colab_accelerator")]
    pub default_colab_accelerator: String,
    #[serde(default)]
    pub colab_high_mem: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            material: Material::default(),
            workspace_opacity: None,
            theme: ThemePreference::default(),
            agent_side: AgentSide::default(),
            font_size: None,
            editing_mode: EditingMode::default(),
            lsp_backend: LspBackend::default(),
            adapter: None,
            default_cli: None,
            remote: None,
            agent_policies: Default::default(),
            project_folders: Vec::new(),
            default_colab_accelerator: default_colab_accelerator(),
            colab_high_mem: false,
        }
    }
}

pub(crate) fn current_lsp_backend(cx: &App) -> LspBackend {
    cx.try_global::<Preferences>()
        .map_or(LspBackend::Auto, |prefs| prefs.lsp_backend)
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

    pub(crate) fn remember_project(mut self, root: &Path, cx: &mut App) -> Result<PersistOutcome> {
        if self.project_folders.iter().any(|old| old == root) {
            return Ok(PersistOutcome::Synced);
        }
        self.project_folders.push(root.into());
        self.save(cx)
    }

    pub(crate) fn remove_project_folders(
        mut self,
        roots: &[PathBuf],
        cx: &mut App,
    ) -> Result<PersistOutcome> {
        if roots.is_empty() {
            return Ok(PersistOutcome::Synced);
        }
        let before = self.project_folders.len();
        self.project_folders
            .retain(|old| !roots.iter().any(|target| target == old));
        if self.project_folders.len() == before {
            return Ok(PersistOutcome::Synced);
        }
        self.save(cx)
    }

    pub(crate) fn replace_project(
        self,
        old: &Path,
        new: &Path,
        cx: &mut App,
    ) -> Result<PersistOutcome> {
        if old == new {
            return Ok(PersistOutcome::Synced);
        }
        self.replace_projects(&[(old.to_path_buf(), new.to_path_buf())], cx)
    }

    pub(crate) fn replace_projects(
        mut self,
        replacements: &[(PathBuf, PathBuf)],
        cx: &mut App,
    ) -> Result<PersistOutcome> {
        if replacements.is_empty() {
            return Ok(PersistOutcome::Synced);
        }
        let mut changed = false;
        let mut updated = Vec::with_capacity(self.project_folders.len());
        for folder in self.project_folders {
            let candidate = replacements
                .iter()
                .find(|(old, new)| *old == folder && old != new)
                .map(|(_, new)| {
                    changed = true;
                    new.clone()
                })
                .unwrap_or(folder);
            if !updated.iter().any(|existing| existing == &candidate) {
                updated.push(candidate);
            }
        }
        if !changed {
            return Ok(PersistOutcome::Synced);
        }
        self.project_folders = updated;
        if cx.try_global::<PreferencesFile>().is_some() {
            self.save(cx)
        } else {
            cx.set_global(self);
            Ok(PersistOutcome::Synced)
        }
    }

    pub(crate) fn save(self, cx: &mut App) -> Result<PersistOutcome> {
        let file = cx.try_global::<PreferencesFile>().context(
            "The settings file could not be loaded. Check settings.json and reopen Turbobook.",
        )?;
        let path = file.0.clone();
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
        let bytes = serde_json::to_vec_pretty(&self)?;
        match write_preferences_checked(&path, &bytes) {
            Ok(()) => {
                cx.set_global(self);
                Ok(PersistOutcome::Synced)
            }
            Err(err) if err.replaced => {
                let warning = format!(
                    "Saved settings to {}, but parent directory sync failed: {:#}",
                    path.display(),
                    err.source
                );
                eprintln!("Turbobook preferences: {warning}");
                cx.set_global(self);
                Ok(PersistOutcome::ReplacedWithoutDirSync(warning))
            }
            Err(err) => Err(err.source),
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui_kit::test]
    fn preferences_save_distinguishes_pre_replace_and_post_replace_dir_sync_errors(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join("settings.json");

        cx.update(|cx| {
            load(settings_path.clone(), cx).unwrap();

            // 1. Clean save succeeds with PersistOutcome::Synced.
            let mut initial = Preferences::current(cx);
            initial.theme = ThemePreference::Light;
            assert_eq!(initial.save(cx).unwrap(), PersistOutcome::Synced);
            assert_eq!(Preferences::current(cx).theme, ThemePreference::Light);

            // 2. Pre-replace failure (`replaced == false`): returns Err and retains old
            //    preferences both in memory and on disk!
            inject_preferences_save_fault(settings_path.clone(), PreferencesSaveFault::PreReplace);
            let mut failed = Preferences::current(cx);
            failed.theme = ThemePreference::Dark;
            let err = failed
                .save(cx)
                .expect_err("pre-replace write failure must return Err");
            assert!(format!("{err:#}").contains("pre-replace failure"));
            assert_eq!(
                Preferences::current(cx).theme,
                ThemePreference::Light,
                "pre-replace failure must retain previous in-memory preferences"
            );
            let on_disk: Preferences =
                serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
            assert_eq!(
                on_disk.theme,
                ThemePreference::Light,
                "pre-replace failure must leave previous settings file intact on disk"
            );

            // 3. Post-replace dir-fsync failure (`replaced == true`): keeps newly committed
            //    preferences in memory & on disk AND reports durability warning separately!
            inject_preferences_save_fault(
                settings_path.clone(),
                PreferencesSaveFault::PostReplaceDirSync,
            );
            let mut committed = Preferences::current(cx);
            committed.theme = ThemePreference::Dark;
            let outcome = committed
                .save(cx)
                .expect("post-replace dir-sync failure must commit new preferences");
            let warning = outcome
                .durability_warning()
                .expect("post-replace dir-sync failure must report durability warning");
            assert!(
                warning.contains("parent directory sync failed"),
                "{warning}"
            );
            assert_eq!(
                Preferences::current(cx).theme,
                ThemePreference::Dark,
                "post-replace dir-sync failure must keep newly committed in-memory preferences"
            );
            let on_disk_after: Preferences =
                serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
            assert_eq!(
                on_disk_after.theme,
                ThemePreference::Dark,
                "post-replace dir-sync failure must preserve committed settings on disk"
            );
        });
    }
}
