//! Sharp 0px Google Drive picker modal, Drive sync badge, and Colab file download modal.

use std::path::PathBuf;

use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, FocusHandle, FontWeight, InteractiveElement as _,
    IntoElement as _, KeyDownEvent, MouseButton, ParentElement as _, PromptLevel,
    StatefulInteractiveElement as _, Styled as _, Window,
    component::{
        ActiveTheme as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::{Input, InputEvent, InputState},
        menu::{DropdownMenu as _, PopupMenuItem},
    },
    div, px,
};
use turbobook::{
    drive::{
        DriveFileMeta, DriveSyncMeta, DriveSyncState, parse_drive_file_id, sanitize_web_view_link,
    },
    protocol::{Reply, Request},
};

use crate::{appearance::Colors, notebook::Notebook};

pub(crate) struct DriveModalState {
    pub url_input: Entity<InputState>,
    pub search_input: Entity<InputState>,
    pub files: Vec<DriveFileMeta>,
    pub loading: bool,
    pub opening: Option<String>,
    pub error: Option<String>,
    pub focus: FocusHandle,
    pub return_focus: Option<FocusHandle>,
}

pub(crate) struct ColabDownloadModalState {
    pub remote_input: Entity<InputState>,
    pub error: Option<String>,
    pub focus: FocusHandle,
    pub return_focus: Option<FocusHandle>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PendingDrivePullConfirm {
    pub path: PathBuf,
    pub session_id: String,
    pub revision: u64,
    pub server_draft_generation: u64,
    pub local_draft_generation: u64,
    pub file_id: Option<String>,
}

pub(crate) fn planned_drive_sync_expected_file_id(
    pull: bool,
    confirm: Option<&PendingDrivePullConfirm>,
    fallback_file_id: Option<&str>,
) -> Option<String> {
    confirm
        .and_then(|c| c.file_id.clone())
        .or_else(|| pull.then(|| fallback_file_id.map(str::to_owned)).flatten())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_drive_sync_request(
    force: bool,
    pull: bool,
    discard_local: bool,
    confirm: Option<&PendingDrivePullConfirm>,
    fallback_path: Option<&std::path::Path>,
    fallback_session_id: Option<&str>,
    fallback_file_id: Option<&str>,
    operation_id: Option<String>,
) -> Request {
    let expected_revision = confirm.map(|c| c.revision);
    let expected_draft_generation = confirm.map(|c| c.server_draft_generation);
    let expected_file_id = planned_drive_sync_expected_file_id(pull, confirm, fallback_file_id);
    let sync = Request::DriveSync {
        force,
        pull,
        discard_local,
        expected_revision,
        expected_draft_generation,
        expected_file_id,
        operation_id,
    };
    if let Some(confirm) = confirm {
        Request::AtNotebook {
            path: confirm.path.clone(),
            expected_session: Some(confirm.session_id.clone()),
            request: Box::new(sync),
        }
    } else if pull && let Some(path) = fallback_path {
        Request::AtNotebook {
            path: path.to_path_buf(),
            expected_session: fallback_session_id.map(str::to_owned),
            request: Box::new(sync),
        }
    } else {
        sync
    }
}

pub(crate) fn drive_badge_label(meta: &DriveSyncMeta) -> (&'static str, &'static str) {
    match meta.state {
        DriveSyncState::Synced => ("Drive", "Synced with Google Drive"),
        DriveSyncState::Dirty => ("Drive", "Local changes not synced to Google Drive"),
        DriveSyncState::Conflict => (
            "Drive !",
            "Remote Google Drive conflict — pull or force push",
        ),
        DriveSyncState::LocalOnly => ("Drive", "Local notebook"),
    }
}

fn short_timestamp(ts: Option<&str>) -> String {
    let Some(raw) = ts else {
        return String::new();
    };
    raw.split('T').next().unwrap_or(raw).to_owned()
}

impl Notebook {
    pub(crate) fn open_drive_modal(
        &mut self,
        focus_url: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let return_focus = window.focused(cx);
        let url_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("https://colab.research.google.com/drive/… or Drive ID")
        });
        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder("Search .ipynb…"));
        let focus = cx.focus_handle();

        cx.subscribe_in(
            &url_input,
            window,
            |this, entity, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let target = entity.read(cx).value().to_string();
                    this.open_drive_target(target, window, cx);
                }
            },
        )
        .detach();
        cx.subscribe_in(
            &search_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.refresh_drive_files(window, cx);
                }
            },
        )
        .detach();

        if focus_url {
            url_input.update(cx, |input, cx| input.focus(window, cx));
        } else {
            search_input.update(cx, |input, cx| input.focus(window, cx));
        }

        self.drive_modal = Some(DriveModalState {
            url_input,
            search_input,
            files: Vec::new(),
            loading: true,
            opening: None,
            error: None,
            focus,
            return_focus,
        });
        cx.notify();
        self.refresh_drive_files(window, cx);
    }

    pub(crate) fn close_drive_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(modal) = self.drive_modal.take() {
            if let Some(prior) = modal.return_focus {
                prior.focus(window, cx);
            } else {
                self.focus_active_cell(window, cx);
            }
            cx.notify();
        }
    }

    pub(crate) fn close_colab_download_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(modal) = self.colab_download_modal.take() {
            if let Some(prior) = modal.return_focus {
                prior.focus(window, cx);
            } else {
                self.focus_active_cell(window, cx);
            }
            cx.notify();
        }
    }

    pub(crate) fn refresh_drive_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self
            .drive_modal
            .as_ref()
            .map(|modal| modal.search_input.read(cx).value().trim().to_owned())
            .filter(|s| !s.is_empty());
        if let Some(modal) = &mut self.drive_modal {
            modal.loading = true;
            modal.error = None;
        }
        cx.notify();
        let py = self
            .state
            .as_ref()
            .map(|s| s.python.clone())
            .filter(|p| !p.as_os_str().is_empty());
        let bg = cx.background_executor().spawn(async move {
            turbobook::drive::list_drive_notebooks(py.as_deref(), query.as_deref(), 40)
        });
        cx.spawn_in(window, async move |weak, cx| {
            let result = bg.await;
            let _ = weak.update_in(cx, |this, _, cx| {
                if let Some(modal) = &mut this.drive_modal {
                    modal.loading = false;
                    match result {
                        Ok(files) => modal.files = files,
                        Err(err) => modal.error = Some(format!("{err:#}")),
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn open_drive_target(
        &mut self,
        target: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let trimmed = target.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        if parse_drive_file_id(&trimmed).is_none() {
            if let Some(modal) = &mut self.drive_modal {
                modal.error = Some("Invalid Google Colab/Drive URL or file ID.".to_owned());
                cx.notify();
            }
            return;
        }
        if let Some(modal) = &mut self.drive_modal {
            modal.opening = Some(trimmed.clone());
            modal.error = None;
        }
        cx.notify();
        let py = self
            .state
            .as_ref()
            .map(|s| s.python.clone())
            .filter(|p| !p.as_os_str().is_empty());
        let bg = cx.background_executor().spawn(async move {
            turbobook::drive::open_drive_notebook(py.as_deref(), &trimmed, None)
        });
        cx.spawn_in(window, async move |weak, cx| {
            let result = bg.await;
            let _ = weak.update_in(cx, |this, _, cx| match result {
                Ok(report) => {
                    this.drive_modal = None;
                    let path = report.local_path;
                    // Defer opening tab outside `&mut Notebook` to prevent re-entrant borrows.
                    cx.defer(move |cx| crate::open_notebook_then(path, None, cx));
                    cx.notify();
                }
                Err(err) => {
                    if let Some(modal) = &mut this.drive_modal {
                        modal.opening = None;
                        modal.error = Some(format!("{err:#}"));
                    } else {
                        this.message = Some(format!("Open from Google Drive failed: {err:#}"));
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn push_notebook_to_drive_disabled(&self) -> bool {
        self.remote.is_some() || self.drive_sync_actions_disabled()
    }

    pub(crate) fn push_notebook_to_drive(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.remote.is_some() {
            self.message = Some(
                "Push as New Drive Copy is only available for local notebooks. Use Sync with Google Drive for remote notebooks."
                    .into(),
            );
            cx.notify();
            return;
        }
        if self.drive_sync_in_flight() {
            self.message = Some(
                "A Google Drive sync is already in progress. Try again after it finishes.".into(),
            );
            cx.notify();
            return;
        }
        let Some(path) = self.path.clone() else {
            self.message =
                Some("Save this notebook locally before pushing to Google Drive.".into());
            cx.notify();
            return;
        };
        if self.is_dirty() && !self.connected() {
            self.message = Some(
                "Reconnect to Python and save your local changes before pushing to Google Drive."
                    .into(),
            );
            cx.notify();
            return;
        }
        let Some(local_push_id) = self.begin_local_drive_push() else {
            self.message = Some(
                "A Google Drive sync is already in progress. Try again after it finishes.".into(),
            );
            cx.notify();
            return;
        };
        if self.is_dirty() {
            // Release `local_push_id` automatically if publishing/saving aborts before reaching
            // the post-save continuation (e.g. conflict, IME composition, publish/save error).
            let (handoff_tx, handoff_rx) = async_channel::bounded::<()>(1);
            cx.spawn_in(window, async move |weak, cx| {
                if handoff_rx.recv().await.is_err() {
                    let _ = weak.update(cx, |this, cx| {
                        if this.clear_local_drive_push(Some(local_push_id)) {
                            cx.notify();
                        }
                    });
                }
            })
            .detach();
            self.save_then(
                move |this, saved_path, window, cx| {
                    let _ = handoff_tx.try_send(());
                    this.continue_push_local_notebook_after_save(
                        saved_path,
                        local_push_id,
                        window,
                        cx,
                    );
                },
                window,
                cx,
            );
            return;
        }
        self.run_push_local_notebook(path, local_push_id, window, cx);
    }

    pub(crate) fn continue_push_local_notebook_after_save(
        &mut self,
        saved_path: PathBuf,
        local_push_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.remote.is_some() {
            self.clear_local_drive_push(Some(local_push_id));
            self.message = Some(
                "Push as New Drive Copy is only available for local notebooks. Use Sync with Google Drive for remote notebooks."
                    .into(),
            );
            cx.notify();
            return;
        }
        if self.active_local_drive_push_id != Some(local_push_id)
            || self.pending_destructive_pull.is_some()
        {
            self.clear_local_drive_push(Some(local_push_id));
            self.message = Some(
                "A Google Drive sync is already in progress. Try again after it finishes.".into(),
            );
            cx.notify();
            return;
        }
        if !crate::workspace::same_notebook_path(self.path.as_deref(), &saved_path) {
            self.clear_local_drive_push(Some(local_push_id));
            self.message = Some(
                "Notebook path changed while saving before pushing to Google Drive. Try again."
                    .into(),
            );
            cx.notify();
            return;
        }
        self.run_push_local_notebook(saved_path, local_push_id, window, cx);
    }

    fn run_push_local_notebook(
        &mut self,
        path: PathBuf,
        local_push_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_local_drive_push_id != Some(local_push_id)
            || self.pending_destructive_pull.is_some()
        {
            self.clear_local_drive_push(Some(local_push_id));
            self.message = Some(
                "A Google Drive sync is already in progress. Try again after it finishes.".into(),
            );
            cx.notify();
            return;
        }
        let py = self
            .state
            .as_ref()
            .map(|s| s.python.clone())
            .filter(|p| !p.as_os_str().is_empty());
        self.message = Some("Pushing notebook to Google Drive…".into());
        cx.notify();
        #[cfg(test)]
        if self.connection_client().is_none() && self.test_connected_override {
            self.test_push_new_copy_paths.push(path);
            return;
        }
        let bg = cx.background_executor().spawn(async move {
            turbobook::drive::push_local_notebook(py.as_deref(), &path, None, None)
        });
        cx.spawn_in(window, async move |weak, cx| {
            let result = bg.await;
            let _ = weak.update_in(cx, |this, _, cx| {
                this.finish_push_local_notebook_result_for_sync(result, Some(local_push_id), cx);
            });
        })
        .detach();
    }

    #[cfg(test)]
    pub(crate) fn finish_push_local_notebook_result(
        &mut self,
        result: anyhow::Result<turbobook::drive::DriveOpenReport>,
        cx: &mut Context<Self>,
    ) {
        self.finish_push_local_notebook_result_for_sync(result, None, cx);
    }

    pub(crate) fn finish_push_local_notebook_result_for_sync(
        &mut self,
        result: anyhow::Result<turbobook::drive::DriveOpenReport>,
        local_push_id: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        if let Some(expected_id) = local_push_id
            && self.active_local_drive_push_id != Some(expected_id)
        {
            return;
        }
        match result {
            Ok(report) => {
                if crate::workspace::same_notebook_path(self.path.as_deref(), &report.local_path) {
                    // Refresh authoritative Drive status from disk (reflecting any local edits
                    // made while the upload ran) BEFORE releasing the serialization guard.
                    let mut refreshed =
                        turbobook::drive::status_for_path(&report.local_path, self.is_dirty())
                            .unwrap_or_else(|| report.drive.clone());
                    if refreshed.state == DriveSyncState::Synced && self.is_dirty() {
                        refreshed.state = DriveSyncState::Dirty;
                    }
                    if let Some(state) = &mut self.state {
                        state.drive = Some(refreshed.clone());
                    }
                    self.pending_local_drive_meta = Some((report.local_path.clone(), refreshed));
                    self.message = Some(format!("Pushed to Google Drive: {}", report.file.name));
                } else {
                    self.message = Some(format!(
                        "Pushed previous notebook copy to Google Drive: {} (current notebook path changed).",
                        report.file.name
                    ));
                }
            }
            Err(err) => {
                self.message = Some(format!("Push to Google Drive failed: {err:#}"));
            }
        }
        self.clear_local_drive_push(local_push_id);
        cx.notify();
    }

    pub(crate) fn drive_sync_in_flight(&self) -> bool {
        self.active_drive_sync_id.is_some()
            || self.active_local_drive_push_id.is_some()
            || self.pending_destructive_pull.is_some()
            || self.server_drive_sync_in_flight
    }

    pub(crate) fn drive_sync_actions_disabled(&self) -> bool {
        !self.connected() || self.drive_sync_in_flight()
    }

    fn drive_pull_blocked_by_runs(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|s| s.active.is_some() || !s.pending.is_empty() || s.pause.is_some())
    }

    fn drive_pull_blocked_by_pending_edits(&self) -> bool {
        self.has_in_flight_cell_or_draft_work()
    }

    fn drive_sync_preflight_error(&self, pull: bool) -> Option<&'static str> {
        if !self.connected() {
            return Some("Reconnect to Python before syncing with Google Drive.");
        }
        if self.drive_sync_in_flight() {
            return Some(
                "A Google Drive sync is already in progress. Try again after it finishes.",
            );
        }
        if pull && self.drive_pull_blocked_by_runs() {
            return Some(
                "Wait for active or queued runs to finish before pulling from Google Drive.",
            );
        }
        if pull && self.drive_pull_blocked_by_pending_edits() {
            return Some(
                "Wait for pending cell edits or draft sync to finish, then try pulling from Google Drive again.",
            );
        }
        None
    }

    fn drive_pull_has_unsaved(&self) -> bool {
        self.is_dirty()
            || self
                .state
                .as_ref()
                .is_some_and(|state| !state.recovered_drafts.is_empty())
    }

    fn drive_pull_has_unpushed(&self) -> bool {
        self.state.as_ref().is_some_and(|state| {
            state.drive.as_ref().is_some_and(|drive| {
                matches!(
                    drive.state,
                    DriveSyncState::Dirty | DriveSyncState::Conflict
                )
            })
        })
    }

    pub(crate) fn capture_drive_pull_confirm(&self) -> Option<PendingDrivePullConfirm> {
        let state = self.state.as_ref()?;
        let path = self.path.clone().or_else(|| state.path.clone())?;
        let session_id = self
            .connection_session_id()
            .unwrap_or(state.id.as_str())
            .to_owned();
        let file_id = state.drive.as_ref().map(|drive| drive.file_id.clone());
        Some(PendingDrivePullConfirm {
            path,
            session_id,
            revision: state.revision,
            server_draft_generation: state.draft_generation,
            local_draft_generation: self.local_draft_generation,
            file_id,
        })
    }

    pub(crate) fn verify_and_consume_drive_pull_confirm(
        &mut self,
        expected: &PendingDrivePullConfirm,
    ) -> Result<(), &'static str> {
        let stored = self.pending_drive_pull_confirm.take();
        if stored.as_ref() != Some(expected) {
            return Err("Drive pull confirmation was superseded. Try pulling again.");
        }
        let Some(state) = self.state.as_ref() else {
            return Err("Notebook session closed before pulling from Google Drive.");
        };
        let current_session_id = self.connection_session_id().unwrap_or(state.id.as_str());
        if current_session_id != expected.session_id {
            return Err(
                "This notebook's session changed while confirming pull. Review the notebook and pull again.",
            );
        }
        let current_path = self.path.as_deref().or(state.path.as_deref());
        if !crate::workspace::same_notebook_path(current_path, &expected.path) {
            return Err(
                "This notebook's path changed while confirming pull. Review the notebook and pull again.",
            );
        }
        let current_file_id = state.drive.as_ref().map(|drive| drive.file_id.as_str());
        if current_file_id != expected.file_id.as_deref() {
            return Err(
                "This notebook's Google Drive link changed while waiting for confirmation. Review the link and pull again.",
            );
        }
        if state.revision != expected.revision
            || state.draft_generation != expected.server_draft_generation
            || self.local_draft_generation != expected.local_draft_generation
        {
            return Err(
                "This notebook changed while waiting for confirmation. Review your changes and pull again.",
            );
        }
        Ok(())
    }

    pub(crate) fn sync_notebook_with_drive(
        &mut self,
        force: bool,
        pull: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(reason) = self.drive_sync_preflight_error(pull) {
            self.message = Some(reason.into());
            cx.notify();
            return;
        }
        let has_unsaved = self.drive_pull_has_unsaved();
        let has_unpushed = self.drive_pull_has_unpushed();
        if pull && (has_unsaved || has_unpushed) {
            let Some(confirm) = self.capture_drive_pull_confirm() else {
                self.message =
                    Some("Save this notebook locally before pulling from Google Drive.".into());
                cx.notify();
                return;
            };
            self.pending_drive_pull_confirm = Some(confirm.clone());
            let detail = if has_unsaved {
                "This notebook has unsaved local edits. Pulling from Google Drive will discard your unsaved changes and replace them with the remote version."
            } else {
                "This notebook has local changes that have not been synced to Google Drive. Pulling from Google Drive will discard those local changes and replace them with the remote version."
            };
            let answer = window.prompt(
                PromptLevel::Warning,
                "Pull from Google Drive?",
                Some(detail),
                &["Discard Edits and Pull", "Cancel"],
                cx,
            );
            cx.spawn_in(window, async move |weak, cx| {
                let Ok(choice) = answer.await else {
                    let _ = weak.update_in(cx, |this, _, _| {
                        if this.pending_drive_pull_confirm.as_ref() == Some(&confirm) {
                            this.pending_drive_pull_confirm = None;
                        }
                    });
                    return;
                };
                let _ = weak.update_in(cx, |this, window, cx| {
                    if choice != 0 {
                        if this.pending_drive_pull_confirm.as_ref() == Some(&confirm) {
                            this.pending_drive_pull_confirm = None;
                        }
                        return;
                    }
                    if let Some(reason) = this.drive_sync_preflight_error(true) {
                        if this.pending_drive_pull_confirm.as_ref() == Some(&confirm) {
                            this.pending_drive_pull_confirm = None;
                        }
                        this.message = Some(reason.into());
                        cx.notify();
                        return;
                    }
                    if let Err(reason) = this.verify_and_consume_drive_pull_confirm(&confirm) {
                        this.message = Some(reason.into());
                        cx.notify();
                        return;
                    }
                    this.execute_drive_sync(force, true, true, Some(confirm), window, cx);
                });
            })
            .detach();
            return;
        }
        if !pull && self.has_draft() {
            self.publish_and_run(
                false,
                Box::new(move |this, window, cx| {
                    this.execute_drive_sync(force, false, false, None, window, cx);
                }),
                window,
                cx,
            );
            return;
        }
        self.execute_drive_sync(force, pull, false, None, window, cx);
    }

    pub(crate) fn execute_drive_sync(
        &mut self,
        force: bool,
        pull: bool,
        discard_local: bool,
        confirm: Option<PendingDrivePullConfirm>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(reason) = self.drive_sync_preflight_error(pull) {
            self.message = Some(reason.into());
            cx.notify();
            return;
        }
        let fallback_path = self
            .path
            .clone()
            .or_else(|| self.state.as_ref().and_then(|s| s.path.clone()));
        let fallback_session_id = self
            .connection_session_id()
            .map(str::to_owned)
            .or_else(|| self.state.as_ref().map(|s| s.id.clone()));
        let fallback_file_id = self
            .state
            .as_ref()
            .and_then(|s| s.drive.as_ref())
            .map(|drive| drive.file_id.clone());
        let expected_session_id = confirm
            .as_ref()
            .map(|c| c.session_id.clone())
            .or_else(|| fallback_session_id.clone());
        let operation_id = uuid::Uuid::new_v4().to_string();
        let drive_request = build_drive_sync_request(
            force,
            pull,
            discard_local,
            confirm.as_ref(),
            fallback_path.as_deref(),
            fallback_session_id.as_deref(),
            fallback_file_id.as_deref(),
            Some(operation_id.clone()),
        );
        let Some(drive_sync_id) = self.begin_drive_sync_with_operation_id(operation_id.clone())
        else {
            self.message = Some(
                "A Google Drive sync is already in progress. Try again after it finishes.".into(),
            );
            cx.notify();
            return;
        };
        let (destructive_pull_id, pre_pull_drafts) = if pull && discard_local {
            let Some((pull_id, drafts)) = self
                .begin_pending_destructive_drive_pull_with_operation_id(operation_id.clone(), cx)
            else {
                self.clear_drive_sync(Some(drive_sync_id));
                self.message = Some(
                    "A Google Drive sync is already in progress. Try again after it finishes."
                        .into(),
                );
                cx.notify();
                return;
            };
            (Some(pull_id), drafts)
        } else {
            (None, std::collections::HashMap::new())
        };
        self.message = Some(if pull {
            "Pulling from Google Drive…".into()
        } else {
            "Syncing with Google Drive…".into()
        });
        cx.notify();
        #[cfg(test)]
        if self.connection_client().is_none() && self.test_connected_override {
            self.test_drive_sync_requests.push(drive_request);
            self.test_drive_sync_operation_ids.push(Some(operation_id));
            return;
        }
        self.request_remote(
            move |client| check_drive_sync_reply(client.call(drive_request)?),
            move |this, result, window, cx| {
                this.finish_drive_sync_reply(
                    pull,
                    discard_local,
                    expected_session_id.as_deref(),
                    Some(drive_sync_id),
                    destructive_pull_id,
                    &pre_pull_drafts,
                    result,
                    window,
                    cx,
                );
            },
            window,
            cx,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finish_drive_sync_reply(
        &mut self,
        pull: bool,
        discard_local: bool,
        expected_session_id: Option<&str>,
        drive_sync_id: Option<u64>,
        destructive_pull_id: Option<u64>,
        pre_pull_drafts: &std::collections::HashMap<String, crate::notebook::FieldSnapshot>,
        result: anyhow::Result<Reply>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let operation_id = self
            .pending_destructive_pull
            .as_ref()
            .filter(|pending| Some(pending.id) == destructive_pull_id)
            .map(|pending| pending.operation_id.clone())
            .or_else(|| {
                (self.active_drive_sync_id == drive_sync_id)
                    .then(|| self.active_drive_sync_operation_id.clone())
                    .flatten()
            });
        match result {
            Ok(Reply::DriveSynced(outcome)) => {
                if !crate::workspace::same_notebook_path(self.path.as_deref(), &outcome.local_path)
                {
                    self.clear_drive_sync(drive_sync_id);
                    if self.clear_pending_destructive_drive_pull(destructive_pull_id) {
                        self.note_draft_sync(window, cx);
                        self.drain_pending_replacements(window, cx);
                    }
                    self.message = Some(
                        "Google Drive sync finished for a previous notebook path; current notebook metadata was left unchanged."
                            .into(),
                    );
                    cx.notify();
                    return;
                }
                let current_session = self
                    .connection_session_id()
                    .or_else(|| self.state.as_ref().map(|s| s.id.as_str()));
                if let Some(expected) = expected_session_id
                    && current_session != Some(expected)
                {
                    self.clear_drive_sync(drive_sync_id);
                    if self.clear_pending_destructive_drive_pull(destructive_pull_id) {
                        self.note_draft_sync(window, cx);
                        self.drain_pending_replacements(window, cx);
                    }
                    self.message = Some(
                        "Google Drive sync finished for a previous session; current notebook metadata was left unchanged."
                            .into(),
                    );
                    cx.notify();
                    return;
                }
                if let Some(state) = &mut self.state {
                    state.drive = Some(outcome.drive.clone());
                }
                self.pending_local_drive_meta = None;
                let default_message = if outcome.conflict {
                    "Google Drive conflict: use Drive menu to Pull or Force Push.".into()
                } else {
                    format!("Google Drive: {} {}", outcome.action, outcome.drive.name)
                };
                self.finish_drive_pull_confirmation_or_clear(
                    pull && discard_local,
                    outcome.conflict,
                    operation_id.as_deref(),
                    expected_session_id,
                    drive_sync_id,
                    destructive_pull_id,
                    pre_pull_drafts,
                    default_message,
                    false,
                    window,
                    cx,
                );
            }
            Ok(Reply::DriveSyncCommittedWithError { outcome, message }) => {
                self.finish_drive_sync_committed_with_error(
                    outcome,
                    message,
                    pull && discard_local,
                    expected_session_id,
                    drive_sync_id,
                    destructive_pull_id,
                    operation_id.as_deref(),
                    pre_pull_drafts,
                    window,
                    cx,
                );
                return;
            }
            Ok(_) => {
                self.clear_drive_sync(drive_sync_id);
                let cleared_guard = self.clear_pending_destructive_drive_pull(destructive_pull_id);
                if cleared_guard {
                    self.note_draft_sync(window, cx);
                    self.drain_pending_replacements(window, cx);
                }
                self.message = Some("Unexpected Drive sync response.".into());
            }
            Err(err) if is_confirmed_drive_sync_refusal(&err) => {
                self.clear_drive_sync(drive_sync_id);
                let cleared_guard = self.clear_pending_destructive_drive_pull(destructive_pull_id);
                if cleared_guard {
                    self.note_draft_sync(window, cx);
                    self.drain_pending_replacements(window, cx);
                }
                self.message = Some(format!("Google Drive sync failed: {err:#}"));
            }
            Err(err) => {
                // Transport error (connection closed/EOF/timeout) — outcome on the server is
                // unknown! Retain active Drive sync & destructive pull protection and query
                // authoritative session state before releasing protection or discarding drafts.
                let matched_sync = self.mark_drive_sync_transport_lost(drive_sync_id);
                let matched_pull =
                    self.mark_pending_destructive_drive_pull_disconnected(destructive_pull_id);
                if matched_sync || matched_pull {
                    self.request_drive_sync_status_snapshot(expected_session_id, window, cx);
                    self.message = Some(format!(
                        "Google Drive sync connection interrupted ({err:#}); checking session status…"
                    ));
                } else if drive_sync_id.is_none() && destructive_pull_id.is_none() {
                    self.message = Some(format!("Google Drive sync failed: {err:#}"));
                }
            }
        }
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_drive_pull_confirmation_or_clear(
        &mut self,
        destructive_pull: bool,
        outcome_conflict: bool,
        operation_id: Option<&str>,
        expected_session_id: Option<&str>,
        drive_sync_id: Option<u64>,
        destructive_pull_id: Option<u64>,
        pre_pull_drafts: &std::collections::HashMap<String, crate::notebook::FieldSnapshot>,
        status_message: String,
        preserve_error_message_on_unconfirmed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !destructive_pull {
            self.clear_drive_sync(drive_sync_id);
            let cleared_guard = self.clear_pending_destructive_drive_pull(destructive_pull_id);
            if cleared_guard {
                self.note_draft_sync(window, cx);
                self.drain_pending_replacements(window, cx);
            }
            self.message = Some(status_message);
            return;
        }
        match self.drive_pull_direct_reply_confirmation(operation_id, outcome_conflict) {
            crate::notebook::DrivePullDiscardConfirmation::ConfirmedDiscard => {
                self.clear_drive_sync(drive_sync_id);
                let cleared_guard = self.clear_pending_destructive_drive_pull(destructive_pull_id);
                if destructive_pull_id.is_none() || cleared_guard {
                    self.discard_local_drafts_after_pull(pre_pull_drafts, window, cx);
                }
                if cleared_guard {
                    self.drain_pending_replacements(window, cx);
                }
                self.message = Some(status_message);
            }
            crate::notebook::DrivePullDiscardConfirmation::ConfirmedPreserve => {
                self.clear_drive_sync(drive_sync_id);
                let cleared_guard = self.clear_pending_destructive_drive_pull(destructive_pull_id);
                if cleared_guard {
                    self.note_draft_sync(window, cx);
                    self.drain_pending_replacements(window, cx);
                }
                self.message = Some(status_message);
            }
            crate::notebook::DrivePullDiscardConfirmation::Unconfirmed => {
                // Direct reply arrived before server confirmation of `(op_id, committed, discard_drafts)`:
                // RETAIN the pending destructive pull guard, NEVER discard drafts yet, and
                // immediately probe authoritative `Request::Status`!
                self.clear_drive_sync(drive_sync_id);
                let retained = self
                    .mark_pending_destructive_drive_pull_awaiting_confirmation(destructive_pull_id);
                if retained || self.pending_destructive_pull.is_some() {
                    self.request_drive_sync_status_snapshot(expected_session_id, window, cx);
                }
                self.message = Some(if preserve_error_message_on_unconfirmed {
                    status_message
                } else {
                    "Confirming Google Drive pull status…".into()
                });
            }
        }
    }

    /// Reconcile a Drive pull that committed and reloaded on disk while manifest persistence
    /// or post-replace directory fsync failed (`Reply::DriveSyncCommittedWithError`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finish_drive_sync_committed_with_error(
        &mut self,
        outcome: turbobook::drive::DriveSyncOutcome,
        message: String,
        destructive_pull: bool,
        expected_session_id: Option<&str>,
        drive_sync_id: Option<u64>,
        destructive_pull_id: Option<u64>,
        operation_id: Option<&str>,
        pre_pull_drafts: &std::collections::HashMap<String, crate::notebook::FieldSnapshot>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let resolved_operation_id = operation_id.map(str::to_owned).or_else(|| {
            self.pending_destructive_pull
                .as_ref()
                .filter(|pending| Some(pending.id) == destructive_pull_id)
                .map(|pending| pending.operation_id.clone())
        });
        if !crate::workspace::same_notebook_path(self.path.as_deref(), &outcome.local_path) {
            self.clear_drive_sync(drive_sync_id);
            if self.clear_pending_destructive_drive_pull(destructive_pull_id) {
                self.note_draft_sync(window, cx);
                self.drain_pending_replacements(window, cx);
            }
            self.message = Some(
                "Google Drive sync finished for a previous notebook path; current notebook metadata was left unchanged."
                    .into(),
            );
            cx.notify();
            return;
        }
        let current_session = self
            .connection_session_id()
            .or_else(|| self.state.as_ref().map(|s| s.id.as_str()));
        if let Some(expected) = expected_session_id
            && current_session != Some(expected)
        {
            self.clear_drive_sync(drive_sync_id);
            if self.clear_pending_destructive_drive_pull(destructive_pull_id) {
                self.note_draft_sync(window, cx);
                self.drain_pending_replacements(window, cx);
            }
            self.message = Some(
                "Google Drive sync finished for a previous session; current notebook metadata was left unchanged."
                    .into(),
            );
            cx.notify();
            return;
        }
        if let Some(state) = &mut self.state {
            state.drive = Some(outcome.drive.clone());
        }
        self.pending_local_drive_meta = None;
        let warning_message = if message.trim().is_empty() {
            format!(
                "Google Drive pull saved {}, but sync metadata could not be finalized.",
                outcome.drive.name
            )
        } else {
            message
        };
        self.finish_drive_pull_confirmation_or_clear(
            destructive_pull,
            outcome.conflict,
            resolved_operation_id.as_deref(),
            expected_session_id,
            drive_sync_id,
            destructive_pull_id,
            pre_pull_drafts,
            warning_message,
            true,
            window,
            cx,
        );
        cx.notify();
    }

    pub(crate) fn open_colab_download_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_colab_attached() {
            self.message = Some("Attach to a Google Colab runtime first.".into());
            cx.notify();
            return;
        }
        let return_focus = window.focused(cx);
        let remote_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("content/output.csv")
                .default_value("content/")
        });
        let focus = cx.focus_handle();
        remote_input.update(cx, |input, cx| input.focus(window, cx));
        cx.subscribe_in(
            &remote_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.confirm_colab_download(window, cx);
                }
            },
        )
        .detach();
        self.colab_download_modal = Some(ColabDownloadModalState {
            remote_input,
            error: None,
            focus,
            return_focus,
        });
        cx.notify();
    }

    pub(crate) fn confirm_colab_download(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(remote_path) = self
            .colab_download_modal
            .as_ref()
            .map(|m| m.remote_input.read(cx).value().trim().to_owned())
        else {
            return;
        };
        if remote_path.is_empty() || remote_path.ends_with('/') {
            if let Some(modal) = &mut self.colab_download_modal {
                modal.error = Some("Enter a remote file path (e.g. content/results.csv).".into());
                cx.notify();
            }
            return;
        }
        self.close_colab_download_modal(window, cx);

        let suggested = PathBuf::from(&remote_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("download.bin")
            .to_owned();
        let directory = self
            .path
            .as_deref()
            .filter(|_| self.remote_connection().is_none())
            .and_then(|p| p.parent())
            .map(ToOwned::to_owned)
            .or_else(std::env::home_dir)
            .unwrap_or_else(|| PathBuf::from("/"));
        let answer = cx.prompt_for_new_path(&directory, Some(&suggested));
        cx.spawn_in(window, async move |weak, cx| {
            let Ok(Ok(Some(local_path))) = answer.await else {
                return;
            };
            let _ = weak.update_in(cx, |this, window, cx| {
                this.message = Some(format!("Downloading {remote_path} from Colab…"));
                cx.notify();
                this.request_remote(
                    move |client| {
                        client
                            .colab_download(remote_path, local_path)
                            .map(Reply::ColabTransfer)
                    },
                    move |this, result, _, cx| {
                        match result {
                            Ok(Reply::ColabTransfer(report)) => {
                                this.message = Some(format!(
                                    "Downloaded {} ({} bytes)",
                                    report.local_path.display(),
                                    report.bytes
                                ));
                            }
                            Ok(_) => {}
                            Err(err) => {
                                this.message = Some(format!("Colab download failed: {err:#}"));
                            }
                        }
                        cx.notify();
                    },
                    window,
                    cx,
                );
            });
        })
        .detach();
    }

    pub(crate) fn open_drive_web_link(&mut self, url: &str, cx: &mut Context<Self>) -> bool {
        let Some(safe_url) = sanitize_web_view_link(url) else {
            self.message = Some(
                "Blocked unsafe Google Drive link (only https:// Google Drive, Colab, or Docs URLs are allowed)."
                    .into(),
            );
            cx.notify();
            return false;
        };
        cx.open_url(&safe_url);
        true
    }

    pub(crate) fn render_drive_badge(
        &self,
        colors: Colors,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let drive = self.state.as_ref()?.drive.clone()?;
        let (label, tip) = drive_badge_label(&drive);
        let dot_color = match drive.state {
            DriveSyncState::Synced => colors.success,
            DriveSyncState::Dirty => colors.warning,
            DriveSyncState::Conflict => colors.danger,
            DriveSyncState::LocalOnly => colors.muted,
        };
        let is_conflict = drive.state == DriveSyncState::Conflict;
        let web_url = drive.web_view_link.clone();
        let weak = cx.weak_entity();
        Some(
            Button::new("drive-sync-pill")
                .accessibility_id("drive-sync-pill")
                .small()
                .ghost()
                .h(px(24.))
                .px_2()
                .bg(colors.plate_fill(false))
                .rounded(px(9.))
                .border_1()
                .border_color(if is_conflict {
                    colors.danger.opacity(0.6)
                } else {
                    colors.stroke()
                })
                .dropdown_caret(true)
                .tooltip(tip)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .child(div().size(px(6.)).rounded_full().bg(dot_color))
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if is_conflict {
                                    colors.danger
                                } else {
                                    colors.ink(0.88)
                                })
                                .child(label),
                        ),
                )
                .dropdown_menu_with_anchor(gpui_kit::Anchor::TopRight, move |mut menu, _, cx| {
                    let actions_disabled = weak
                        .read_with(cx, |this, _| this.drive_sync_actions_disabled())
                        .unwrap_or(true);
                    let push_new_disabled = weak
                        .read_with(cx, |this, _| this.push_notebook_to_drive_disabled())
                        .unwrap_or(true);
                    let w_sync = weak.clone();
                    let w_pull = weak.clone();
                    let w_force = weak.clone();
                    let w_push_new = weak.clone();
                    menu = menu
                        .item(
                            PopupMenuItem::new("Sync to Google Drive")
                                .disabled(actions_disabled)
                                .on_click(move |_, window, cx| {
                                    let _ = w_sync.update(cx, |this, cx| {
                                        this.sync_notebook_with_drive(false, false, window, cx)
                                    });
                                }),
                        )
                        .item(
                            PopupMenuItem::new("Pull from Google Drive")
                                .disabled(actions_disabled)
                                .on_click(move |_, window, cx| {
                                    let _ = w_pull.update(cx, |this, cx| {
                                        this.sync_notebook_with_drive(false, true, window, cx)
                                    });
                                }),
                        )
                        .item(
                            PopupMenuItem::new("Force Push (Overwrite Drive)")
                                .disabled(actions_disabled)
                                .on_click(move |_, window, cx| {
                                    let _ = w_force.update(cx, |this, cx| {
                                        this.sync_notebook_with_drive(true, false, window, cx)
                                    });
                                }),
                        )
                        .separator();
                    if let Some(url) = web_url.clone() {
                        let w_open = weak.clone();
                        menu = menu.item(PopupMenuItem::new("Open in Colab Web").on_click(
                            move |_, _, cx| {
                                let _ = w_open.update(cx, |this, cx| {
                                    this.open_drive_web_link(&url, cx);
                                });
                            },
                        ));
                    }
                    menu.item(
                        PopupMenuItem::new("Push as New Drive Copy…")
                            .disabled(push_new_disabled)
                            .on_click(move |_, window, cx| {
                                let _ = w_push_new
                                    .update(cx, |this, cx| this.push_notebook_to_drive(window, cx));
                            }),
                    )
                })
                .into_any_element(),
        )
    }

    pub(crate) fn render_drive_modal(
        &self,
        colors: Colors,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let modal = self.drive_modal.as_ref()?;
        let mono = cx.theme().mono_font_family.clone();
        let url_input = modal.url_input.clone();
        let search_input = modal.search_input.clone();
        let loading = modal.loading;
        let opening = modal.opening.clone();
        let error = modal.error.clone();
        let files = modal.files.clone();

        let mut list_box = div()
            .id("drive-files-list")
            .flex()
            .flex_col()
            .max_h(px(280.))
            .overflow_y_scroll()
            .rounded(px(9.))
            .border_1()
            .border_color(colors.stroke())
            .bg(colors.surface);

        if loading && files.is_empty() {
            list_box = list_box.child(
                div()
                    .px_3()
                    .py_4()
                    .text_xs()
                    .text_color(colors.muted)
                    .child("Loading Google Drive notebooks…"),
            );
        } else if files.is_empty() {
            list_box = list_box.child(
                div()
                    .px_3()
                    .py_4()
                    .text_xs()
                    .text_color(colors.muted)
                    .child("No .ipynb notebooks found."),
            );
        } else {
            for (idx, file) in files.iter().enumerate() {
                let fid = file.id.clone();
                let is_opening = opening.as_deref() == Some(fid.as_str());
                let date = short_timestamp(file.modified_time.as_deref());
                list_box = list_box.child(
                    div()
                        .id(("drive-file-row", idx))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .px_3()
                        .py(px(7.))
                        .border_b_1()
                        .border_color(colors.hairline())
                        .cursor_pointer()
                        .hover(|s| s.bg(colors.ink(0.06)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_drive_target(fid.clone(), window, cx);
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(colors.foreground)
                                .child(file.name.clone()),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_family(mono.clone())
                                .text_size(px(10.))
                                .text_color(if is_opening {
                                    colors.accent
                                } else {
                                    colors.muted
                                })
                                .child(if is_opening {
                                    "Opening…".into()
                                } else {
                                    date
                                }),
                        ),
                );
            }
        }

        let url_for_btn = url_input.clone();
        Some(
            div()
                .id("drive-picker-backdrop")
                .absolute()
                .inset_0()
                .occlude()
                .bg(gpui_kit::black().opacity(0.45))
                .flex()
                .items_start()
                .justify_center()
                .pt(px(64.))
                .track_focus(&modal.focus)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        this.close_drive_modal(window, cx);
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.close_drive_modal(window, cx)),
                )
                .child(
                    div()
                        .id("drive-picker-modal")
                        .w(px(560.))
                        .rounded(px(9.))
                        .border_1()
                        .border_color(colors.stroke())
                        .bg(colors.overlay)
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .px_3()
                                .py_2()
                                .border_b_1()
                                .border_color(colors.stroke())
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(colors.foreground)
                                        .child("Google Drive & Colab"),
                                )
                                .child(
                                    div()
                                        .id("drive-picker-close")
                                        .px_2()
                                        .py(px(2.))
                                        .cursor_pointer()
                                        .font_family(mono.clone())
                                        .text_size(px(11.))
                                        .text_color(colors.muted)
                                        .hover(|s| s.bg(colors.ink(0.08)))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.close_drive_modal(window, cx);
                                        }))
                                        .child("ESC"),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_3()
                                .p_3()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(div().flex_1().child(Input::new(&url_input).small()))
                                        .child(
                                            Button::new("drive-open-url")
                                                .small()
                                                .label("Open URL")
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        let target = url_for_btn
                                                            .read(cx)
                                                            .value()
                                                            .to_string();
                                                        this.open_drive_target(target, window, cx);
                                                    },
                                                )),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div().flex_1().child(Input::new(&search_input).small()),
                                        )
                                        .child(
                                            Button::new("drive-search-refresh")
                                                .small()
                                                .ghost()
                                                .rounded(px(9.))
                                                .border_1()
                                                .border_color(colors.stroke())
                                                .label(if loading { "…" } else { "Search" })
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.refresh_drive_files(window, cx);
                                                })),
                                        ),
                                )
                                .child(list_box)
                                .children(error.map(|msg| {
                                    div()
                                        .px_2()
                                        .py(px(6.))
                                        .rounded(px(9.))
                                        .border_1()
                                        .border_color(colors.danger.opacity(0.5))
                                        .bg(colors.danger.opacity(0.08))
                                        .text_xs()
                                        .text_color(colors.danger)
                                        .child(msg)
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    pub(crate) fn render_colab_download_modal(
        &self,
        colors: Colors,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let modal = self.colab_download_modal.as_ref()?;
        let remote_input = modal.remote_input.clone();
        let error = modal.error.clone();
        Some(
            div()
                .id("colab-download-backdrop")
                .absolute()
                .inset_0()
                .occlude()
                .bg(gpui_kit::black().opacity(0.45))
                .flex()
                .items_start()
                .justify_center()
                .pt(px(96.))
                .track_focus(&modal.focus)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        this.close_colab_download_modal(window, cx);
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        this.close_colab_download_modal(window, cx);
                    }),
                )
                .child(
                    div()
                        .id("colab-download-modal")
                        .w(px(420.))
                        .rounded(px(9.))
                        .border_1()
                        .border_color(colors.stroke())
                        .bg(colors.overlay)
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .p_3()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.foreground)
                                .child("Download from Colab Runtime"),
                        )
                        .child(Input::new(&remote_input).small())
                        .children(
                            error.map(|msg| div().text_xs().text_color(colors.danger).child(msg)),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap_2()
                                .child(
                                    Button::new("colab-dl-cancel")
                                        .small()
                                        .ghost()
                                        .label("Cancel")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.close_colab_download_modal(window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("colab-dl-confirm")
                                        .small()
                                        .label("Save As…")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.confirm_colab_download(window, cx);
                                        })),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }
}

fn check_drive_sync_reply(reply: Reply) -> anyhow::Result<Reply> {
    match reply {
        reply @ Reply::DriveSyncCommittedWithError { .. } => Ok(reply),
        other => other.checked(),
    }
}

fn is_confirmed_drive_sync_refusal(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<turbobook::protocol::SessionRefusal>()
            .is_some_and(|refusal| {
                refusal.cause != Some(turbobook::protocol::ErrorCause::Disconnected)
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_badge_labels_match_sync_states() {
        let base = DriveSyncMeta {
            file_id: "1AbCdEfGhIjK".into(),
            name: "demo.ipynb".into(),
            web_view_link: None,
            last_synced_at: None,
            remote_modified_time: Some("2026-12-05T10:00:00Z".into()),
            head_revision_id: Some("rev-1".into()),
            state: DriveSyncState::Synced,
            message: None,
        };
        assert_eq!(drive_badge_label(&base).0, "Drive");
        let conflict = DriveSyncMeta {
            state: DriveSyncState::Conflict,
            ..base
        };
        assert_eq!(drive_badge_label(&conflict).0, "Drive !");
        assert_eq!(short_timestamp(Some("2026-12-05T10:00:00Z")), "2026-12-05");
        assert_eq!(short_timestamp(None), "");
    }

    #[gpui_kit::test]
    fn drive_guards_report_disconnected_and_remote_errors_and_restore_modal_focus(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(PathBuf::from("/remote/demo.tb")), cx);
            book.receive(crate::notebook::tests::state(1, "x = 1"), w, cx);
            book.enter_now("cell", false, false, w, cx);
            book
        });
        cx.run_until_parked();
        window
            .update(cx, |book, w, cx| {
                // Disconnected sync must show an explicit notice instead of silent no-op.
                book.sync_notebook_with_drive(false, false, w, cx);
                assert!(
                    book.message
                        .as_deref()
                        .is_some_and(|m| m.contains("Reconnect"))
                );

                // Remote SSH notebook must not push from local FS.
                book.remote = Some(crate::workspace_state::RemoteTab {
                    connection: turbobook::hosting::SshConnection {
                        destination: "user@host".into(),
                        executable: PathBuf::from("/usr/local/bin/turbobook"),
                    },
                    session: None,
                });
                book.push_notebook_to_drive(w, cx);
                assert!(
                    book.message
                        .as_deref()
                        .is_some_and(|m| m.contains("only available for local notebooks"))
                );

                // Drive modal saves and restores focus on dismissal.
                book.focus.focus(w, cx);
                assert!(book.focus.is_focused(w));
                book.open_drive_modal(true, w, cx);
                assert!(book.drive_modal.is_some());
                assert!(!book.focus.is_focused(w));
                book.close_drive_modal(w, cx);
                assert!(book.drive_modal.is_none());
                assert!(book.focus.is_focused(w));
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn drive_pull_helpers_detect_unsaved_unpushed_and_active_runs(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(PathBuf::from("/local/demo.tb")), cx);
            let mut snap = crate::notebook::tests::state(1, "x = 1");
            snap.saved_revision = 1;
            snap.drive = Some(DriveSyncMeta {
                file_id: "file-1".into(),
                name: "demo.ipynb".into(),
                web_view_link: None,
                last_synced_at: None,
                remote_modified_time: None,
                head_revision_id: None,
                state: DriveSyncState::Synced,
                message: None,
            });
            book.receive(snap, w, cx);
            book
        });
        window
            .update(cx, |book, w, cx| {
                assert!(!book.drive_pull_blocked_by_runs());
                assert!(!book.drive_pull_has_unsaved());
                assert!(!book.drive_pull_has_unpushed());

                // Conflict state triggers unpushed discard confirmation even when saved locally.
                book.state.as_mut().unwrap().drive.as_mut().unwrap().state =
                    DriveSyncState::Conflict;
                assert!(book.drive_pull_has_unpushed());

                // Unsaved revision triggers unsaved discard confirmation.
                book.state.as_mut().unwrap().revision = 2;
                assert!(book.drive_pull_has_unsaved());

                // Active / queued runs block pull before discarding drafts.
                book.state.as_mut().unwrap().pending.push("run-1".into());
                assert!(book.drive_pull_blocked_by_runs());

                // Drafts also mark unsaved for pull.
                book.state.as_mut().unwrap().revision = 1;
                book.state.as_mut().unwrap().pending.clear();
                book.enter_now("cell", false, false, w, cx);
                book.fields["cell"]
                    .input
                    .update(cx, |input, cx| input.set_value("x = 2", w, cx));
                book.note_draft_public(w, cx);
                assert!(book.drive_pull_has_unsaved());
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn open_drive_web_link_blocks_unsafe_urls_and_allows_google_https(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(PathBuf::from("/local/demo.tb")), cx);
            book.receive(crate::notebook::tests::state(1, "x = 1"), w, cx);
            book
        });
        cx.run_until_parked();

        for evil in [
            "file:///tmp/evil.command",
            "javascript:alert(1)",
            "smb://attacker.example/share/payload.app",
            "http://colab.research.google.com/drive/1AbCdEfGhIjK",
            "https://evil.example/drive/1AbCdEfGhIjK",
        ] {
            window
                .update(cx, |book, _, cx| {
                    book.message = None;
                    assert!(
                        !book.open_drive_web_link(evil, cx),
                        "expected unsafe link to be rejected: {evil}"
                    );
                    assert!(
                        book.message
                            .as_deref()
                            .is_some_and(|m| m.contains("Blocked unsafe Google Drive link")),
                        "expected error status for {evil}, got {:?}",
                        book.message
                    );
                })
                .unwrap();
            assert_eq!(cx.opened_url(), None, "must not open unsafe url {evil}");
        }

        for safe in [
            "https://colab.research.google.com/drive/1AbCdEfGhIjK",
            "https://drive.google.com/file/d/1AbCdEfGhIjK/view",
        ] {
            window
                .update(cx, |book, _, cx| {
                    book.message = None;
                    assert!(
                        book.open_drive_web_link(safe, cx),
                        "expected safe link to be allowed: {safe}"
                    );
                    assert_eq!(book.message, None);
                })
                .unwrap();
            assert_eq!(cx.opened_url().as_deref(), Some(safe));
        }
    }

    #[gpui_kit::test]
    fn save_as_ignores_stale_drive_push_and_sync_metadata_from_previous_path(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use turbobook::drive::{DriveOpenReport, DriveSyncOutcome};

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path_a = dir.path().join("a.tb");
        let path_b = dir.path().join("b.tb");
        std::fs::write(&path_a, "{}").unwrap();
        std::fs::write(&path_b, "{}").unwrap();

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path_b.clone()), cx);
            let mut snap = crate::notebook::tests::state(1, "x = 1");
            snap.path = Some(path_b.clone());
            book.receive(snap, w, cx);
            book.enter_now("cell", false, false, w, cx);
            book.fields["cell"]
                .input
                .update(cx, |i, cx| i.set_value("b_draft", w, cx));
            book.note_draft_public(w, cx);
            book
        });
        cx.run_until_parked();

        let drive_a = DriveSyncMeta {
            file_id: "drive-file-a".into(),
            name: "a.ipynb".into(),
            web_view_link: Some("https://colab.research.google.com/drive/drive-file-a".into()),
            last_synced_at: None,
            remote_modified_time: None,
            head_revision_id: None,
            state: DriveSyncState::Synced,
            message: None,
        };

        window
            .update(cx, |book, w, cx| {
                // 1. Stale push_local_notebook reply for path_a must NOT attach a's Drive link to b.
                let report = DriveOpenReport {
                    file: DriveFileMeta {
                        id: "drive-file-a".into(),
                        name: "a.ipynb".into(),
                        ..Default::default()
                    },
                    local_path: path_a.clone(),
                    drive: drive_a.clone(),
                };
                book.finish_push_local_notebook_result(Ok(report), cx);
                assert!(
                    book.state.as_ref().unwrap().drive.is_none(),
                    "stale Drive push for path_a must not overwrite path_b's Drive link"
                );

                // 2. Stale DriveSynced reply for path_a must NOT attach a's Drive link or discard b's drafts.
                let pre_pull = book.snapshot_local_drafts_for_pull(cx);
                let outcome = DriveSyncOutcome {
                    action: "pulled".into(),
                    conflict: false,
                    local_path: path_a.clone(),
                    drive: drive_a.clone(),
                    remote: None,
                };
                book.finish_drive_sync_reply(
                    true,
                    true,
                    None,
                    None,
                    None,
                    &pre_pull,
                    Ok(Reply::DriveSynced(outcome)),
                    w,
                    cx,
                );
                assert!(
                    book.state.as_ref().unwrap().drive.is_none(),
                    "stale Drive sync for path_a must not overwrite path_b's Drive link"
                );
                assert_eq!(book.fields["cell"].input.read(cx).value(), "b_draft");

                // 3. Matching path_b Drive push DOES apply metadata.
                let report_b = DriveOpenReport {
                    file: DriveFileMeta {
                        id: "drive-file-b".into(),
                        name: "b.ipynb".into(),
                        ..Default::default()
                    },
                    local_path: path_b.clone(),
                    drive: DriveSyncMeta {
                        file_id: "drive-file-b".into(),
                        name: "b.ipynb".into(),
                        ..drive_a
                    },
                };
                book.finish_push_local_notebook_result(Ok(report_b), cx);
                assert_eq!(
                    book.state
                        .as_ref()
                        .unwrap()
                        .drive
                        .as_ref()
                        .map(|d| d.file_id.as_str()),
                    Some("drive-file-b")
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn pending_drive_pull_confirm_rejects_stale_path_revision_or_draft_changes(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path_a = dir.path().join("a.tb");
        let path_b = dir.path().join("b.tb");
        std::fs::write(&path_a, "{}").unwrap();
        std::fs::write(&path_b, "{}").unwrap();

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path_a.clone()), cx);
            let mut snap = crate::notebook::tests::state(3, "x = 1");
            snap.path = Some(path_a.clone());
            book.receive(snap, w, cx);
            book.enter_now("cell", false, false, w, cx);
            book
        });
        cx.run_until_parked();

        let confirm_draft = window
            .update(cx, |book, w, cx| {
                // 1. Unchanged snapshot verifies cleanly.
                let confirm = book.capture_drive_pull_confirm().unwrap();
                assert_eq!(confirm.path, path_a);
                assert_eq!(confirm.revision, 3);
                book.pending_drive_pull_confirm = Some(confirm.clone());
                assert!(book.verify_and_consume_drive_pull_confirm(&confirm).is_ok());

                // 2. Revision bump while prompt is open rejects pull.
                let confirm_rev = book.capture_drive_pull_confirm().unwrap();
                book.pending_drive_pull_confirm = Some(confirm_rev.clone());
                book.state.as_mut().unwrap().revision = 4;
                assert!(
                    book.verify_and_consume_drive_pull_confirm(&confirm_rev)
                        .is_err()
                );

                // 3. Path change (Save As) while prompt is open rejects pull.
                let confirm_path = book.capture_drive_pull_confirm().unwrap();
                book.pending_drive_pull_confirm = Some(confirm_path.clone());
                book.path = Some(path_b.clone());
                assert!(
                    book.verify_and_consume_drive_pull_confirm(&confirm_path)
                        .is_err()
                );

                // 4. Server draft_generation change (e.g. another editor's draft_changed event) while prompt is open rejects pull.
                let confirm_server_draft = book.capture_drive_pull_confirm().unwrap();
                assert_eq!(confirm_server_draft.server_draft_generation, 0);
                book.pending_drive_pull_confirm = Some(confirm_server_draft.clone());
                book.state.as_mut().unwrap().draft_generation = 1;
                assert!(
                    book.verify_and_consume_drive_pull_confirm(&confirm_server_draft)
                        .is_err()
                );

                // 5. Local draft change while prompt is open rejects pull.
                let confirm_draft = book.capture_drive_pull_confirm().unwrap();
                assert_eq!(confirm_draft.server_draft_generation, 1);
                book.pending_drive_pull_confirm = Some(confirm_draft.clone());
                book.fields["cell"].input.update(cx, |i, cx| {
                    i.set_value("x = 999", w, cx);
                    cx.emit(InputEvent::Change);
                });
                confirm_draft
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |book, _, _| {
                assert!(
                    book.verify_and_consume_drive_pull_confirm(&confirm_draft)
                        .is_err()
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn confirmed_drive_pull_wraps_request_in_at_notebook_and_retains_all_guards(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path_a = dir.path().join("a.tb");
        std::fs::write(&path_a, "{}").unwrap();

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path_a.clone()), cx);
            let mut snap = crate::notebook::tests::state(5, "x = 1");
            snap.id = "sess-a".into();
            snap.path = Some(path_a.clone());
            snap.draft_generation = 9;
            book.receive(snap, w, cx);
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, _, _| {
                let confirm = book.capture_drive_pull_confirm().unwrap();
                assert_eq!(confirm.path, path_a);
                assert_eq!(confirm.session_id, "sess-a");
                assert_eq!(confirm.revision, 5);
                assert_eq!(confirm.server_draft_generation, 9);

                // Confirmed pull MUST wrap DriveSync inside Request::AtNotebook with both
                // confirmed path and expected_session, while preserving both server counters.
                let req = build_drive_sync_request(
                    false,
                    true,
                    true,
                    Some(&confirm),
                    Some(&path_a),
                    Some("sess-a"),
                    None,
                    Some("op-confirm-1".into()),
                );
                match req {
                    Request::AtNotebook {
                        path,
                        expected_session,
                        request: inner,
                    } => {
                        assert_eq!(path, path_a);
                        assert_eq!(expected_session.as_deref(), Some("sess-a"));
                        match *inner {
                            Request::DriveSync {
                                force,
                                pull,
                                discard_local,
                                expected_revision,
                                expected_draft_generation,
                                expected_file_id,
                                operation_id,
                            } => {
                                assert!(!force);
                                assert!(pull);
                                assert!(discard_local);
                                assert_eq!(expected_revision, Some(5));
                                assert_eq!(expected_draft_generation, Some(9));
                                assert_eq!(expected_file_id, confirm.file_id);
                                assert_eq!(operation_id.as_deref(), Some("op-confirm-1"));
                            }
                            other => panic!("expected DriveSync inside AtNotebook, got {other:?}"),
                        }
                    }
                    other => {
                        panic!("expected confirmed Drive pull wrapped in AtNotebook, got {other:?}")
                    }
                }

                // Session change while confirmation dialog is open MUST also be rejected.
                book.pending_drive_pull_confirm = Some(confirm.clone());
                book.state.as_mut().unwrap().id = "sess-b".into();
                assert!(
                    book.verify_and_consume_drive_pull_confirm(&confirm)
                        .is_err()
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn finish_drive_sync_committed_with_error_reconciles_drafts_status_and_guards(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use turbobook::drive::DriveSyncOutcome;

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path_a = dir.path().join("a.tb");
        let path_b = dir.path().join("b.tb");
        std::fs::write(&path_a, "{}").unwrap();
        std::fs::write(&path_b, "{}").unwrap();

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path_a.clone()), cx);
            let mut snap = crate::notebook::tests::many_cells(2);
            snap.id = "sess-a".into();
            snap.path = Some(path_a.clone());
            book.receive(snap, w, cx);
            book.enter_now("row-0", false, false, w, cx);
            book.ensure_field("row-1", w, cx);
            book
        });
        cx.run_until_parked();

        // Dirty both cells before confirming pull.
        window
            .update(cx, |book, w, cx| {
                book.fields["row-0"].input.update(cx, |i, cx| {
                    i.set_value("pre_confirm_draft_0", w, cx);
                    cx.emit(InputEvent::Change);
                });
                book.fields["row-1"].input.update(cx, |i, cx| {
                    i.set_value("pre_confirm_draft_1", w, cx);
                    cx.emit(InputEvent::Change);
                });
            })
            .unwrap();
        cx.run_until_parked();

        let unsynced_drive = DriveSyncMeta {
            file_id: "file-a".into(),
            name: "a.ipynb".into(),
            web_view_link: None,
            last_synced_at: None,
            remote_modified_time: None,
            head_revision_id: None,
            state: DriveSyncState::Dirty,
            message: Some("manifest write failed".into()),
        };

        window
            .update(cx, |book, w, cx| {
                let pre_pull = book.snapshot_local_drafts_for_pull(cx);
                assert_eq!(
                    pre_pull.get("row-0").map(|s| s.text.as_str()),
                    Some("pre_confirm_draft_0")
                );
                assert_eq!(
                    pre_pull.get("row-1").map(|s| s.text.as_str()),
                    Some("pre_confirm_draft_1")
                );

                // User types new text in row-1 AFTER confirming pull (must be preserved!).
                book.fields["row-1"].input.update(cx, |i, cx| {
                    i.set_value("typed_after_confirm_1", w, cx);
                    cx.emit(InputEvent::Change);
                });

                // Simulate pulled notebook reloaded on server with new sources.
                book.state.as_mut().unwrap().cells[0].revision = 2;
                book.state.as_mut().unwrap().cells[0].source = "pulled_row_0 = 10".into();
                book.state.as_mut().unwrap().cells[1].revision = 2;
                book.state.as_mut().unwrap().cells[1].source = "pulled_row_1 = 20".into();

                // 1. Wrong notebook path is ignored without discarding drafts or updating Drive meta.
                book.last_observed_drive_pull_outcome = Some(("op-cwe-1".into(), true, true));
                book.finish_drive_sync_committed_with_error(
                    DriveSyncOutcome {
                        action: "pulled".into(),
                        conflict: false,
                        local_path: path_b.clone(),
                        drive: unsynced_drive.clone(),
                        remote: None,
                    },
                    "manifest failed".into(),
                    true,
                    Some("sess-a"),
                    None,
                    None,
                    Some("op-cwe-1"),
                    &pre_pull,
                    w,
                    cx,
                );
                assert!(book.state.as_ref().unwrap().drive.is_none());
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "pre_confirm_draft_0"
                );

                // 2. Wrong session identity is ignored without discarding drafts or updating Drive meta.
                book.finish_drive_sync_committed_with_error(
                    DriveSyncOutcome {
                        action: "pulled".into(),
                        conflict: false,
                        local_path: path_a.clone(),
                        drive: unsynced_drive.clone(),
                        remote: None,
                    },
                    "manifest failed".into(),
                    true,
                    Some("sess-stale"),
                    None,
                    None,
                    Some("op-cwe-1"),
                    &pre_pull,
                    w,
                    cx,
                );
                assert!(book.state.as_ref().unwrap().drive.is_none());
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "pre_confirm_draft_0"
                );

                // 3. Matching path + session + server confirmation discards pre-confirmation row-0
                // draft, preserves post-confirmation row-1 edits, applies unsynced Drive status,
                // and shows warning!
                book.finish_drive_sync_committed_with_error(
                    DriveSyncOutcome {
                        action: "pulled".into(),
                        conflict: false,
                        local_path: path_a.clone(),
                        drive: unsynced_drive.clone(),
                        remote: None,
                    },
                    "Drive pull saved on disk, but manifest update failed.".into(),
                    true,
                    Some("sess-a"),
                    None,
                    None,
                    Some("op-cwe-1"),
                    &pre_pull,
                    w,
                    cx,
                );
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "pulled_row_0 = 10"
                );
                assert_eq!(
                    book.fields["row-1"].input.read(cx).value(),
                    "typed_after_confirm_1"
                );
                assert_eq!(
                    book.state.as_ref().unwrap().drive.as_ref().map(|d| d.state),
                    Some(DriveSyncState::Dirty)
                );
                assert_eq!(
                    book.message.as_deref(),
                    Some("Drive pull saved on disk, but manifest update failed.")
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn finish_drive_sync_reply_routes_committed_with_error_and_preserves_post_confirm_edits(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use turbobook::drive::DriveSyncOutcome;

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path_a = dir.path().join("a.tb");
        std::fs::write(&path_a, "{}").unwrap();

        let outcome = DriveSyncOutcome {
            action: "pulled".into(),
            conflict: false,
            local_path: path_a.clone(),
            drive: DriveSyncMeta {
                file_id: "file-a".into(),
                name: "a.ipynb".into(),
                web_view_link: None,
                last_synced_at: None,
                remote_modified_time: None,
                head_revision_id: None,
                state: DriveSyncState::Dirty,
                message: Some("manifest write failed".into()),
            },
            remote: None,
        };

        // check_drive_sync_reply preserves DriveSyncCommittedWithError while rejecting Reply::Error.
        let preserved = check_drive_sync_reply(Reply::DriveSyncCommittedWithError {
            outcome: outcome.clone(),
            message: "Manifest update failed after commit.".into(),
        })
        .expect("committed-with-error reply must be preserved for desktop reconciliation");
        assert!(matches!(
            preserved,
            Reply::DriveSyncCommittedWithError { .. }
        ));
        assert!(
            check_drive_sync_reply(Reply::Error {
                code: "conflict".into(),
                message: "plain error".into(),
                cause: None,
            })
            .is_err()
        );

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path_a.clone()), cx);
            let mut snap = crate::notebook::tests::many_cells(2);
            snap.id = "sess-a".into();
            snap.path = Some(path_a.clone());
            book.receive(snap, w, cx);
            book.enter_now("row-0", false, false, w, cx);
            book.ensure_field("row-1", w, cx);
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                book.fields["row-0"].input.update(cx, |i, cx| {
                    i.set_value("draft_0_before_pull", w, cx);
                    cx.emit(InputEvent::Change);
                });
                book.fields["row-1"].input.update(cx, |i, cx| {
                    i.set_value("draft_1_before_pull", w, cx);
                    cx.emit(InputEvent::Change);
                });
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                let (pull_id, pre_pull) = book
                    .begin_pending_destructive_drive_pull_with_operation_id(
                        "op-route-cwe".into(),
                        cx,
                    )
                    .expect("start destructive pull");
                book.fields["row-1"].input.update(cx, |i, cx| {
                    i.set_value("draft_1_typed_during_pull", w, cx);
                    cx.emit(InputEvent::Change);
                });
                book.state.as_mut().unwrap().cells[0].revision = 2;
                book.state.as_mut().unwrap().cells[0].source = "pulled_0 = 1".into();
                book.state.as_mut().unwrap().cells[1].revision = 2;
                book.state.as_mut().unwrap().cells[1].source = "pulled_1 = 2".into();
                book.last_observed_drive_pull_outcome = Some(("op-route-cwe".into(), true, true));

                book.finish_drive_sync_reply(
                    true,
                    true,
                    Some("sess-a"),
                    None,
                    Some(pull_id),
                    &pre_pull,
                    Ok(preserved),
                    w,
                    cx,
                );
                assert_eq!(book.fields["row-0"].input.read(cx).value(), "pulled_0 = 1");
                assert_eq!(
                    book.fields["row-1"].input.read(cx).value(),
                    "draft_1_typed_during_pull"
                );
                assert_eq!(
                    book.state.as_ref().unwrap().drive.as_ref().map(|d| d.state),
                    Some(DriveSyncState::Dirty)
                );
                assert_eq!(
                    book.message.as_deref(),
                    Some("Manifest update failed after commit.")
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn second_destructive_drive_pull_rejected_without_clearing_first_pull_protection(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use turbobook::drive::DriveSyncOutcome;

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.tb");
        std::fs::write(&path, "{}").unwrap();

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            book.test_connected_override = true;
            let mut snap = crate::notebook::tests::many_cells(2);
            snap.id = "sess-1".into();
            snap.path = Some(path.clone());
            snap.cells[0].source = "x = 0".into();
            snap.cells[1].source = "y = 0".into();
            book.receive(snap, w, cx);
            book.enter_now("row-0", false, false, w, cx);
            book.ensure_field("row-1", w, cx);
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                book.fields["row-0"].input.update(cx, |i, cx| {
                    i.set_value("discard_me = 1", w, cx);
                    cx.emit(InputEvent::Change);
                });
            })
            .unwrap();
        cx.run_until_parked();

        let (sync_id_1, pull_1) = window
            .update(cx, |book, w, cx| {
                book.test_submitted_cells.clear();
                book.test_sent_drafts.clear();
                book.test_drive_sync_requests.clear();
                assert!(!book.drive_sync_actions_disabled());

                // 1. Dispatch destructive pull #1 -> Drive menu actions become disabled.
                let confirm1 = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm1.clone()), w, cx);
                assert_eq!(book.test_drive_sync_requests.len(), 1);
                assert!(
                    book.drive_sync_actions_disabled(),
                    "Drive pull menu action must be disabled while pull #1 is in flight"
                );
                let sync_id_1 = book.active_drive_sync_id.expect("sync #1 active");
                let pull_1 = book
                    .pending_destructive_pull
                    .clone()
                    .expect("destructive pull #1 active");

                // 2. Starting a second pull MUST be rejected BEFORE opening its confirmation prompt.
                book.sync_notebook_with_drive(false, true, w, cx);
                assert!(
                    book.pending_drive_pull_confirm.is_none(),
                    "second pull must not open a confirmation prompt while pull #1 is in flight"
                );
                assert!(
                    book.message
                        .as_deref()
                        .is_some_and(|m| m.contains("already in progress")),
                    "unexpected status: {:?}",
                    book.message
                );
                assert_eq!(book.test_drive_sync_requests.len(), 1);

                // 3. Even a direct second dispatch attempt (e.g. from a stale prompt) MUST be
                // rejected without overwriting pull #1's protection!
                book.execute_drive_sync(false, true, true, Some(confirm1), w, cx);
                assert_eq!(book.test_drive_sync_requests.len(), 1);
                assert_eq!(book.active_drive_sync_id, Some(sync_id_1));
                assert_eq!(book.pending_destructive_pull.as_ref(), Some(&pull_1));
                assert!(
                    book.begin_pending_destructive_drive_pull(cx).is_none(),
                    "begin_pending_destructive_drive_pull must never overwrite an existing pull"
                );

                // 4. A rejected/mismatched pull #2 reply MUST NOT clear pull #1's protection.
                book.finish_drive_sync_reply(
                    true,
                    true,
                    Some("sess-1"),
                    Some(sync_id_1 + 99),
                    Some(pull_1.id + 99),
                    &pull_1.drafts,
                    Err(anyhow::anyhow!("rejected concurrent pull")),
                    w,
                    cx,
                );
                assert_eq!(book.active_drive_sync_id, Some(sync_id_1));
                assert_eq!(book.pending_destructive_pull.as_ref(), Some(&pull_1));
                assert!(book.drive_sync_actions_disabled());

                // 5. Navigating away while pull #1 is still in flight MUST NOT publish the draft
                // or send any Draft RPC!
                book.enter("row-1", true, w, cx);
                assert_eq!(book.active, "row-1");
                book.enter("row-0", true, w, cx);
                book.note_draft_public(w, cx);
                assert!(
                    book.test_submitted_cells.is_empty(),
                    "pull #1's draft protection must still block publish on navigation"
                );
                assert!(
                    book.test_sent_drafts.is_empty(),
                    "pull #1's draft protection must still block Draft RPCs"
                );
                (sync_id_1, pull_1)
            })
            .unwrap();

        // Advance the draft debounce timer while pull #1 is STILL in flight -> zero publications
        // and zero Draft RPCs may fire before pull #1 completes!
        cx.background_executor
            .advance_clock(std::time::Duration::from_millis(250));
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                assert!(book.test_submitted_cells.is_empty());
                assert!(book.test_sent_drafts.is_empty());
                assert!(book.drive_sync_actions_disabled());

                // 6. Completing pull #1 with explicit server confirmation clears both guards,
                // re-enables Drive menu actions, and discards the confirmed draft.
                book.state.as_mut().unwrap().cells[0].revision = 2;
                book.state.as_mut().unwrap().cells[0].source = "pulled_remote = 99".into();
                book.last_observed_drive_pull_outcome =
                    Some((pull_1.operation_id.clone(), true, true));
                let outcome = DriveSyncOutcome {
                    action: "pulled".into(),
                    conflict: false,
                    local_path: path.clone(),
                    drive: DriveSyncMeta {
                        file_id: "file-1".into(),
                        name: "demo.ipynb".into(),
                        web_view_link: None,
                        last_synced_at: None,
                        remote_modified_time: None,
                        head_revision_id: None,
                        state: DriveSyncState::Synced,
                        message: None,
                    },
                    remote: None,
                };
                book.finish_drive_sync_reply(
                    true,
                    true,
                    Some("sess-1"),
                    Some(sync_id_1),
                    Some(pull_1.id),
                    &pull_1.drafts,
                    Ok(Reply::DriveSynced(outcome)),
                    w,
                    cx,
                );
                assert!(book.active_drive_sync_id.is_none());
                assert!(book.pending_destructive_pull.is_none());
                assert!(!book.drive_sync_actions_disabled());
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "pulled_remote = 99"
                );
                assert!(book.test_submitted_cells.is_empty());
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn push_as_new_drive_copy_serializes_with_drive_sync_and_refreshes_link_metadata(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use turbobook::drive::{DriveOpenReport, DriveSyncOutcome};

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.tb");
        std::fs::write(&path, "{}").unwrap();
        let other_path = dir.path().join("other.tb");
        std::fs::write(&other_path, "{}").unwrap();

        let drive_a = DriveSyncMeta {
            file_id: "file-a".into(),
            name: "demo_a.ipynb".into(),
            web_view_link: Some("https://colab.research.google.com/drive/file-a".into()),
            last_synced_at: None,
            remote_modified_time: None,
            head_revision_id: None,
            state: DriveSyncState::Synced,
            message: None,
        };
        let drive_b = DriveSyncMeta {
            file_id: "file-b".into(),
            name: "demo_b.ipynb".into(),
            web_view_link: Some("https://colab.research.google.com/drive/file-b".into()),
            last_synced_at: None,
            remote_modified_time: None,
            head_revision_id: None,
            state: DriveSyncState::Synced,
            message: None,
        };

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            book.test_connected_override = true;
            let mut snap = crate::notebook::tests::state(1, "x = 1");
            snap.id = "sess-push-copy".into();
            snap.path = Some(path.clone());
            snap.saved_revision = 1;
            snap.drive = Some(drive_a.clone());
            book.receive(snap, w, cx);
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                assert!(!book.drive_sync_actions_disabled());
                assert!(!book.push_notebook_to_drive_disabled());

                // 1. Start "Sync to Google Drive" (file A) -> Push as New Drive Copy MUST be
                //    disabled in menu AND rejected before starting!
                book.execute_drive_sync(false, false, false, None, w, cx);
                let sync_a_id = book.active_drive_sync_id.expect("sync A active");
                assert_eq!(book.test_drive_sync_requests.len(), 1);
                assert!(book.drive_sync_actions_disabled());
                assert!(
                    book.push_notebook_to_drive_disabled(),
                    "Push as New Drive Copy menu item must be disabled while Sync to Google Drive is in flight"
                );

                book.push_notebook_to_drive(w, cx);
                assert!(
                    book.test_push_new_copy_paths.is_empty(),
                    "Push as New Drive Copy must be rejected while Sync to Google Drive is in flight"
                );
                assert!(
                    book.message
                        .as_deref()
                        .is_some_and(|m| m.contains("already in progress")),
                    "unexpected status: {:?}",
                    book.message
                );
                assert_eq!(book.active_drive_sync_id, Some(sync_a_id));

                // Complete Sync A -> guard releases, actions re-enable.
                let outcome_a = DriveSyncOutcome {
                    action: "pushed".into(),
                    conflict: false,
                    local_path: path.clone(),
                    drive: drive_a.clone(),
                    remote: None,
                };
                book.finish_drive_sync_reply(
                    false,
                    false,
                    Some("sess-push-copy"),
                    Some(sync_a_id),
                    None,
                    &std::collections::HashMap::new(),
                    Ok(Reply::DriveSynced(outcome_a)),
                    w,
                    cx,
                );
                assert!(book.active_drive_sync_id.is_none());
                assert!(!book.push_notebook_to_drive_disabled());

                // 2. Start "Push as New Drive Copy" (clean local notebook) -> holds
                //    `active_local_drive_push_id` across upload so concurrent Sync/Pull/Push Copy
                //    are ALL disabled and rejected!
                book.push_notebook_to_drive(w, cx);
                let copy_sync_id = book
                    .active_local_drive_push_id
                    .expect("Push as New Drive Copy must hold active_local_drive_push_id");
                assert_eq!(book.test_push_new_copy_paths, vec![path.clone()]);
                assert!(book.drive_sync_in_flight());
                assert!(book.drive_sync_actions_disabled());
                assert!(book.push_notebook_to_drive_disabled());

                book.sync_notebook_with_drive(false, false, w, cx);
                book.sync_notebook_with_drive(false, true, w, cx);
                book.push_notebook_to_drive(w, cx);
                assert_eq!(
                    book.test_drive_sync_requests.len(),
                    1,
                    "concurrent Sync/Pull must be blocked while Push as New Drive Copy is in flight"
                );
                assert_eq!(
                    book.test_push_new_copy_paths.len(),
                    1,
                    "concurrent second Push as New Drive Copy must be blocked"
                );

                // Post-save continuation with mismatched push_id or changed path MUST be rejected
                // without disturbing the active copy upload's guard!
                book.continue_push_local_notebook_after_save(
                    path.clone(),
                    copy_sync_id + 99,
                    w,
                    cx,
                );
                assert_eq!(book.active_local_drive_push_id, Some(copy_sync_id));
                assert_eq!(book.test_push_new_copy_paths.len(), 1);

                // Stale completion from an old push_id MUST NOT overwrite Drive metadata or clear
                // the active guard!
                let report_stale = DriveOpenReport {
                    file: DriveFileMeta {
                        id: "file-stale".into(),
                        name: "stale.ipynb".into(),
                        ..Default::default()
                    },
                    local_path: path.clone(),
                    drive: DriveSyncMeta {
                        file_id: "file-stale".into(),
                        ..drive_a.clone()
                    },
                };
                book.finish_push_local_notebook_result_for_sync(
                    Ok(report_stale),
                    Some(copy_sync_id + 99),
                    cx,
                );
                assert_eq!(book.active_local_drive_push_id, Some(copy_sync_id));
                assert_eq!(
                    book.state
                        .as_ref()
                        .unwrap()
                        .drive
                        .as_ref()
                        .map(|d| d.file_id.as_str()),
                    Some("file-a")
                );

                // 3. Matching completion updates authoritative Drive metadata to file B BEFORE
                //    releasing `active_local_drive_push_id`, and subsequent non-Drive stream updates
                //    with stale file A do NOT regress metadata back to file A!
                let report_b = DriveOpenReport {
                    file: DriveFileMeta {
                        id: "file-b".into(),
                        name: "demo_b.ipynb".into(),
                        ..Default::default()
                    },
                    local_path: path.clone(),
                    drive: drive_b.clone(),
                };
                book.finish_push_local_notebook_result_for_sync(
                    Ok(report_b),
                    Some(copy_sync_id),
                    cx,
                );
                assert!(book.active_local_drive_push_id.is_none());
                assert!(!book.drive_sync_in_flight());
                assert_eq!(
                    book.state
                        .as_ref()
                        .unwrap()
                        .drive
                        .as_ref()
                        .map(|d| d.file_id.as_str()),
                    Some("file-b")
                );

                let mut stale_stream_snap = book.state.clone().unwrap();
                stale_stream_snap.event += 1;
                stale_stream_snap.drive = Some(drive_a.clone());
                book.receive(stale_stream_snap, w, cx);
                assert_eq!(
                    book.state
                        .as_ref()
                        .unwrap()
                        .drive
                        .as_ref()
                        .map(|d| d.file_id.as_str()),
                    Some("file-b"),
                    "stale non-Drive snapshot must not regress Drive link metadata back to file A"
                );

                // 4. Post-save path-change guard rejects continuing upload and clears its own guard.
                let save_sync_id = book
                    .begin_local_drive_push()
                    .expect("acquire local push for save test");
                book.continue_push_local_notebook_after_save(
                    other_path.clone(),
                    save_sync_id,
                    w,
                    cx,
                );
                assert!(book.active_local_drive_push_id.is_none());
                assert_eq!(book.test_push_new_copy_paths.len(), 1);

                // 5. Dirty notebook Push as New Drive Copy acquires `active_local_drive_push_id` BEFORE
                //    async save so concurrent Sync/Pull are blocked across the async save window,
                //    and releases the guard automatically if save aborts!
                book.test_hold_submitted_cells = true;
                book.enter_now("cell", false, false, w, cx);
                book.fields["cell"]
                    .input
                    .update(cx, |i, cx| i.set_value("x = 2", w, cx));
                book.note_draft_public(w, cx);
                assert!(book.is_dirty());

                book.push_notebook_to_drive(w, cx);
                let dirty_sync_id = book
                    .active_local_drive_push_id
                    .expect("dirty Push as New Drive Copy must hold active_local_drive_push_id across async save");
                assert!(book.drive_sync_in_flight());
                assert!(book.push_notebook_to_drive_disabled());
                book.sync_notebook_with_drive(false, false, w, cx);
                assert_eq!(book.test_drive_sync_requests.len(), 1);

                // Simulate publish failure during save_then -> handoff drops and clears guard!
                book.complete_held_submit_cell_for_test(
                    Err(anyhow::anyhow!("publish failed during save")),
                    w,
                    cx,
                );
                assert!(dirty_sync_id > 0);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |book, _, _| {
                assert!(
                    book.active_local_drive_push_id.is_none(),
                    "aborted async save during Push as New Drive Copy must release active_local_drive_push_id"
                );
                assert!(!book.drive_sync_in_flight());
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn destructive_drive_pull_retained_across_disconnect_and_reconciled_via_drive_sync_in_flight(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use turbobook::protocol::{
            CellKind, CellState, Cursor, Lifetime, OutputOwner, OutputRange, Projection,
            SessionChange, SessionState,
        };

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("slow-pull.tb");
        let other_path = dir.path().join("other-pull.tb");
        std::fs::write(&path, "{}").unwrap();
        std::fs::write(&other_path, "{}").unwrap();

        let drive_a = DriveSyncMeta {
            file_id: "file-a".into(),
            name: "slow_a.ipynb".into(),
            web_view_link: None,
            last_synced_at: None,
            remote_modified_time: None,
            head_revision_id: None,
            state: DriveSyncState::Dirty,
            message: None,
        };
        let drive_synced_a = DriveSyncMeta {
            state: DriveSyncState::Synced,
            ..drive_a.clone()
        };
        let drive_b = DriveSyncMeta {
            file_id: "file-b".into(),
            name: "slow_b.ipynb".into(),
            ..drive_a.clone()
        };

        let make_state =
            |p: &PathBuf, rev: u64, saved: u64, drive: Option<DriveSyncMeta>| SessionState {
                path: Some(p.clone()),
                lifetime: Lifetime::Editor,
                python: PathBuf::from("python3"),
                revision: rev,
                saved_revision: saved,
                active: None,
                pending: Vec::new(),
                pause: None,
                drafts: Vec::new(),
                editor_count: 1,
                recovery_available: false,
                recovered_drafts: Vec::new(),
                unknown_runs: Vec::new(),
                stdin_prompt: None,
                kernel_pid: None,
                kernel_rss_bytes: None,
                python_version: None,
                vars_generation: 0,
                backend: Default::default(),
                drive,
                draft_generation: 1,
                kernel_generation: 0,
                drive_sync_in_flight: false,
                drive_sync_operation_id: None,
                last_drive_pull_outcome: None,
            };

        let make_proj =
            |session: &str, seq: u64, p: &PathBuf, rev: u64, source: &str, drive| Projection {
                cursor: Cursor {
                    session: session.into(),
                    sequence: seq,
                },
                state: make_state(p, rev, rev, drive),
                cells: vec![CellState {
                    id: "row-0".into(),
                    kind: CellKind::Code,
                    source: source.into(),
                    revision: rev,
                    outputs: OutputRange {
                        owner: OutputOwner::Cell {
                            id: "row-0".into(),
                            generation: 1,
                        },
                        count: 0,
                    },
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
                }],
                runs: Vec::new(),
            };

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            book.test_connected_override = true;
            let mut snap = crate::notebook::tests::many_cells(2);
            snap.id = "sess-slow-pull".into();
            snap.path = Some(path.clone());
            snap.revision = 3;
            snap.saved_revision = 3;
            snap.draft_generation = 1;
            snap.drive = Some(drive_a.clone());
            snap.cells[0].source = "x = 0".into();
            book.receive(snap, w, cx);
            book.enter_now("row-0", false, false, w, cx);
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                book.fields["row-0"].input.update(cx, |i, cx| {
                    i.set_value("local_edit = 1", w, cx);
                    cx.emit(InputEvent::Change);
                });
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                // 1. Confirmation captures `file_id` and rejects Drive link change before pull!
                let confirm = book.capture_drive_pull_confirm().unwrap();
                assert_eq!(confirm.file_id.as_deref(), Some("file-a"));
                assert_eq!(
                    planned_drive_sync_expected_file_id(true, Some(&confirm), Some("file-a"))
                        .as_deref(),
                    Some("file-a")
                );
                book.pending_drive_pull_confirm = Some(confirm.clone());
                book.state.as_mut().unwrap().drive = Some(drive_b.clone());
                assert!(
                    book.verify_and_consume_drive_pull_confirm(&confirm)
                        .is_err(),
                    "changing linked Drive file_id while confirm prompt is open must be rejected"
                );
                book.state.as_mut().unwrap().drive = Some(drive_a.clone());
                let confirm = book.capture_drive_pull_confirm().unwrap();

                // 2. Start destructive pull -> disconnect while server pull is still running!
                book.test_submitted_cells.clear();
                book.test_sent_drafts.clear();
                book.test_drive_sync_requests.clear();
                book.execute_drive_sync(false, true, true, Some(confirm), w, cx);
                assert!(book.pending_destructive_pull.is_some());
                assert!(book.drive_sync_in_flight());

                book.disconnect_session();
                assert!(
                    book.pending_destructive_pull.is_some(),
                    "disconnect_session must retain pending_destructive_pull across disconnect"
                );
                assert!(book.pending_destructive_pull.as_ref().unwrap().disconnected);
                assert!(book.drive_sync_in_flight());

                // 3. Reconnect to SAME session & path while server STILL reports
                //    `drive_sync_in_flight == true` -> pull guard, draft & Run suppression STAY active!
                let pull_op_id = book
                    .pending_destructive_pull
                    .as_ref()
                    .unwrap()
                    .operation_id
                    .clone();
                book.apply_projection_with_state_flags(
                    make_proj(
                        "sess-slow-pull",
                        2,
                        &path,
                        3,
                        "x = 0",
                        Some(drive_a.clone()),
                    ),
                    0,
                    crate::notebook::DriveSyncServerState {
                        in_flight: true,
                        operation_id: Some(pull_op_id.clone()),
                        last_pull_outcome: None,
                    },
                    true,
                    w,
                    cx,
                );
                assert!(
                    book.pending_destructive_pull.is_some(),
                    "same-session reconnect while drive_sync_in_flight==true must retain pull guard"
                );
                assert!(book.drive_sync_in_flight());
                assert!(book.drive_sync_actions_disabled());

                book.run_cell("row-0", w, cx);
                book.note_draft_public(w, cx);
                book.sync_notebook_with_drive(false, true, w, cx);
                assert!(
                    book.test_submitted_cells.is_empty(),
                    "Run must stay suppressed while server pull is still in flight"
                );
                assert!(
                    book.test_sent_drafts.is_empty(),
                    "Draft RPCs must stay suppressed while server pull is still in flight"
                );
                assert_eq!(
                    book.test_drive_sync_requests.len(),
                    1,
                    "second pull must stay blocked while server pull is still in flight"
                );
            })
            .unwrap();

        cx.background_executor
            .advance_clock(std::time::Duration::from_millis(250));
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                assert!(book.test_sent_drafts.is_empty());

                // 4. Server completes the pull and reports `drive_sync_in_flight == false` with
                //    matching `last_drive_pull_outcome: (pull_op_id, true)` -> guard clears & pre-pull draft discards!
                let pull_op_id = book
                    .pending_destructive_pull
                    .as_ref()
                    .unwrap()
                    .operation_id
                    .clone();
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-slow-pull".into(),
                            sequence: 3,
                        },
                        kind: "drive_synced".into(),
                        actor: None,
                        state: Some(make_state(&path, 4, 4, Some(drive_synced_a.clone()))),
                        cell: Some(turbobook::protocol::CellChange::Upsert {
                            index: 0,
                            cell: CellState {
                                id: "row-0".into(),
                                kind: CellKind::Code,
                                source: "remote_pulled = 99".into(),
                                revision: 4,
                                outputs: OutputRange {
                                    owner: OutputOwner::Cell {
                                        id: "row-0".into(),
                                        generation: 2,
                                    },
                                    count: 0,
                                },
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
                            },
                        }),
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: false,
                        operation_id: None,
                        last_pull_outcome: Some((pull_op_id, true, true)),
                    }),
                    w,
                    cx,
                );
                assert!(
                    book.pending_destructive_pull.is_none(),
                    "pull guard must clear once server confirms drive_sync_in_flight == false"
                );
                assert!(!book.drive_sync_in_flight());
                assert!(!book.drive_sync_actions_disabled());
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "remote_pulled = 99"
                );

                // 5. Reconnecting to a DIFFERENT session or DIFFERENT path clears retained guard!
                let confirm2 = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm2), w, cx);
                book.disconnect_session();
                assert!(book.pending_destructive_pull.is_some());
                book.apply_projection_with_state_flags(
                    make_proj(
                        "sess-slow-pull",
                        4,
                        &other_path,
                        1,
                        "other = 1",
                        Some(drive_synced_a.clone()),
                    ),
                    0,
                    crate::notebook::DriveSyncServerState::from_in_flight(true),
                    true,
                    w,
                    cx,
                );
                assert!(
                    book.pending_destructive_pull.is_none(),
                    "different path on reconnect must clear previous path's destructive pull guard"
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn local_drive_new_copy_upload_reservation_persists_across_disconnect_and_reconnect(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use turbobook::drive::DriveOpenReport;
        use turbobook::protocol::{
            CellKind, CellState, Cursor, Lifetime, OutputOwner, OutputRange, Projection,
            SessionState,
        };

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("slow-copy.tb");
        std::fs::write(&path, "{}").unwrap();

        let drive_a = DriveSyncMeta {
            file_id: "file-a".into(),
            name: "copy_a.ipynb".into(),
            web_view_link: None,
            last_synced_at: None,
            remote_modified_time: None,
            head_revision_id: None,
            state: DriveSyncState::Synced,
            message: None,
        };
        let drive_b = DriveSyncMeta {
            file_id: "file-b".into(),
            name: "copy_b.ipynb".into(),
            ..drive_a.clone()
        };

        let make_proj = |session: &str, seq: u64| Projection {
            cursor: Cursor {
                session: session.into(),
                sequence: seq,
            },
            state: SessionState {
                path: Some(path.clone()),
                lifetime: Lifetime::Editor,
                python: PathBuf::from("python3"),
                revision: 1,
                saved_revision: 1,
                active: None,
                pending: Vec::new(),
                pause: None,
                drafts: Vec::new(),
                editor_count: 1,
                recovery_available: false,
                recovered_drafts: Vec::new(),
                unknown_runs: Vec::new(),
                stdin_prompt: None,
                kernel_pid: None,
                kernel_rss_bytes: None,
                python_version: None,
                vars_generation: 0,
                backend: Default::default(),
                drive: Some(drive_a.clone()),
                draft_generation: 0,
                kernel_generation: 0,
                drive_sync_in_flight: false,
                drive_sync_operation_id: None,
                last_drive_pull_outcome: None,
            },
            cells: vec![CellState {
                id: "cell".into(),
                kind: CellKind::Code,
                source: "x = 1".into(),
                revision: 1,
                outputs: OutputRange {
                    owner: OutputOwner::Cell {
                        id: "cell".into(),
                        generation: 1,
                    },
                    count: 0,
                },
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
            }],
            runs: Vec::new(),
        };

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            book.test_connected_override = true;
            let mut snap = crate::notebook::tests::state(1, "x = 1");
            snap.id = "sess-copy-1".into();
            snap.path = Some(path.clone());
            snap.saved_revision = 1;
            snap.drive = Some(drive_a.clone());
            book.receive(snap, w, cx);
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                // 1. Start local Push as New Drive Copy -> acquires independent local reservation.
                book.push_notebook_to_drive(w, cx);
                let push_id = book
                    .active_local_drive_push_id
                    .expect("local new-copy push reservation must be acquired");
                assert_eq!(book.test_push_new_copy_paths.len(), 1);
                assert!(book.drive_sync_in_flight());

                // 2. Disconnect AND reconnect (same session, then even a new session on same path!)
                //    while the local upload is STILL running -> reservation MUST stay held and
                //    block any second concurrent upload or DriveSync!
                book.disconnect_session();
                assert_eq!(
                    book.active_local_drive_push_id,
                    Some(push_id),
                    "disconnect_session must NOT clear active_local_drive_push_id"
                );
                assert!(book.drive_sync_in_flight());

                book.apply_projection_with_state_flags(
                    make_proj("sess-copy-1", 2),
                    0,
                    crate::notebook::DriveSyncServerState::from_in_flight(false),
                    true,
                    w,
                    cx,
                );
                assert_eq!(book.active_local_drive_push_id, Some(push_id));
                assert!(book.push_notebook_to_drive_disabled());
                book.push_notebook_to_drive(w, cx);
                book.sync_notebook_with_drive(false, false, w, cx);
                assert_eq!(
                    book.test_push_new_copy_paths.len(),
                    1,
                    "reconnecting during slow new-copy upload must still block a second concurrent upload"
                );
                assert!(
                    book.test_drive_sync_requests.is_empty(),
                    "reconnecting during slow new-copy upload must still block DriveSync"
                );

                // Even reconnecting to a brand-new session for the same file keeps the local reservation!
                book.apply_projection_with_state_flags(
                    make_proj("sess-copy-2", 1),
                    0,
                    crate::notebook::DriveSyncServerState::from_in_flight(false),
                    true,
                    w,
                    cx,
                );
                assert_eq!(book.active_local_drive_push_id, Some(push_id));
                book.push_notebook_to_drive(w, cx);
                assert_eq!(book.test_push_new_copy_paths.len(), 1);

                // 3. First upload finishes -> reads resulting metadata (`file-b`) and releases guard!
                let report_b = DriveOpenReport {
                    file: DriveFileMeta {
                        id: "file-b".into(),
                        name: "copy_b.ipynb".into(),
                        ..Default::default()
                    },
                    local_path: path.clone(),
                    drive: drive_b.clone(),
                };
                book.finish_push_local_notebook_result_for_sync(Ok(report_b), Some(push_id), cx);
                assert!(book.active_local_drive_push_id.is_none());
                assert!(!book.drive_sync_in_flight());
                assert_eq!(
                    book.state
                        .as_ref()
                        .unwrap()
                        .drive
                        .as_ref()
                        .map(|d| d.file_id.as_str()),
                    Some("file-b"),
                    "completing first upload after reconnect must update Drive metadata to file-b"
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn delayed_saved_event_does_not_revert_newly_pushed_drive_copy_link(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use turbobook::drive::{DriveOpenReport, DriveSyncManifest, save_manifest};
        use turbobook::protocol::{Cursor, Lifetime, SessionChange, SessionState};

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("delayed-saved.tb");
        std::fs::write(&path, "{}").unwrap();

        let make_meta = |file_id: &str, name: &str| DriveSyncMeta {
            file_id: file_id.into(),
            name: name.into(),
            web_view_link: Some(format!("https://colab.research.google.com/drive/{file_id}")),
            last_synced_at: None,
            remote_modified_time: None,
            head_revision_id: None,
            state: DriveSyncState::Synced,
            message: None,
        };
        let drive_a = make_meta("file-a", "old_a.ipynb");
        let drive_b = make_meta("file-b", "new_b.ipynb");
        let drive_c = make_meta("file-c", "external_c.ipynb");

        let make_change = |seq: u64, kind: &str, drive: DriveSyncMeta| SessionChange {
            cursor: Cursor {
                session: "sess-saved".into(),
                sequence: seq,
            },
            kind: kind.into(),
            actor: None,
            state: Some(SessionState {
                path: Some(path.clone()),
                lifetime: Lifetime::Editor,
                python: PathBuf::from("python3"),
                revision: 2,
                saved_revision: 2,
                active: None,
                pending: Vec::new(),
                pause: None,
                drafts: Vec::new(),
                editor_count: 1,
                recovery_available: false,
                recovered_drafts: Vec::new(),
                unknown_runs: Vec::new(),
                stdin_prompt: None,
                kernel_pid: None,
                kernel_rss_bytes: None,
                python_version: None,
                vars_generation: 0,
                backend: Default::default(),
                drive: Some(drive),
                draft_generation: 0,
                kernel_generation: 0,
                drive_sync_in_flight: false,
                drive_sync_operation_id: None,
                last_drive_pull_outcome: None,
            }),
            cell: None,
            run: None,
            edit: None,
        };

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            book.test_connected_override = true;
            let mut snap = crate::notebook::tests::state(2, "x = 2");
            snap.id = "sess-saved".into();
            snap.path = Some(path.clone());
            snap.saved_revision = 2;
            snap.drive = Some(drive_a.clone());
            book.receive(snap, w, cx);
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                // Push edited notebook linked to A as new copy B, writing disk manifest for B.
                save_manifest(
                    &path,
                    &DriveSyncManifest {
                        file_id: "file-b".into(),
                        name: "new_b.ipynb".into(),
                        web_view_link: drive_b.web_view_link.clone(),
                        head_revision_id: None,
                        remote_modified_time: None,
                        last_synced_at: None,
                        last_synced_sha256: None,
                        conflict: false,
                        conflict_message: None,
                    },
                )
                .unwrap();
                let push_id = book.begin_local_drive_push().unwrap();
                book.finish_push_local_notebook_result_for_sync(
                    Ok(DriveOpenReport {
                        file: DriveFileMeta {
                            id: "file-b".into(),
                            name: "new_b.ipynb".into(),
                            ..Default::default()
                        },
                        local_path: path.clone(),
                        drive: drive_b.clone(),
                    }),
                    Some(push_id),
                    cx,
                );
                assert!(book.pending_local_drive_meta.is_some());
                assert_eq!(
                    book.state
                        .as_ref()
                        .unwrap()
                        .drive
                        .as_ref()
                        .map(|d| d.file_id.as_str()),
                    Some("file-b")
                );

                // 1. Delayed `"notebook_saved"` and `"saved"` events carrying stale file A MUST
                //    NOT clear `pending_local_drive_meta` or revert the UI to A!
                for (seq, kind) in [(2, "notebook_saved"), (3, "saved"), (4, "drive_synced")] {
                    book.apply_change_with_kernel_generation(
                        make_change(seq, kind, drive_a.clone()),
                        Some(0),
                        w,
                        cx,
                    );
                    assert!(
                        book.pending_local_drive_meta.is_some(),
                        "delayed `{kind}` event with conflicting file A must NOT clear pending_local_drive_meta"
                    );
                    assert_eq!(
                        book.state
                            .as_ref()
                            .unwrap()
                            .drive
                            .as_ref()
                            .map(|d| d.file_id.as_str()),
                        Some("file-b"),
                        "delayed `{kind}` event must NOT revert Drive link to file A"
                    );
                }

                // 2. Event matching expected `file-b` clears `pending_local_drive_meta` cleanly!
                book.apply_change_with_kernel_generation(
                    make_change(5, "notebook_saved", drive_b.clone()),
                    Some(0),
                    w,
                    cx,
                );
                assert!(
                    book.pending_local_drive_meta.is_none(),
                    "matching file-b event must clear pending_local_drive_meta"
                );
                assert_eq!(
                    book.state
                        .as_ref()
                        .unwrap()
                        .drive
                        .as_ref()
                        .map(|d| d.file_id.as_str()),
                    Some("file-b")
                );

                // 3. Re-arm pending_local_drive_meta for B, then update disk manifest to C ->
                //    disk manifest verification clears pending_local_drive_meta and accepts C!
                book.pending_local_drive_meta = Some((path.clone(), drive_b.clone()));
                save_manifest(
                    &path,
                    &DriveSyncManifest {
                        file_id: "file-c".into(),
                        name: "external_c.ipynb".into(),
                        web_view_link: drive_c.web_view_link.clone(),
                        head_revision_id: None,
                        remote_modified_time: None,
                        last_synced_at: None,
                        last_synced_sha256: None,
                        conflict: false,
                        conflict_message: None,
                    },
                )
                .unwrap();
                book.apply_change_with_kernel_generation(
                    make_change(6, "notebook_saved", drive_c.clone()),
                    Some(0),
                    w,
                    cx,
                );
                assert!(
                    book.pending_local_drive_meta.is_none(),
                    "disk manifest pointing to C must clear pending_local_drive_meta for B"
                );
                assert_eq!(
                    book.state
                        .as_ref()
                        .unwrap()
                        .drive
                        .as_ref()
                        .map(|d| d.file_id.as_str()),
                    Some("file-c")
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn drive_pull_operation_id_preserves_draft_on_canceled_pull_with_higher_revision_and_discards_only_on_confirmed_commit(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use turbobook::protocol::{Cursor, Lifetime, SessionChange, SessionState};

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pull-op-id.tb");
        std::fs::write(&path, "{}").unwrap();

        let drive_a = DriveSyncMeta {
            file_id: "file-a".into(),
            name: "demo.ipynb".into(),
            web_view_link: None,
            last_synced_at: None,
            remote_modified_time: None,
            head_revision_id: None,
            state: DriveSyncState::Conflict,
            message: None,
        };

        let make_state = |rev: u64, saved: u64| SessionState {
            path: Some(path.clone()),
            lifetime: Lifetime::Editor,
            python: PathBuf::from("python3"),
            revision: rev,
            saved_revision: saved,
            active: None,
            pending: Vec::new(),
            pause: None,
            drafts: Vec::new(),
            editor_count: 2,
            recovery_available: false,
            recovered_drafts: Vec::new(),
            unknown_runs: Vec::new(),
            stdin_prompt: None,
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            backend: Default::default(),
            drive: Some(drive_a.clone()),
            draft_generation: 2,
            kernel_generation: 0,
            drive_sync_in_flight: false,
            drive_sync_operation_id: None,
            last_drive_pull_outcome: None,
        };

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            book.test_connected_override = true;
            let mut snap = crate::notebook::tests::many_cells(2);
            snap.id = "sess-op-id".into();
            snap.path = Some(path.clone());
            snap.revision = 3;
            snap.saved_revision = 3;
            snap.draft_generation = 1;
            snap.event = 10;
            snap.drive = Some(drive_a.clone());
            snap.cells[0].source = "a = 0".into();
            snap.cells[1].source = "b = 0".into();
            book.receive(snap, w, cx);
            book.enter_now("row-0", false, false, w, cx);
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                book.fields["row-0"].input.update(cx, |i, cx| {
                    i.set_value("editor_a_unsaved_draft = 1", w, cx);
                    cx.emit(InputEvent::Change);
                });
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                // 1. Editor A starts destructive pull -> gets fresh unique UUID operation_id.
                let confirm1 = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm1), w, cx);
                let op_id_1 = book
                    .pending_destructive_pull
                    .as_ref()
                    .unwrap()
                    .operation_id
                    .clone();
                assert!(
                    uuid::Uuid::parse_str(&op_id_1).is_ok(),
                    "destructive pull operation_id must be a valid UUID"
                );
                assert_eq!(
                    book.test_drive_sync_operation_ids.last().cloned().flatten(),
                    Some(op_id_1.clone())
                );

                // Disconnect while server download is active -> reconnect while still in flight.
                book.disconnect_session();
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-op-id".into(),
                            sequence: 11,
                        },
                        kind: "cell_edited".into(),
                        actor: None,
                        state: Some(make_state(4, 4)),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: true,
                        operation_id: Some(op_id_1.clone()),
                        last_pull_outcome: None,
                    }),
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_some());

                // 2. Editor B edited another cell (advancing revision 3 -> 4!) -> server cancels
                //    pull and sends `drive_sync_failed` with `committed: false`!
                //    Desktop MUST NOT infer commit from higher revision + `drive_sync_failed`,
                //    and MUST PRESERVE Editor A's draft!
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-op-id".into(),
                            sequence: 12,
                        },
                        kind: "drive_sync_failed".into(),
                        actor: None,
                        state: Some(make_state(4, 4)),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: false,
                        operation_id: None,
                        last_pull_outcome: Some((op_id_1.clone(), false, false)),
                    }),
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_none());
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "editor_a_unsaved_draft = 1",
                    "canceled pull with higher revision MUST preserve Editor A's draft"
                );

                // 3. Unknown outcome (`last_pull_outcome: None`) OR mismatched operation_id
                //    with `committed: true` MUST NOT release on an unconfirmed StreamEvent alone,
                //    and once confirmed by an authoritative status probe MUST preserve Editor A's draft!
                let confirm2 = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm2), w, cx);
                let op_id_2 = book
                    .pending_destructive_pull
                    .as_ref()
                    .unwrap()
                    .operation_id
                    .clone();
                assert_ne!(
                    op_id_1, op_id_2,
                    "each destructive pull must allocate a fresh unique operation_id"
                );
                book.disconnect_session();
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-op-id".into(),
                            sequence: 13,
                        },
                        kind: "drive_synced".into(),
                        actor: None,
                        state: Some(make_state(5, 5)),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: false,
                        operation_id: None,
                        last_pull_outcome: Some(("unrelated-other-op".into(), true, true)),
                    }),
                    w,
                    cx,
                );
                assert!(
                    book.pending_destructive_pull.is_some(),
                    "intermediate stream event with mismatched operation_id must NOT release pending pull"
                );
                let snap_13 = book.state.clone().unwrap();
                book.finish_resumed_snapshot_reply(
                    "sess-op-id",
                    snap_13,
                    0,
                    crate::notebook::DriveSyncServerState {
                        in_flight: false,
                        operation_id: None,
                        last_pull_outcome: Some(("unrelated-other-op".into(), true, true)),
                    },
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_none());
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "editor_a_unsaved_draft = 1",
                    "mismatched operation_id outcome must NEVER discard Editor A's draft"
                );

                // 4. Unknown outcome (`None`) preserves draft too!
                let confirm3 = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm3), w, cx);
                book.disconnect_session();
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-op-id".into(),
                            sequence: 14,
                        },
                        kind: "drive_sync_failed".into(),
                        actor: None,
                        state: Some(make_state(6, 6)),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: false,
                        operation_id: None,
                        last_pull_outcome: None,
                    }),
                    w,
                    cx,
                );
                assert!(
                    book.pending_destructive_pull.is_some(),
                    "intermediate stream event with unknown outcome must NOT release pending pull"
                );
                let snap_14 = book.state.clone().unwrap();
                book.finish_resumed_snapshot_reply(
                    "sess-op-id",
                    snap_14,
                    0,
                    crate::notebook::DriveSyncServerState {
                        in_flight: false,
                        operation_id: None,
                        last_pull_outcome: None,
                    },
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_none());
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "editor_a_unsaved_draft = 1",
                    "unknown pull outcome must preserve Editor A's draft"
                );

                // 5. Explicit matching `(op_id_4, true, true)` DOES discard captured draft!
                let confirm4 = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm4), w, cx);
                let op_id_4 = book
                    .pending_destructive_pull
                    .as_ref()
                    .unwrap()
                    .operation_id
                    .clone();
                book.disconnect_session();
                book.state.as_mut().unwrap().cells[0].source = "pulled_from_drive = 42".into();
                book.state.as_mut().unwrap().cells[0].revision = 7;
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-op-id".into(),
                            sequence: 15,
                        },
                        kind: "drive_synced".into(),
                        actor: None,
                        state: Some(make_state(7, 7)),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: false,
                        operation_id: None,
                        last_pull_outcome: Some((op_id_4, true, true)),
                    }),
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_none());
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "pulled_from_drive = 42",
                    "matching (operation_id, committed == true) must discard captured pre-pull draft"
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn drive_pull_transport_error_retains_protection_and_probes_snapshot_while_refusal_clears(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use turbobook::protocol::{
            Cursor, ErrorCause, Lifetime, SessionChange, SessionRefusal, SessionState,
        };

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transport-vs-refusal.tb");
        std::fs::write(&path, "{}").unwrap();

        let drive_a = DriveSyncMeta {
            file_id: "file-a".into(),
            name: "demo.ipynb".into(),
            web_view_link: None,
            last_synced_at: None,
            remote_modified_time: None,
            head_revision_id: None,
            state: DriveSyncState::Conflict,
            message: None,
        };

        let make_state = |rev: u64, in_flight: bool| SessionState {
            path: Some(path.clone()),
            lifetime: Lifetime::Editor,
            python: PathBuf::from("python3"),
            revision: rev,
            saved_revision: rev,
            active: None,
            pending: Vec::new(),
            pause: None,
            drafts: Vec::new(),
            editor_count: 1,
            recovery_available: false,
            recovered_drafts: Vec::new(),
            unknown_runs: Vec::new(),
            stdin_prompt: None,
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            backend: Default::default(),
            drive: Some(drive_a.clone()),
            draft_generation: 1,
            kernel_generation: 0,
            drive_sync_in_flight: in_flight,
            drive_sync_operation_id: None,
            last_drive_pull_outcome: None,
        };

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            book.test_connected_override = true;
            let mut snap = crate::notebook::tests::many_cells(2);
            snap.id = "sess-transport".into();
            snap.path = Some(path.clone());
            snap.revision = 3;
            snap.saved_revision = 3;
            snap.event = 10;
            snap.drive = Some(drive_a.clone());
            snap.cells[0].source = "x = 0".into();
            book.receive(snap, w, cx);
            book.enter_now("row-0", false, false, w, cx);
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                book.fields["row-0"].input.update(cx, |i, cx| {
                    i.set_value("local_draft = 1", w, cx);
                    cx.emit(InputEvent::Change);
                });
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                // 1. Start destructive pull -> interrupt request connection with EOF while
                //    subscription stays connected!
                let confirm = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm), w, cx);
                let sync_id = book.active_drive_sync_id.expect("active_drive_sync_id");
                let pull = book
                    .pending_destructive_pull
                    .clone()
                    .expect("pending_destructive_pull");
                assert_eq!(book.test_drive_sync_status_requests, 0);

                book.finish_drive_sync_reply(
                    true,
                    true,
                    Some("sess-transport"),
                    Some(sync_id),
                    Some(pull.id),
                    &pull.drafts,
                    Err(anyhow::Error::new(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "session ended before sending a reply",
                    ))),
                    w,
                    cx,
                );

                // Transport failure MUST RETAIN BOTH `active_drive_sync_id` AND
                // `pending_destructive_pull` (marked disconnected) and immediately request
                // authoritative `Request::Snapshot`!
                assert_eq!(
                    book.active_drive_sync_id,
                    Some(sync_id),
                    "transport error must NOT clear active_drive_sync_id"
                );
                assert!(book.active_drive_sync_transport_lost);
                assert!(
                    book.pending_destructive_pull
                        .as_ref()
                        .is_some_and(|p| p.id == pull.id && p.disconnected),
                    "transport error must retain pending_destructive_pull with disconnected=true"
                );
                assert_eq!(
                    book.test_drive_sync_status_requests, 1,
                    "transport error must immediately request authoritative Request::Snapshot"
                );
                assert!(book.drive_sync_in_flight());
                assert!(book.drive_sync_actions_disabled());

                // Run & Draft RPCs stay suppressed while server pull is still active!
                book.test_submitted_cells.clear();
                book.test_sent_drafts.clear();
                book.run_cell("row-0", w, cx);
                book.note_draft_public(w, cx);
                assert!(book.test_submitted_cells.is_empty());
                assert!(book.test_sent_drafts.is_empty());

                // 2. Authoritative Snapshot confirms server is STILL downloading our operation ->
                //    BOTH guards stay active!
                let snap_in_flight = book.state.clone().unwrap();
                book.finish_resumed_snapshot_reply(
                    "sess-transport",
                    snap_in_flight,
                    0,
                    crate::notebook::DriveSyncServerState {
                        in_flight: true,
                        operation_id: Some(pull.operation_id.clone()),
                        last_pull_outcome: None,
                    },
                    w,
                    cx,
                );
                assert_eq!(book.active_drive_sync_id, Some(sync_id));
                assert!(book.pending_destructive_pull.is_some());
                assert!(book.drive_sync_in_flight());

                // 3. Subscription delivers completion confirming our operation failed (`committed: false`) ->
                //    BOTH guards release and draft is PRESERVED!
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-transport".into(),
                            sequence: 11,
                        },
                        kind: "drive_sync_failed".into(),
                        actor: None,
                        state: Some(make_state(3, false)),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: false,
                        operation_id: None,
                        last_pull_outcome: Some((pull.operation_id.clone(), false, false)),
                    }),
                    w,
                    cx,
                );
                assert!(book.active_drive_sync_id.is_none());
                assert!(!book.active_drive_sync_transport_lost);
                assert!(book.pending_destructive_pull.is_none());
                assert!(!book.drive_sync_in_flight());
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "local_draft = 1"
                );

                // 4. Confirmed server refusal (`SessionRefusal` / `Reply::Error`) clears BOTH
                //    guards immediately without probing Snapshot and preserves local draft!
                let confirm2 = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm2), w, cx);
                let sync_id_2 = book.active_drive_sync_id.expect("sync 2");
                let pull_2 = book.pending_destructive_pull.clone().expect("pull 2");
                book.finish_drive_sync_reply(
                    true,
                    true,
                    Some("sess-transport"),
                    Some(sync_id_2),
                    Some(pull_2.id),
                    &pull_2.drafts,
                    Err(SessionRefusal {
                        cause: Some(ErrorCause::FileChanged),
                        code: "conflict".into(),
                        message: "remote file changed".into(),
                    }
                    .into()),
                    w,
                    cx,
                );
                assert!(book.active_drive_sync_id.is_none());
                assert!(book.pending_destructive_pull.is_none());
                assert!(!book.drive_sync_in_flight());
                assert_eq!(
                    book.test_drive_sync_status_requests, 1,
                    "confirmed server refusal must NOT trigger an extra Snapshot status probe"
                );
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "local_draft = 1"
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn drive_pull_conflict_committed_preserves_drafts_in_direct_reply_and_reconnect(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use turbobook::drive::DriveSyncOutcome;
        use turbobook::protocol::{Cursor, Lifetime, SessionChange, SessionState};

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conflict-discard-drafts.tb");
        std::fs::write(&path, "{}").unwrap();

        let drive_conflict = DriveSyncMeta {
            file_id: "file-c".into(),
            name: "conflict.ipynb".into(),
            web_view_link: None,
            last_synced_at: None,
            remote_modified_time: None,
            head_revision_id: None,
            state: DriveSyncState::Conflict,
            message: None,
        };

        let make_state = |rev: u64, in_flight: bool| SessionState {
            path: Some(path.clone()),
            lifetime: Lifetime::Editor,
            python: PathBuf::from("python3"),
            revision: rev,
            saved_revision: rev,
            active: None,
            pending: Vec::new(),
            pause: None,
            drafts: Vec::new(),
            editor_count: 1,
            recovery_available: false,
            recovered_drafts: Vec::new(),
            unknown_runs: Vec::new(),
            stdin_prompt: None,
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            backend: Default::default(),
            drive: Some(drive_conflict.clone()),
            draft_generation: 1,
            kernel_generation: 0,
            drive_sync_in_flight: in_flight,
            drive_sync_operation_id: None,
            last_drive_pull_outcome: None,
        };

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            book.test_connected_override = true;
            let mut snap = crate::notebook::tests::many_cells(2);
            snap.id = "sess-conflict".into();
            snap.path = Some(path.clone());
            snap.revision = 3;
            snap.saved_revision = 3;
            snap.event = 10;
            snap.drive = Some(drive_conflict.clone());
            snap.cells[0].source = "x = 'base'".into();
            book.receive(snap, w, cx);
            book.enter_now("row-0", false, false, w, cx);
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                book.fields["row-0"].input.update(cx, |i, cx| {
                    i.set_value("important_local_draft = 1", w, cx);
                    cx.emit(InputEvent::Change);
                });
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                // 1. Direct reply (`DriveSyncCommittedWithError` with `outcome.conflict == true`):
                //    MUST preserve pre-pull local draft!
                let confirm1 = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm1), w, cx);
                let sync1 = book.active_drive_sync_id.expect("sync 1");
                let pull1 = book.pending_destructive_pull.clone().expect("pull 1");
                book.state.as_mut().unwrap().cells[0].source = "x = 'external_conflict'".into();
                book.state.as_mut().unwrap().cells[0].revision = 4;
                book.finish_drive_sync_reply(
                    true,
                    true,
                    Some("sess-conflict"),
                    Some(sync1),
                    Some(pull1.id),
                    &pull1.drafts,
                    Ok(Reply::DriveSyncCommittedWithError {
                        outcome: DriveSyncOutcome {
                            action: "pulled".into(),
                            conflict: true,
                            local_path: path.clone(),
                            drive: drive_conflict.clone(),
                            remote: None,
                        },
                        message: "post-replace dir fsync failed after concurrent external write"
                            .into(),
                    }),
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_none());
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "important_local_draft = 1",
                    "direct DriveSyncCommittedWithError with conflict=true must preserve local draft"
                );

                // 2. Direct reply where server already broadcast `discard_drafts == false` for the
                //    matching `operation_id` MUST ALSO preserve pre-pull local draft!
                let confirm2 = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm2), w, cx);
                let sync2 = book.active_drive_sync_id.expect("sync 2");
                let pull2 = book.pending_destructive_pull.clone().expect("pull 2");
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-conflict".into(),
                            sequence: 11,
                        },
                        kind: "drive_sync_failed".into(),
                        actor: None,
                        state: Some(make_state(4, false)),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: false,
                        operation_id: None,
                        last_pull_outcome: Some((pull2.operation_id.clone(), true, false)),
                    }),
                    w,
                    cx,
                );
                book.finish_drive_sync_reply(
                    true,
                    true,
                    Some("sess-conflict"),
                    Some(sync2),
                    Some(pull2.id),
                    &pull2.drafts,
                    Ok(Reply::DriveSynced(DriveSyncOutcome {
                        action: "pulled".into(),
                        conflict: false,
                        local_path: path.clone(),
                        drive: drive_conflict.clone(),
                        remote: None,
                    })),
                    w,
                    cx,
                );
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "important_local_draft = 1",
                    "direct reply must honor matching server discard_drafts == false"
                );

                // 3. Lost reply / reconnect path: `committed == true` AND `discard_drafts == false`
                //    (committed file replace + dir-fsync failure + concurrent external write!)
                //    MUST release protection and PRESERVE captured local draft!
                let confirm3 = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm3), w, cx);
                let sync3 = book.active_drive_sync_id.expect("sync 3");
                let pull3 = book.pending_destructive_pull.clone().expect("pull 3");
                book.finish_drive_sync_reply(
                    true,
                    true,
                    Some("sess-conflict"),
                    Some(sync3),
                    Some(pull3.id),
                    &pull3.drafts,
                    Err(anyhow::Error::new(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "reply lost during dir-fsync conflict",
                    ))),
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_some());
                let mut status_12 = book.state.clone().unwrap();
                status_12.event = 12;
                book.state.as_mut().unwrap().event = 12;
                book.finish_resumed_snapshot_reply(
                    "sess-conflict",
                    status_12,
                    0,
                    crate::notebook::DriveSyncServerState {
                        in_flight: false,
                        operation_id: None,
                        last_pull_outcome: Some((pull3.operation_id.clone(), true, false)),
                    },
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_none());
                assert!(book.active_drive_sync_id.is_none());
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "important_local_draft = 1",
                    "reconnect reconciliation with committed=true, discard_drafts=false MUST preserve captured draft"
                );

                // 4. Control: matching `(op_id, committed == true, discard_drafts == true)` DOES discard!
                let confirm4 = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm4), w, cx);
                let pull4 = book.pending_destructive_pull.clone().expect("pull 4");
                book.disconnect_session();
                book.state.as_mut().unwrap().cells[0].source = "x = 'clean_pulled'".into();
                book.state.as_mut().unwrap().cells[0].revision = 5;
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-conflict".into(),
                            sequence: 13,
                        },
                        kind: "drive_synced".into(),
                        actor: None,
                        state: Some(make_state(5, false)),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: false,
                        operation_id: None,
                        last_pull_outcome: Some((pull4.operation_id, true, true)),
                    }),
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_none());
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "x = 'clean_pulled'",
                    "matching (op_id, committed=true, discard_drafts=true) must discard captured draft"
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn earlier_queued_idle_event_cannot_release_transport_lost_drive_pull_before_or_after_status_probe(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use turbobook::protocol::{Cursor, Lifetime, SessionChange, SessionState};

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queued-idle-event-pull.tb");
        std::fs::write(&path, "{}").unwrap();

        let drive_a = DriveSyncMeta {
            file_id: "file-a".into(),
            name: "queued.ipynb".into(),
            web_view_link: None,
            last_synced_at: None,
            remote_modified_time: None,
            head_revision_id: None,
            state: DriveSyncState::Conflict,
            message: None,
        };

        let make_state = |rev: u64, in_flight: bool, op_id: Option<String>| SessionState {
            path: Some(path.clone()),
            lifetime: Lifetime::Editor,
            python: PathBuf::from("python3"),
            revision: rev,
            saved_revision: rev,
            active: None,
            pending: Vec::new(),
            pause: None,
            drafts: Vec::new(),
            editor_count: 2,
            recovery_available: false,
            recovered_drafts: Vec::new(),
            unknown_runs: Vec::new(),
            stdin_prompt: None,
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            backend: Default::default(),
            drive: Some(drive_a.clone()),
            draft_generation: 1,
            kernel_generation: 0,
            drive_sync_in_flight: in_flight,
            drive_sync_operation_id: op_id,
            last_drive_pull_outcome: None,
        };

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            book.test_connected_override = true;
            let mut snap = crate::notebook::tests::many_cells(2);
            snap.id = "sess-queued-idle".into();
            snap.path = Some(path.clone());
            snap.revision = 3;
            snap.saved_revision = 3;
            snap.event = 10;
            snap.drive = Some(drive_a.clone());
            snap.cells[0].source = "x = 0".into();
            book.receive(snap, w, cx);
            book.enter_now("row-0", false, false, w, cx);
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                book.fields["row-0"].input.update(cx, |i, cx| {
                    i.set_value("unsaved_during_pull = 1", w, cx);
                    cx.emit(InputEvent::Change);
                });
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                // === Case A: Queued idle event 11 arrives BEFORE status probe & event 12! ===
                // Desktop at event 10 -> another editor attaches at event 11 (idle Drive state) ->
                // destructive pull starts at event 12 -> request transport drops!
                let confirm1 = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm1), w, cx);
                let sync1 = book.active_drive_sync_id.expect("sync 1");
                let pull1 = book.pending_destructive_pull.clone().expect("pull 1");
                book.finish_drive_sync_reply(
                    true,
                    true,
                    Some("sess-queued-idle"),
                    Some(sync1),
                    Some(pull1.id),
                    &pull1.drafts,
                    Err(anyhow::Error::new(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "transport dropped mid-pull",
                    ))),
                    w,
                    cx,
                );
                let probe_gen_1 = book.resume_generation;

                // Event 11 (`editor_attached`, idle Drive state) arrives BEFORE status probe!
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-queued-idle".into(),
                            sequence: 11,
                        },
                        kind: "editor_attached".into(),
                        actor: None,
                        state: Some(make_state(3, false, None)),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: false,
                        operation_id: None,
                        last_pull_outcome: None,
                    }),
                    w,
                    cx,
                );
                assert!(
                    book.pending_destructive_pull.is_some(),
                    "earlier queued idle event 11 MUST NOT release pending_destructive_pull before status probe"
                );
                assert_eq!(
                    book.active_drive_sync_id,
                    Some(sync1),
                    "earlier queued idle event 11 MUST NOT clear active_drive_sync_id before status probe"
                );
                assert!(book.drive_sync_in_flight());

                // Draft publication & Run MUST stay blocked while pull is active on the server!
                book.test_sent_drafts.clear();
                book.test_submitted_cells.clear();
                book.note_draft_public(w, cx);
                book.run_cell("row-0", w, cx);
                assert!(book.test_sent_drafts.is_empty());
                assert!(book.test_submitted_cells.is_empty());

                // Authoritative status probe confirms pull1 IS active at event 12 -> STILL protected!
                book.finish_resumed_status_reply(
                    "sess-queued-idle",
                    probe_gen_1,
                    crate::notebook::NotebookStatusProbe {
                        id: "sess-queued-idle".into(),
                        path: Some(path.clone()),
                        path_digest: None,
                        event: 12,
                        kernel_generation: 0,
                        drive_state: crate::notebook::DriveSyncServerState {
                            in_flight: true,
                            operation_id: Some(pull1.operation_id.clone()),
                            last_pull_outcome: None,
                        },
                    },
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_some());
                assert_eq!(book.active_drive_sync_id, Some(sync1));

                // Event 12 (`drive_sync_started`) arrives -> STILL protected!
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-queued-idle".into(),
                            sequence: 12,
                        },
                        kind: "drive_sync_started".into(),
                        actor: None,
                        state: Some(make_state(3, true, Some(pull1.operation_id.clone()))),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: true,
                        operation_id: Some(pull1.operation_id.clone()),
                        last_pull_outcome: None,
                    }),
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_some());
                assert_eq!(book.active_drive_sync_id, Some(sync1));

                // Event 13 delivers matching completion (`committed: false, discard_drafts: false`) ->
                // releases BOTH guards and preserves draft!
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-queued-idle".into(),
                            sequence: 13,
                        },
                        kind: "drive_sync_failed".into(),
                        actor: None,
                        state: Some(make_state(3, false, None)),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: false,
                        operation_id: None,
                        last_pull_outcome: Some((pull1.operation_id.clone(), false, false)),
                    }),
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_none());
                assert!(book.active_drive_sync_id.is_none());
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "unsaved_during_pull = 1"
                );

                // === Case B: Status probe confirms pull2 active at event 15 FIRST, THEN queued
                //     idle event 14 arrives AFTER status probe! ===
                let confirm2 = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm2), w, cx);
                let sync2 = book.active_drive_sync_id.expect("sync 2");
                let pull2 = book.pending_destructive_pull.clone().expect("pull 2");
                book.finish_drive_sync_reply(
                    true,
                    true,
                    Some("sess-queued-idle"),
                    Some(sync2),
                    Some(pull2.id),
                    &pull2.drafts,
                    Err(anyhow::Error::new(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "transport reset mid-pull",
                    ))),
                    w,
                    cx,
                );
                let probe_gen_2 = book.resume_generation;

                // Status probe returns FIRST: pull2 IS active at event 15 (desktop still at event 13)!
                book.finish_resumed_status_reply(
                    "sess-queued-idle",
                    probe_gen_2,
                    crate::notebook::NotebookStatusProbe {
                        id: "sess-queued-idle".into(),
                        path: Some(path.clone()),
                        path_digest: None,
                        event: 15,
                        kernel_generation: 0,
                        drive_state: crate::notebook::DriveSyncServerState {
                            in_flight: true,
                            operation_id: Some(pull2.operation_id.clone()),
                            last_pull_outcome: None,
                        },
                    },
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_some());
                assert!(book.server_drive_sync_in_flight);

                // Queued idle event 14 (`editor_attached`, `< status.event = 15`) arrives AFTER status probe!
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-queued-idle".into(),
                            sequence: 14,
                        },
                        kind: "editor_attached".into(),
                        actor: None,
                        state: Some(make_state(3, false, None)),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: false,
                        operation_id: None,
                        last_pull_outcome: None,
                    }),
                    w,
                    cx,
                );
                assert!(
                    book.pending_destructive_pull.is_some(),
                    "earlier queued idle event 14 (< status.event 15) MUST NOT release pending_destructive_pull after status probe"
                );
                assert_eq!(
                    book.active_drive_sync_id,
                    Some(sync2),
                    "earlier queued idle event 14 (< status.event 15) MUST NOT clear active_drive_sync_id"
                );
                assert!(
                    book.server_drive_sync_in_flight,
                    "earlier event < confirmed active event must NOT clobber server_drive_sync_in_flight"
                );
                book.test_sent_drafts.clear();
                book.note_draft_public(w, cx);
                assert!(book.test_sent_drafts.is_empty());

                // Event 15 (`drive_sync_started`) arrives -> STILL protected until completion at 16!
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-queued-idle".into(),
                            sequence: 15,
                        },
                        kind: "drive_sync_started".into(),
                        actor: None,
                        state: Some(make_state(3, true, Some(pull2.operation_id.clone()))),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: true,
                        operation_id: Some(pull2.operation_id.clone()),
                        last_pull_outcome: None,
                    }),
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_some());

                // Event 16 delivers matching completion (`committed: true, discard_drafts: true`) ->
                // releases BOTH guards and discards pre-pull draft!
                book.state.as_mut().unwrap().cells[0].source = "pulled_after_16 = 99".into();
                book.state.as_mut().unwrap().cells[0].revision = 4;
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-queued-idle".into(),
                            sequence: 16,
                        },
                        kind: "drive_synced".into(),
                        actor: None,
                        state: Some(make_state(4, false, None)),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: false,
                        operation_id: None,
                        last_pull_outcome: Some((pull2.operation_id, true, true)),
                    }),
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_none());
                assert!(book.active_drive_sync_id.is_none());
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "pulled_after_16 = 99"
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn direct_drive_pull_reply_requires_explicit_server_confirmation_before_discarding_drafts(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use turbobook::drive::DriveSyncOutcome;

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("confirm-direct.tb");
        std::fs::write(&path, "{}").unwrap();

        let drive_ok = DriveSyncMeta {
            file_id: "file-direct".into(),
            name: "confirm-direct.ipynb".into(),
            web_view_link: None,
            last_synced_at: None,
            remote_modified_time: None,
            head_revision_id: None,
            state: DriveSyncState::Synced,
            message: None,
        };

        for use_committed_with_error in [false, true] {
            let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
                let mut book = Notebook::unconnected(Some(path.clone()), cx);
                book.test_connected_override = true;
                let mut snap = crate::notebook::tests::many_cells(2);
                snap.id = "sess-direct-confirm".into();
                snap.path = Some(path.clone());
                snap.revision = 3;
                snap.saved_revision = 3;
                snap.event = 10;
                snap.drive = Some(drive_ok.clone());
                snap.cells[0].source = "x = 'base'".into();
                book.receive(snap, w, cx);
                book.enter_now("row-0", false, false, w, cx);
                book
            });
            cx.run_until_parked();

            window
                .update(cx, |book, w, cx| {
                    book.fields["row-0"].input.update(cx, |i, cx| {
                        i.set_value("keep_until_confirmed = 1", w, cx);
                        cx.emit(InputEvent::Change);
                    });
                })
                .unwrap();
            cx.run_until_parked();

            let make_reply = |conflict: bool| {
                let outcome = DriveSyncOutcome {
                    action: "pulled".into(),
                    conflict,
                    local_path: path.clone(),
                    drive: drive_ok.clone(),
                    remote: None,
                };
                if use_committed_with_error {
                    Reply::DriveSyncCommittedWithError {
                        outcome,
                        message: "manifest write failed".into(),
                    }
                } else {
                    Reply::DriveSynced(outcome)
                }
            };

            window
                .update(cx, |book, w, cx| {
                    // 1. Direct reply with `last_observed_drive_pull_outcome == None` ->
                    //    MUST retain guard, MUST NOT discard draft, and MUST request Request::Status!
                    let confirm1 = book.capture_drive_pull_confirm().unwrap();
                    book.execute_drive_sync(false, true, true, Some(confirm1), w, cx);
                    let sync1 = book.active_drive_sync_id.expect("sync 1");
                    let pull1 = book.pending_destructive_pull.clone().expect("pull 1");
                    book.state.as_mut().unwrap().cells[0].source = "x = 'pulled_1'".into();
                    book.state.as_mut().unwrap().cells[0].revision = 4;
                    book.test_drive_sync_status_requests = 0;

                    book.finish_drive_sync_reply(
                        true,
                        true,
                        Some("sess-direct-confirm"),
                        Some(sync1),
                        Some(pull1.id),
                        &pull1.drafts,
                        Ok(make_reply(false)),
                        w,
                        cx,
                    );
                    assert!(
                        book.pending_destructive_pull.is_some(),
                        "unconfirmed direct reply (None outcome, cwe={use_committed_with_error}) must retain guard"
                    );
                    assert_eq!(
                        book.fields["row-0"].input.read(cx).value(),
                        "keep_until_confirmed = 1",
                        "unconfirmed direct reply must NOT discard local draft yet"
                    );
                    assert_eq!(
                        book.test_drive_sync_status_requests, 1,
                        "unconfirmed direct reply must immediately probe Request::Status"
                    );

                    // Status confirms `(op_id, committed: true, discard_drafts: false)` ->
                    // releases guard and PRESERVES draft!
                    let probe_gen_1 = book.resume_generation;
                    book.finish_resumed_status_reply(
                        "sess-direct-confirm",
                        probe_gen_1,
                        crate::notebook::NotebookStatusProbe {
                            id: "sess-direct-confirm".into(),
                            path: Some(path.clone()),
                            path_digest: None,
                            event: 10,
                            kernel_generation: 0,
                            drive_state: crate::notebook::DriveSyncServerState {
                                in_flight: false,
                                operation_id: None,
                                last_pull_outcome: Some((pull1.operation_id.clone(), true, false)),
                            },
                        },
                        w,
                        cx,
                    );
                    assert!(book.pending_destructive_pull.is_none());
                    assert_eq!(
                        book.fields["row-0"].input.read(cx).value(),
                        "keep_until_confirmed = 1",
                        "confirmed discard_drafts=false must preserve draft"
                    );

                    // 2. Direct reply while `last_observed_drive_pull_outcome` belongs to ANOTHER
                    //    operation ID -> MUST ALSO treat as Unconfirmed, retain guard, and probe!
                    book.last_observed_drive_pull_outcome =
                        Some(("older-unrelated-op".into(), true, true));
                    let confirm2 = book.capture_drive_pull_confirm().unwrap();
                    book.execute_drive_sync(false, true, true, Some(confirm2), w, cx);
                    let sync2 = book.active_drive_sync_id.expect("sync 2");
                    let pull2 = book.pending_destructive_pull.clone().expect("pull 2");
                    book.state.as_mut().unwrap().cells[0].source = "x = 'pulled_2'".into();
                    book.state.as_mut().unwrap().cells[0].revision = 5;

                    book.finish_drive_sync_reply(
                        true,
                        true,
                        Some("sess-direct-confirm"),
                        Some(sync2),
                        Some(pull2.id),
                        &pull2.drafts,
                        Ok(make_reply(false)),
                        w,
                        cx,
                    );
                    assert!(
                        book.pending_destructive_pull.is_some(),
                        "mismatched operation_id outcome (cwe={use_committed_with_error}) must retain guard"
                    );
                    assert_eq!(
                        book.fields["row-0"].input.read(cx).value(),
                        "keep_until_confirmed = 1"
                    );
                    assert_eq!(book.test_drive_sync_status_requests, 2);

                    // Status confirms `(pull2.operation_id, committed: true, discard_drafts: true)` ->
                    // NOW releases guard and discards draft!
                    let probe_gen_2 = book.resume_generation;
                    book.finish_resumed_status_reply(
                        "sess-direct-confirm",
                        probe_gen_2,
                        crate::notebook::NotebookStatusProbe {
                            id: "sess-direct-confirm".into(),
                            path: Some(path.clone()),
                            path_digest: None,
                            event: 10,
                            kernel_generation: 0,
                            drive_state: crate::notebook::DriveSyncServerState {
                                in_flight: false,
                                operation_id: None,
                                last_pull_outcome: Some((pull2.operation_id.clone(), true, true)),
                            },
                        },
                        w,
                        cx,
                    );
                    assert!(book.pending_destructive_pull.is_none());
                    assert_eq!(book.fields["row-0"].input.read(cx).value(), "x = 'pulled_2'");
                })
                .unwrap();
        }
    }

    #[gpui_kit::test]
    fn queued_reconnect_projection_cannot_release_newer_pull_or_invalidate_status_probe(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use turbobook::drive::DriveSyncOutcome;
        use turbobook::protocol::{
            CellState, Cursor, Lifetime, OutputOwner, OutputRange, Projection, SessionState,
            StreamFrame,
        };

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queued-reconnect-proj.tb");
        std::fs::write(&path, "{}").unwrap();

        let drive_a = DriveSyncMeta {
            file_id: "file-q".into(),
            name: "queued-reconnect.ipynb".into(),
            web_view_link: None,
            last_synced_at: None,
            remote_modified_time: None,
            head_revision_id: None,
            state: DriveSyncState::Conflict,
            message: None,
        };

        let make_proj = |seq: u64, rev: u64, source: &str, in_flight: bool| Projection {
            cursor: Cursor {
                session: "sess-queued-recon".into(),
                sequence: seq,
            },
            state: SessionState {
                path: Some(path.clone()),
                lifetime: Lifetime::Editor,
                python: PathBuf::from("python3"),
                revision: rev,
                saved_revision: rev,
                active: None,
                pending: Vec::new(),
                pause: None,
                drafts: Vec::new(),
                editor_count: 1,
                recovery_available: false,
                recovered_drafts: Vec::new(),
                unknown_runs: Vec::new(),
                stdin_prompt: None,
                kernel_pid: None,
                kernel_rss_bytes: None,
                python_version: None,
                vars_generation: 0,
                backend: Default::default(),
                drive: Some(drive_a.clone()),
                draft_generation: 1,
                kernel_generation: 0,
                drive_sync_in_flight: in_flight,
                drive_sync_operation_id: None,
                last_drive_pull_outcome: None,
            },
            cells: vec![CellState {
                id: "row-0".into(),
                kind: turbobook::protocol::CellKind::Code,
                source: source.into(),
                revision: rev,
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
                outputs: OutputRange {
                    owner: OutputOwner::Cell {
                        id: "row-0".into(),
                        generation: 1,
                    },
                    count: 0,
                },
            }],
            runs: Vec::new(),
        };

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            book.test_connected_override = true;
            let mut snap = crate::notebook::tests::many_cells(1);
            snap.id = "sess-queued-recon".into();
            snap.path = Some(path.clone());
            snap.revision = 3;
            snap.saved_revision = 3;
            snap.event = 10;
            snap.drive = Some(drive_a.clone());
            snap.cells[0].source = "x = 0".into();
            book.receive(snap, w, cx);
            book.enter_now("row-0", false, false, w, cx);
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                book.fields["row-0"].input.update(cx, |i, cx| {
                    i.set_value("draft_under_pull = 1", w, cx);
                    cx.emit(InputEvent::Change);
                });
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                // === Case A: Reconnect Projection queued BEFORE pull's transport failure ===
                let stale_epoch = crate::connection::next_subscription_epoch();
                let queued_recon_frame = crate::connection::ReceivedFrame::reconnected_at_epoch(
                    StreamFrame::Projection(Box::new(make_proj(11, 3, "x = 0", false))),
                    stale_epoch,
                );

                let confirm1 = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm1), w, cx);
                let sync1 = book.active_drive_sync_id.expect("sync 1");
                let pull1 = book.pending_destructive_pull.clone().expect("pull 1");
                book.finish_drive_sync_reply(
                    true,
                    true,
                    Some("sess-queued-recon"),
                    Some(sync1),
                    Some(pull1.id),
                    &pull1.drafts,
                    Err(anyhow::Error::new(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "transport dropped mid-pull",
                    ))),
                    w,
                    cx,
                );
                let probe_gen_1 = book.resume_generation;

                // Queued reconnect Projection arrives AFTER transport failure!
                book.stream_frame(Ok(queued_recon_frame), w, cx);
                assert!(
                    book.pending_destructive_pull.is_some(),
                    "earlier queued reconnect Projection MUST NOT release newer transport-lost pull"
                );
                assert_eq!(
                    book.active_drive_sync_id,
                    Some(sync1),
                    "earlier queued reconnect Projection MUST NOT clear active_drive_sync_id"
                );
                assert_eq!(
                    book.resume_generation, probe_gen_1,
                    "earlier queued reconnect Projection MUST NOT bump resume_generation and invalidate the pull's status probe"
                );

                // The pull's actual post-failure Request::Status reply (carrying probe_gen_1!)
                // MUST STILL be accepted and reconcile cleanly!
                book.finish_resumed_status_reply(
                    "sess-queued-recon",
                    probe_gen_1,
                    crate::notebook::NotebookStatusProbe {
                        id: "sess-queued-recon".into(),
                        path: Some(path.clone()),
                        path_digest: None,
                        event: 11,
                        kernel_generation: 0,
                        drive_state: crate::notebook::DriveSyncServerState {
                            in_flight: false,
                            operation_id: None,
                            last_pull_outcome: Some((pull1.operation_id.clone(), false, false)),
                        },
                    },
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_none());
                assert!(book.active_drive_sync_id.is_none());
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "draft_under_pull = 1"
                );

                // === Case B: Reconnect Projection queued BEFORE pull initiation for unconfirmed direct reply ===
                let stale_epoch_b = crate::connection::next_subscription_epoch();
                let queued_recon_b = crate::connection::ReceivedFrame::reconnected_at_epoch(
                    StreamFrame::Projection(Box::new(make_proj(12, 3, "x = 0", false))),
                    stale_epoch_b,
                );

                let confirm2 = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm2), w, cx);
                let sync2 = book.active_drive_sync_id.expect("sync 2");
                let pull2 = book.pending_destructive_pull.clone().expect("pull 2");
                book.finish_drive_sync_reply(
                    true,
                    true,
                    Some("sess-queued-recon"),
                    Some(sync2),
                    Some(pull2.id),
                    &pull2.drafts,
                    Ok(Reply::DriveSynced(DriveSyncOutcome {
                        action: "pulled".into(),
                        conflict: false,
                        local_path: path.clone(),
                        drive: drive_a.clone(),
                        remote: None,
                    })),
                    w,
                    cx,
                );
                let probe_gen_2 = book.resume_generation;
                assert!(book.pending_destructive_pull.is_some());

                book.stream_frame(Ok(queued_recon_b), w, cx);
                assert!(
                    book.pending_destructive_pull.is_some(),
                    "pre-initiation queued reconnect Projection must NOT release unconfirmed direct pull"
                );
                assert_eq!(
                    book.resume_generation, probe_gen_2,
                    "pre-initiation queued reconnect Projection must NOT invalidate unconfirmed direct pull's status probe"
                );

                // === Case C: Fresh reconnect started STRICTLY AFTER pull failure DOES release ===
                let fresh_recon = crate::connection::ReceivedFrame::reconnected(
                    StreamFrame::Projection(Box::new(make_proj(13, 3, "x = 0", false))),
                );
                book.stream_frame(Ok(fresh_recon), w, cx);
                assert!(
                    book.pending_destructive_pull.is_none(),
                    "fresh post-failure reconnect Projection must release unresolved pull cleanly"
                );
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "draft_under_pull = 1",
                    "idle fresh reconnect without matching commit must preserve draft"
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn competing_editor_sync_finish_and_manual_reconnect_probe_status_and_unblock_run_and_save(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use turbobook::protocol::{Cursor, Lifetime, SessionChange, SessionState};

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("competing-and-manual.tb");
        std::fs::write(&path, "{}").unwrap();

        let drive_a = DriveSyncMeta {
            file_id: "file-comp".into(),
            name: "competing.ipynb".into(),
            web_view_link: None,
            last_synced_at: None,
            remote_modified_time: None,
            head_revision_id: None,
            state: DriveSyncState::Conflict,
            message: None,
        };

        let make_state = |in_flight: bool, op_id: Option<String>| SessionState {
            path: Some(path.clone()),
            lifetime: Lifetime::Editor,
            python: PathBuf::from("python3"),
            revision: 3,
            saved_revision: 3,
            active: None,
            pending: Vec::new(),
            pause: None,
            drafts: Vec::new(),
            editor_count: 2,
            recovery_available: false,
            recovered_drafts: Vec::new(),
            unknown_runs: Vec::new(),
            stdin_prompt: None,
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            backend: Default::default(),
            drive: Some(drive_a.clone()),
            draft_generation: 1,
            kernel_generation: 0,
            drive_sync_in_flight: in_flight,
            drive_sync_operation_id: op_id,
            last_drive_pull_outcome: None,
        };

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            book.test_connected_override = true;
            let mut snap = crate::notebook::tests::many_cells(1);
            snap.id = "sess-competing".into();
            snap.path = Some(path.clone());
            snap.revision = 3;
            snap.saved_revision = 3;
            snap.event = 10;
            snap.drive = Some(drive_a.clone());
            snap.cells[0].source = "x = 0".into();
            book.receive(snap, w, cx);
            book.enter_now("row-0", false, false, w, cx);
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                book.fields["row-0"].input.update(cx, |i, cx| {
                    i.set_value("my_local_edit = 42", w, cx);
                    cx.emit(InputEvent::Change);
                });
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                // === Case A: Editor B is syncing; Editor A's pull refusal reply is lost ===
                let confirm1 = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm1), w, cx);
                let sync1 = book.active_drive_sync_id.expect("sync 1");
                let pull1 = book.pending_destructive_pull.clone().expect("pull 1");
                book.test_drive_sync_status_requests = 0;

                book.finish_drive_sync_reply(
                    true,
                    true,
                    Some("sess-competing"),
                    Some(sync1),
                    Some(pull1.id),
                    &pull1.drafts,
                    Err(anyhow::Error::new(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "refusal reply lost while B was syncing",
                    ))),
                    w,
                    cx,
                );
                assert_eq!(book.test_drive_sync_status_requests, 1);
                let probe_gen_1 = book.resume_generation;

                // Status probe #1 observes competing editor B (`op-editor-B`) active!
                book.finish_resumed_status_reply(
                    "sess-competing",
                    probe_gen_1,
                    crate::notebook::NotebookStatusProbe {
                        id: "sess-competing".into(),
                        path: Some(path.clone()),
                        path_digest: None,
                        event: 10,
                        kernel_generation: 0,
                        drive_state: crate::notebook::DriveSyncServerState {
                            in_flight: true,
                            operation_id: Some("op-editor-B".into()),
                            last_pull_outcome: None,
                        },
                    },
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_some());
                assert!(
                    book.pending_destructive_pull
                        .as_ref()
                        .unwrap()
                        .observed_competing_sync
                );

                // Competing editor B finishes -> idle StreamEvent arrives without matching op-A!
                // MUST schedule EXACTLY ONE deduplicated follow-up compact Request::Status probe!
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-competing".into(),
                            sequence: 11,
                        },
                        kind: "drive_synced".into(),
                        actor: None,
                        state: Some(make_state(false, None)),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: false,
                        operation_id: None,
                        last_pull_outcome: Some(("op-editor-B".into(), true, true)),
                    }),
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_some());
                assert_eq!(
                    book.test_drive_sync_status_requests, 2,
                    "finishing competing editor sync must trigger a follow-up Request::Status probe"
                );
                let probe_gen_2 = book.resume_generation;

                // Second idle StreamEvent while probe #2 is in flight must NOT spam another probe!
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-competing".into(),
                            sequence: 12,
                        },
                        kind: "editor_attached".into(),
                        actor: None,
                        state: Some(make_state(false, None)),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: false,
                        operation_id: None,
                        last_pull_outcome: Some(("op-editor-B".into(), true, true)),
                    }),
                    w,
                    cx,
                );
                assert_eq!(
                    book.test_drive_sync_status_requests, 2,
                    "follow-up status probe must be deduplicated across subsequent idle events"
                );

                // Post-completion authoritative status confirms !in_flight & no matching completion
                // for op-A -> releases pending WITHOUT discarding drafts, unblocking Run & Save!
                book.finish_resumed_status_reply(
                    "sess-competing",
                    probe_gen_2,
                    crate::notebook::NotebookStatusProbe {
                        id: "sess-competing".into(),
                        path: Some(path.clone()),
                        path_digest: None,
                        event: 12,
                        kernel_generation: 0,
                        drive_state: crate::notebook::DriveSyncServerState {
                            in_flight: false,
                            operation_id: None,
                            last_pull_outcome: Some(("op-editor-B".into(), true, true)),
                        },
                    },
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_none());
                assert!(book.active_drive_sync_id.is_none());
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "my_local_edit = 42",
                    "unblocked pull after competing sync must preserve local drafts"
                );

                // Run and Save are immediately unblocked!
                book.test_submitted_cells.clear();
                book.run_cell("row-0", w, cx);
                assert_eq!(
                    book.test_submitted_cells.len(),
                    1,
                    "Run must be unblocked after competing sync status probe releases guard"
                );

                // === Case B: Manual reconnect retaining unresolved pull that never reached server ===
                let confirm2 = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm2), w, cx);
                book.disconnect_session();
                assert!(
                    book.pending_destructive_pull
                        .as_ref()
                        .is_some_and(|p| p.disconnected)
                );
                let probes_before_manual = book.test_drive_sync_status_requests;

                // Simulate manual reconnect completing for the same session!
                book.on_manual_reconnect_connected("sess-competing", w, cx);
                assert_eq!(
                    book.test_drive_sync_status_requests,
                    probes_before_manual + 1,
                    "manual reconnect retaining an unresolved pull must schedule a compact Request::Status probe"
                );
                let probe_gen_manual = book.resume_generation;

                // Authoritative status confirms idle with no matching op -> releases guard & preserves draft!
                book.finish_resumed_status_reply(
                    "sess-competing",
                    probe_gen_manual,
                    crate::notebook::NotebookStatusProbe {
                        id: "sess-competing".into(),
                        path: Some(path.clone()),
                        path_digest: None,
                        event: 12,
                        kernel_generation: 0,
                        drive_state: crate::notebook::DriveSyncServerState {
                            in_flight: false,
                            operation_id: None,
                            last_pull_outcome: None,
                        },
                    },
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_none());
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "my_local_edit = 42"
                );
                book.test_submitted_cells.clear();
                book.save(false, false, w, cx);
                assert_eq!(
                    book.test_submitted_cells.len(),
                    1,
                    "Save must be unblocked after manual reconnect status probe releases guard"
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn reconcile_drive_sync_matches_compact_status_path_digest_for_local_and_remote_paths(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let real_path = dir.path().join("real.tb");
        let symlink_path = dir.path().join("alias.tb");
        let other_path = dir.path().join("other.tb");
        std::fs::write(&real_path, "{}").unwrap();
        std::fs::write(&other_path, "{}").unwrap();
        std::os::unix::fs::symlink(&real_path, &symlink_path).unwrap();
        let canonical_real = real_path.canonicalize().unwrap();

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(symlink_path.clone()), cx);
            book.test_connected_override = true;
            let mut snap = crate::notebook::tests::many_cells(1);
            snap.id = "sess-digest".into();
            snap.path = Some(symlink_path.clone());
            snap.event = 5;
            snap.cells[0].source = "x = 0".into();
            book.receive(snap, w, cx);
            book.enter_now("row-0", false, false, w, cx);
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                book.fields["row-0"].input.update(cx, |i, cx| {
                    i.set_value("local_draft = 99", w, cx);
                    cx.emit(InputEvent::Change);
                });
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                // 1. Local symlink path matches `path: None, path_digest: Some(digest(canonical))`!
                let (pull_id, _) = book
                    .begin_pending_destructive_drive_pull_with_operation_id(
                        "op-digest-local".into(),
                        cx,
                    )
                    .expect("start pull");
                book.mark_pending_destructive_drive_pull_disconnected(Some(pull_id));
                let probe_gen = book.resume_generation;

                // While in_flight == true with matching canonical path_digest -> retains guard!
                book.finish_resumed_status_reply(
                    "sess-digest",
                    probe_gen,
                    crate::notebook::NotebookStatusProbe {
                        id: "sess-digest".into(),
                        path: None,
                        path_digest: Some(crate::notebook::notebook_path_digest(&canonical_real)),
                        event: 5,
                        kernel_generation: 0,
                        drive_state: crate::notebook::DriveSyncServerState {
                            in_flight: true,
                            operation_id: Some("op-digest-local".into()),
                            last_pull_outcome: None,
                        },
                    },
                    w,
                    cx,
                );
                assert!(
                    book.pending_destructive_pull.is_some(),
                    "matching canonical path_digest must retain in-flight pull guard"
                );

                // Completion with matching canonical path_digest -> discards draft and releases!
                book.state.as_mut().unwrap().cells[0].source = "x = 'from_drive'".into();
                book.state.as_mut().unwrap().cells[0].revision = 2;
                book.finish_resumed_status_reply(
                    "sess-digest",
                    probe_gen,
                    crate::notebook::NotebookStatusProbe {
                        id: "sess-digest".into(),
                        path: None,
                        path_digest: Some(crate::notebook::notebook_path_digest(&canonical_real)),
                        event: 5,
                        kernel_generation: 0,
                        drive_state: crate::notebook::DriveSyncServerState {
                            in_flight: false,
                            operation_id: None,
                            last_pull_outcome: Some(("op-digest-local".into(), true, true)),
                        },
                    },
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_none());
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "x = 'from_drive'"
                );

                // 2. Remote session uses `pending.server_path` digest without local canonicalize!
                book.fields["row-0"].input.update(cx, |i, cx| {
                    i.set_value("remote_draft = 7", w, cx);
                    cx.emit(InputEvent::Change);
                });
                let remote_server_path = PathBuf::from("/srv/gpu/work/exp.tb");
                book.remote = Some(crate::workspace_state::RemoteTab {
                    connection: turbobook::hosting::SshConnection {
                        destination: "gpu.example".into(),
                        executable: PathBuf::from("turbobook"),
                    },
                    session: Some("sess-digest".into()),
                });
                book.state.as_mut().unwrap().path = Some(remote_server_path.clone());
                let (pull_remote, _) = book
                    .begin_pending_destructive_drive_pull_with_operation_id(
                        "op-digest-remote".into(),
                        cx,
                    )
                    .expect("start remote pull");
                assert_eq!(
                    book.pending_destructive_pull
                        .as_ref()
                        .unwrap()
                        .server_path
                        .as_deref(),
                    Some(remote_server_path.as_path())
                );
                book.mark_pending_destructive_drive_pull_disconnected(Some(pull_remote));

                // Matching remote `server_path` digest retains in-flight pull guard!
                book.finish_resumed_status_reply(
                    "sess-digest",
                    probe_gen,
                    crate::notebook::NotebookStatusProbe {
                        id: "sess-digest".into(),
                        path: None,
                        path_digest: Some(crate::notebook::notebook_path_digest(
                            &remote_server_path,
                        )),
                        event: 5,
                        kernel_generation: 0,
                        drive_state: crate::notebook::DriveSyncServerState {
                            in_flight: true,
                            operation_id: Some("op-digest-remote".into()),
                            last_pull_outcome: None,
                        },
                    },
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_some());

                // Mismatched `path_digest` (session switched notebook path!) clears guard WITHOUT
                // discarding local draft!
                book.finish_resumed_status_reply(
                    "sess-digest",
                    probe_gen,
                    crate::notebook::NotebookStatusProbe {
                        id: "sess-digest".into(),
                        path: None,
                        path_digest: Some(crate::notebook::notebook_path_digest(&other_path)),
                        event: 5,
                        kernel_generation: 0,
                        drive_state: crate::notebook::DriveSyncServerState {
                            in_flight: true,
                            operation_id: Some("op-digest-remote".into()),
                            last_pull_outcome: Some(("op-digest-remote".into(), true, true)),
                        },
                    },
                    w,
                    cx,
                );
                assert!(
                    book.pending_destructive_pull.is_none(),
                    "mismatched path_digest must release guard"
                );
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "remote_draft = 7",
                    "mismatched path_digest must NOT discard draft"
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn deferred_drive_status_from_pull_a_never_releases_later_disconnected_pull_b(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use turbobook::protocol::{
            CellState, Cursor, Lifetime, OutputOwner, OutputRange, Projection, SessionChange,
            SessionState,
        };

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deferred-pull.tb");
        std::fs::write(&path, "{}").unwrap();
        let drive = DriveSyncMeta {
            file_id: "file-f1".into(),
            name: "deferred-pull.tb".into(),
            web_view_link: None,
            state: DriveSyncState::Dirty,
            last_synced_at: None,
            remote_modified_time: None,
            head_revision_id: None,
            message: None,
        };

        let make_state = |in_flight: bool, op_id: Option<String>| SessionState {
            path: Some(path.clone()),
            lifetime: Lifetime::Editor,
            python: PathBuf::from("python3"),
            revision: 3,
            saved_revision: 3,
            active: None,
            pending: Vec::new(),
            pause: None,
            drafts: Vec::new(),
            editor_count: 1,
            recovery_available: false,
            recovered_drafts: Vec::new(),
            unknown_runs: Vec::new(),
            stdin_prompt: None,
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            backend: Default::default(),
            drive: Some(drive.clone()),
            draft_generation: 1,
            kernel_generation: 0,
            drive_sync_in_flight: in_flight,
            drive_sync_operation_id: op_id,
            last_drive_pull_outcome: None,
        };

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            book.test_connected_override = true;
            let mut snap = crate::notebook::tests::many_cells(1);
            snap.id = "sess-f1".into();
            snap.path = Some(path.clone());
            snap.revision = 3;
            snap.saved_revision = 3;
            snap.event = 10;
            snap.drive = Some(drive.clone());
            snap.cells[0].source = "x = 0".into();
            book.receive(snap, w, cx);
            book.enter_now("row-0", false, false, w, cx);
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                book.fields["row-0"].input.update(cx, |i, cx| {
                    i.set_value("unsaved_draft = 99", w, cx);
                    cx.emit(InputEvent::Change);
                });
            })
            .unwrap();
        cx.run_until_parked();

        // === Part A: Incremental event 12 path (exact 5-step A -> B sequence) ===
        window
            .update(cx, |book, w, cx| {
                // Step 1: Pull A starts at event 10 and loses its reply!
                let confirm_a = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm_a), w, cx);
                let sync_a = book.active_drive_sync_id.expect("sync A");
                let pull_a = book.pending_destructive_pull.clone().expect("pull A");
                book.finish_drive_sync_reply(
                    true,
                    true,
                    Some("sess-f1"),
                    Some(sync_a),
                    Some(pull_a.id),
                    &pull_a.drafts,
                    Err(anyhow::Error::new(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "pull A reply lost at ev 10",
                    ))),
                    w,
                    cx,
                );
                let probe_gen_a = book.resume_generation;

                // Step 2: Deferred idle status for event 12 arrives for Pull A!
                book.finish_resumed_status_reply(
                    "sess-f1",
                    probe_gen_a,
                    crate::notebook::NotebookStatusProbe {
                        id: "sess-f1".into(),
                        path: Some(path.clone()),
                        path_digest: None,
                        event: 12,
                        kernel_generation: 0,
                        drive_state: crate::notebook::DriveSyncServerState {
                            in_flight: false,
                            operation_id: None,
                            last_pull_outcome: None,
                        },
                    },
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_some());

                // Step 3: Event 11 arrives confirming Pull A failed -> releases Pull A!
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-f1".into(),
                            sequence: 11,
                        },
                        kind: "drive_sync_failed".into(),
                        actor: None,
                        state: Some(make_state(false, None)),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: false,
                        operation_id: None,
                        last_pull_outcome: Some((pull_a.operation_id.clone(), false, false)),
                    }),
                    w,
                    cx,
                );
                assert!(
                    book.pending_destructive_pull.is_none(),
                    "event 11 confirming Pull A failed must release Pull A"
                );

                // Step 4: Pull B starts at event 11 and loses its reply BEFORE event 12!
                let confirm_b = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm_b), w, cx);
                let sync_b = book.active_drive_sync_id.expect("sync B");
                let pull_b = book.pending_destructive_pull.clone().expect("pull B");
                assert_ne!(pull_a.operation_id, pull_b.operation_id);
                // Mark Pull B disconnected directly (even BEFORE a new status probe bumps
                // resume_generation, verifying operation_id + recovery_epoch binding alone!).
                book.mark_drive_sync_transport_lost(Some(sync_b));
                book.mark_pending_destructive_drive_pull_disconnected(Some(pull_b.id));

                // Step 5: Event 12 arrives on the stream (non-authoritative idle StreamEvent)!
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-f1".into(),
                            sequence: 12,
                        },
                        kind: "editor_attached".into(),
                        actor: None,
                        state: Some(make_state(false, None)),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState::from_in_flight(false)),
                    w,
                    cx,
                );
                assert!(
                    book.pending_destructive_pull
                        .as_ref()
                        .is_some_and(|p| p.operation_id == pull_b.operation_id),
                    "Pull A's deferred idle status at ev 12 MUST NOT prematurely release Pull B!"
                );
                assert!(
                    book.active_drive_sync_transport_lost,
                    "Pull B's transport-lost Drive sync guard must stay active"
                );

                // Cleanly resolve Pull B via Pull B's own authoritative status probe!
                book.request_drive_sync_status_snapshot(Some("sess-f1"), w, cx);
                let probe_gen_b = book.resume_generation;
                book.finish_resumed_status_reply(
                    "sess-f1",
                    probe_gen_b,
                    crate::notebook::NotebookStatusProbe {
                        id: "sess-f1".into(),
                        path: Some(path.clone()),
                        path_digest: None,
                        event: 12,
                        kernel_generation: 0,
                        drive_state: crate::notebook::DriveSyncServerState {
                            in_flight: false,
                            operation_id: None,
                            last_pull_outcome: None,
                        },
                    },
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_none());

                // === Part B: Complete Projection at event 14 while Pull C's deferred status
                //     is superseded by Pull D (even while a widget replay stays active!) ===
                // Start a resumed widget replay so `pending_resumed_widget_replay` stays alive
                // across Pull C release -> Pull D start!
                book.stream_frame(
                    Ok(crate::connection::ReceivedFrame::new(
                        turbobook::protocol::StreamFrame::Resumed(Cursor {
                            session: "sess-f1".into(),
                            sequence: 12,
                        }),
                    )),
                    w,
                    cx,
                );
                let confirm_c = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm_c), w, cx);
                let sync_c = book.active_drive_sync_id.expect("sync C");
                let pull_c = book.pending_destructive_pull.clone().expect("pull C");
                book.finish_drive_sync_reply(
                    true,
                    true,
                    Some("sess-f1"),
                    Some(sync_c),
                    Some(pull_c.id),
                    &pull_c.drafts,
                    Err(anyhow::Error::new(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "pull C reply lost",
                    ))),
                    w,
                    cx,
                );
                let probe_gen_c = book.resume_generation;
                book.finish_resumed_status_reply(
                    "sess-f1",
                    probe_gen_c,
                    crate::notebook::NotebookStatusProbe {
                        id: "sess-f1".into(),
                        path: Some(path.clone()),
                        path_digest: None,
                        event: 14,
                        kernel_generation: 0,
                        drive_state: crate::notebook::DriveSyncServerState::from_in_flight(false),
                    },
                    w,
                    cx,
                );
                // Event 13 releases Pull C.
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-f1".into(),
                            sequence: 13,
                        },
                        kind: "drive_sync_failed".into(),
                        actor: None,
                        state: Some(make_state(false, None)),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: false,
                        operation_id: None,
                        last_pull_outcome: Some((pull_c.operation_id.clone(), false, false)),
                    }),
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_none());

                // Pull D starts at event 13 and loses reply before Projection(14)!
                let confirm_d = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm_d), w, cx);
                let sync_d = book.active_drive_sync_id.expect("sync D");
                let pull_d = book.pending_destructive_pull.clone().expect("pull D");
                book.mark_drive_sync_transport_lost(Some(sync_d));
                book.mark_pending_destructive_drive_pull_disconnected(Some(pull_d.id));

                // Complete non-reconnected Projection at event 14 arrives!
                book.apply_projection_with_state_flags(
                    Projection {
                        cursor: Cursor {
                            session: "sess-f1".into(),
                            sequence: 14,
                        },
                        state: make_state(false, None),
                        cells: vec![CellState {
                            id: "row-0".into(),
                            kind: turbobook::protocol::CellKind::Code,
                            source: "x = 0".into(),
                            revision: 1,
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
                            outputs: OutputRange {
                                owner: OutputOwner::Cell {
                                    id: "row-0".into(),
                                    generation: 1,
                                },
                                count: 0,
                            },
                        }],
                        runs: Vec::new(),
                    },
                    0,
                    crate::notebook::DriveSyncServerState::from_in_flight(false),
                    false,
                    w,
                    cx,
                );
                assert!(
                    book.pending_destructive_pull
                        .as_ref()
                        .is_some_and(|p| p.operation_id == pull_d.operation_id),
                    "Pull C's deferred idle status MUST NOT promote event-14 Projection to release Pull D!"
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn competing_drive_sync_missing_operation_id_and_pre_failure_delayed_busy_status_unblock_cleanly(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use turbobook::protocol::{Cursor, Lifetime, SessionChange, SessionState};

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("competing-f2.tb");
        std::fs::write(&path, "{}").unwrap();
        let drive = DriveSyncMeta {
            file_id: "file-f2".into(),
            name: "competing-f2.tb".into(),
            web_view_link: None,
            state: DriveSyncState::Dirty,
            last_synced_at: None,
            remote_modified_time: None,
            head_revision_id: None,
            message: None,
        };

        let make_state = |in_flight: bool, op_id: Option<String>| SessionState {
            path: Some(path.clone()),
            lifetime: Lifetime::Editor,
            python: PathBuf::from("python3"),
            revision: 3,
            saved_revision: 3,
            active: None,
            pending: Vec::new(),
            pause: None,
            drafts: Vec::new(),
            editor_count: 2,
            recovery_available: false,
            recovered_drafts: Vec::new(),
            unknown_runs: Vec::new(),
            stdin_prompt: None,
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            backend: Default::default(),
            drive: Some(drive.clone()),
            draft_generation: 1,
            kernel_generation: 0,
            drive_sync_in_flight: in_flight,
            drive_sync_operation_id: op_id,
            last_drive_pull_outcome: None,
        };

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            book.test_connected_override = true;
            let mut snap = crate::notebook::tests::many_cells(1);
            snap.id = "sess-f2".into();
            snap.path = Some(path.clone());
            snap.revision = 3;
            snap.saved_revision = 3;
            snap.event = 10;
            snap.drive = Some(drive.clone());
            snap.cells[0].source = "x = 0".into();
            book.receive(snap, w, cx);
            book.enter_now("row-0", false, false, w, cx);
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                book.fields["row-0"].input.update(cx, |i, cx| {
                    i.set_value("draft_f2 = 77", w, cx);
                    cx.emit(InputEvent::Change);
                });
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                // === Sequence (a): Competing CLI op with `operation_id: None` failing without
                //     changing the Drive link ===
                let confirm_a = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm_a), w, cx);
                let sync_a = book.active_drive_sync_id.expect("sync a");
                let pull_a = book.pending_destructive_pull.clone().expect("pull a");
                book.test_drive_sync_status_requests = 0;

                book.finish_drive_sync_reply(
                    true,
                    true,
                    Some("sess-f2"),
                    Some(sync_a),
                    Some(pull_a.id),
                    &pull_a.drafts,
                    Err(anyhow::Error::new(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "reply lost while CLI op with operation_id: None was running",
                    ))),
                    w,
                    cx,
                );
                assert_eq!(book.test_drive_sync_status_requests, 1);
                let probe_gen_1 = book.resume_generation;

                // Status probe #1 observes `in_flight: true, operation_id: None` (unidentified CLI op)!
                book.finish_resumed_status_reply(
                    "sess-f2",
                    probe_gen_1,
                    crate::notebook::NotebookStatusProbe {
                        id: "sess-f2".into(),
                        path: Some(path.clone()),
                        path_digest: None,
                        event: 10,
                        kernel_generation: 0,
                        drive_state: crate::notebook::DriveSyncServerState {
                            in_flight: true,
                            operation_id: None,
                            last_pull_outcome: None,
                        },
                    },
                    w,
                    cx,
                );
                let pending_a = book.pending_destructive_pull.as_ref().unwrap();
                assert_eq!(
                    pending_a.confirmed_started_at_event, None,
                    "operation_id: None MUST NEVER confirm our own pull started"
                );
                assert!(
                    pending_a.observed_competing_sync,
                    "operation_id: None in-flight op MUST be recorded as competing/ambiguous"
                );

                // Competing CLI op fails without changing Drive link -> idle StreamEvent at ev 11!
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-f2".into(),
                            sequence: 11,
                        },
                        kind: "drive_sync_failed".into(),
                        actor: None,
                        state: Some(make_state(false, None)),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: false,
                        operation_id: None,
                        last_pull_outcome: None,
                    }),
                    w,
                    cx,
                );
                assert_eq!(
                    book.test_drive_sync_status_requests, 2,
                    "failing unidentified competing op must schedule follow-up Request::Status probe"
                );
                let probe_gen_2 = book.resume_generation;

                // Follow-up status confirms idle -> releases guard without discarding drafts!
                book.finish_resumed_status_reply(
                    "sess-f2",
                    probe_gen_2,
                    crate::notebook::NotebookStatusProbe {
                        id: "sess-f2".into(),
                        path: Some(path.clone()),
                        path_digest: None,
                        event: 11,
                        kernel_generation: 0,
                        drive_state: crate::notebook::DriveSyncServerState::from_in_flight(false),
                    },
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_none());
                assert!(book.active_drive_sync_id.is_none());
                assert_eq!(book.fields["row-0"].input.read(cx).value(), "draft_f2 = 77");
                book.test_submitted_cells.clear();
                book.run_cell("row-0", w, cx);
                assert_eq!(book.test_submitted_cells.len(), 1);
                book.test_submitted_cells.clear();
                book.save(false, false, w, cx);
                assert_eq!(book.test_submitted_cells.len(), 1);

                // === Sequence (b): Competing op starts BEFORE transport failure, fails BEFORE
                //     delayed busy status reply arrives for an earlier event ===
                let confirm_b = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm_b), w, cx);
                let sync_b = book.active_drive_sync_id.expect("sync b");
                let pull_b = book.pending_destructive_pull.clone().expect("pull b");
                assert!(!pull_b.disconnected);

                // Competing op (`op-competing-pre`) busy event arrives BEFORE transport failure!
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-f2".into(),
                            sequence: 12,
                        },
                        kind: "drive_sync_started".into(),
                        actor: None,
                        state: Some(make_state(true, Some("op-competing-pre".into()))),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: true,
                        operation_id: Some("op-competing-pre".into()),
                        last_pull_outcome: None,
                    }),
                    w,
                    cx,
                );
                assert!(
                    book.pending_destructive_pull
                        .as_ref()
                        .unwrap()
                        .observed_competing_sync,
                    "competing op MUST be recorded even BEFORE transport failure is detected"
                );

                // Now transport failure is detected -> schedules probe #1!
                book.test_drive_sync_status_requests = 0;
                book.finish_drive_sync_reply(
                    true,
                    true,
                    Some("sess-f2"),
                    Some(sync_b),
                    Some(pull_b.id),
                    &pull_b.drafts,
                    Err(anyhow::Error::new(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "transport failed after pre-failure competing op started",
                    ))),
                    w,
                    cx,
                );
                assert_eq!(book.test_drive_sync_status_requests, 1);
                let probe_gen_b1 = book.resume_generation;

                // Competing op fails at event 13 BEFORE probe #1's delayed busy reply arrives!
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-f2".into(),
                            sequence: 13,
                        },
                        kind: "drive_sync_failed".into(),
                        actor: None,
                        state: Some(make_state(false, None)),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState::from_in_flight(false)),
                    w,
                    cx,
                );
                // Probe #1 is still in flight -> must NOT spam a duplicate probe yet!
                assert_eq!(book.test_drive_sync_status_requests, 1);

                // Now delayed busy status reply from probe #1 arrives for older event 12 (< 13)!
                book.finish_resumed_status_reply(
                    "sess-f2",
                    probe_gen_b1,
                    crate::notebook::NotebookStatusProbe {
                        id: "sess-f2".into(),
                        path: Some(path.clone()),
                        path_digest: None,
                        event: 12,
                        kernel_generation: 0,
                        drive_state: crate::notebook::DriveSyncServerState {
                            in_flight: true,
                            operation_id: Some("op-competing-pre".into()),
                            last_pull_outcome: None,
                        },
                    },
                    w,
                    cx,
                );
                // MUST schedule ONE deduplicated current Request::Status probe instead of ignoring!
                assert_eq!(
                    book.test_drive_sync_status_requests, 2,
                    "delayed busy status reply after newer idle event must schedule ONE current status probe"
                );
                let probe_gen_b2 = book.resume_generation;

                // Current status probe #2 returns idle at event 13 -> releases cleanly!
                book.finish_resumed_status_reply(
                    "sess-f2",
                    probe_gen_b2,
                    crate::notebook::NotebookStatusProbe {
                        id: "sess-f2".into(),
                        path: Some(path.clone()),
                        path_digest: None,
                        event: 13,
                        kernel_generation: 0,
                        drive_state: crate::notebook::DriveSyncServerState::from_in_flight(false),
                    },
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_none());
                assert!(book.active_drive_sync_id.is_none());
                assert_eq!(book.fields["row-0"].input.read(cx).value(), "draft_f2 = 77");
                book.test_submitted_cells.clear();
                book.run_cell("row-0", w, cx);
                assert_eq!(book.test_submitted_cells.len(), 1);
                book.test_submitted_cells.clear();
                book.save(false, false, w, cx);
                assert_eq!(book.test_submitted_cells.len(), 1);

                // === Sequence (c): Normal competing op finish (explicit ID observed after
                //     transport failure -> finishes cleanly -> follow-up status probe unblocks) ===
                let confirm_c = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm_c), w, cx);
                let sync_c = book.active_drive_sync_id.expect("sync c");
                let pull_c = book.pending_destructive_pull.clone().expect("pull c");
                book.test_drive_sync_status_requests = 0;

                book.finish_drive_sync_reply(
                    true,
                    true,
                    Some("sess-f2"),
                    Some(sync_c),
                    Some(pull_c.id),
                    &pull_c.drafts,
                    Err(anyhow::Error::new(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "transport failed during competing op",
                    ))),
                    w,
                    cx,
                );
                assert_eq!(book.test_drive_sync_status_requests, 1);
                let probe_gen_c1 = book.resume_generation;

                // Status probe #1 observes competing explicit ID active at current event 13.
                book.finish_resumed_status_reply(
                    "sess-f2",
                    probe_gen_c1,
                    crate::notebook::NotebookStatusProbe {
                        id: "sess-f2".into(),
                        path: Some(path.clone()),
                        path_digest: None,
                        event: 13,
                        kernel_generation: 0,
                        drive_state: crate::notebook::DriveSyncServerState {
                            in_flight: true,
                            operation_id: Some("op-competing-normal".into()),
                            last_pull_outcome: None,
                        },
                    },
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_some());

                // Normal competing op finishes at event 14 -> schedules follow-up probe #2!
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-f2".into(),
                            sequence: 14,
                        },
                        kind: "drive_synced".into(),
                        actor: None,
                        state: Some(make_state(false, None)),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: false,
                        operation_id: None,
                        last_pull_outcome: Some(("op-competing-normal".into(), true, false)),
                    }),
                    w,
                    cx,
                );
                assert_eq!(book.test_drive_sync_status_requests, 2);
                let probe_gen_c2 = book.resume_generation;

                book.finish_resumed_status_reply(
                    "sess-f2",
                    probe_gen_c2,
                    crate::notebook::NotebookStatusProbe {
                        id: "sess-f2".into(),
                        path: Some(path.clone()),
                        path_digest: None,
                        event: 14,
                        kernel_generation: 0,
                        drive_state: crate::notebook::DriveSyncServerState {
                            in_flight: false,
                            operation_id: None,
                            last_pull_outcome: Some(("op-competing-normal".into(), true, false)),
                        },
                    },
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_none());
                assert_eq!(book.fields["row-0"].input.read(cx).value(), "draft_f2 = 77");
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn manual_reconnect_and_competing_followup_share_unified_status_probe_dedup(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use turbobook::protocol::{
            CellState, Cursor, Lifetime, OutputOwner, OutputRange, Projection, SessionChange,
            SessionState,
        };

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unified-dedup-f8.tb");
        std::fs::write(&path, "{}").unwrap();
        let drive = DriveSyncMeta {
            file_id: "file-f8".into(),
            name: "unified-dedup-f8.tb".into(),
            web_view_link: None,
            state: DriveSyncState::Dirty,
            last_synced_at: None,
            remote_modified_time: None,
            head_revision_id: None,
            message: None,
        };

        let make_state = |in_flight: bool, op_id: Option<String>| SessionState {
            path: Some(path.clone()),
            lifetime: Lifetime::Editor,
            python: PathBuf::from("python3"),
            revision: 3,
            saved_revision: 3,
            active: None,
            pending: Vec::new(),
            pause: None,
            drafts: Vec::new(),
            editor_count: 1,
            recovery_available: false,
            recovered_drafts: Vec::new(),
            unknown_runs: Vec::new(),
            stdin_prompt: None,
            kernel_pid: None,
            kernel_rss_bytes: None,
            python_version: None,
            vars_generation: 0,
            backend: Default::default(),
            drive: Some(drive.clone()),
            draft_generation: 1,
            kernel_generation: 0,
            drive_sync_in_flight: in_flight,
            drive_sync_operation_id: op_id,
            last_drive_pull_outcome: None,
        };

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            book.test_connected_override = true;
            let mut snap = crate::notebook::tests::many_cells(1);
            snap.id = "sess-f8".into();
            snap.path = Some(path.clone());
            snap.revision = 3;
            snap.saved_revision = 3;
            snap.event = 10;
            snap.drive = Some(drive.clone());
            snap.cells[0].source = "x = 0".into();
            book.receive(snap, w, cx);
            book.enter_now("row-0", false, false, w, cx);
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                book.fields["row-0"].input.update(cx, |i, cx| {
                    i.set_value("draft_f8 = 1", w, cx);
                    cx.emit(InputEvent::Change);
                });
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                let confirm = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm), w, cx);
                // Observe a competing op before disconnect!
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-f8".into(),
                            sequence: 11,
                        },
                        kind: "drive_sync_started".into(),
                        actor: None,
                        state: Some(make_state(true, Some("op-other".into()))),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState {
                        in_flight: true,
                        operation_id: Some("op-other".into()),
                        last_pull_outcome: None,
                    }),
                    w,
                    cx,
                );
                assert!(
                    book.pending_destructive_pull
                        .as_ref()
                        .unwrap()
                        .observed_competing_sync
                );

                // Disconnect and manually reconnect!
                book.disconnect_session();
                book.test_drive_sync_status_requests = 0;
                book.on_manual_reconnect_connected("sess-f8", w, cx);
                assert_eq!(
                    book.test_drive_sync_status_requests, 1,
                    "manual reconnect must send exactly one Request::Status probe"
                );
                let first_probe_gen = book.resume_generation;

                // BEFORE the first status reply arrives, the new subscription delivers an initial
                // non-reconnected idle Projection AND a subsequent idle StreamEvent!
                book.apply_projection_with_state_flags(
                    Projection {
                        cursor: Cursor {
                            session: "sess-f8".into(),
                            sequence: 12,
                        },
                        state: make_state(false, None),
                        cells: vec![CellState {
                            id: "row-0".into(),
                            kind: turbobook::protocol::CellKind::Code,
                            source: "x = 0".into(),
                            revision: 1,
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
                            outputs: OutputRange {
                                owner: OutputOwner::Cell {
                                    id: "row-0".into(),
                                    generation: 1,
                                },
                                count: 0,
                            },
                        }],
                        runs: Vec::new(),
                    },
                    0,
                    crate::notebook::DriveSyncServerState::from_in_flight(false),
                    false,
                    w,
                    cx,
                );
                book.apply_change_with_state_flags(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-f8".into(),
                            sequence: 13,
                        },
                        kind: "editor_attached".into(),
                        actor: None,
                        state: Some(make_state(false, None)),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    Some(0),
                    Some(crate::notebook::DriveSyncServerState::from_in_flight(false)),
                    w,
                    cx,
                );

                // Unified probe dedup MUST NOT fire a duplicate status probe or bump resume_generation!
                assert_eq!(
                    book.test_drive_sync_status_requests, 1,
                    "initial idle notebook state before first manual-reconnect status reply must NOT trigger a duplicate probe"
                );
                assert_eq!(
                    book.resume_generation, first_probe_gen,
                    "first manual-reconnect status probe generation must NOT be invalidated"
                );

                // First status reply arrives and reconciles immediately!
                book.finish_resumed_status_reply(
                    "sess-f8",
                    first_probe_gen,
                    crate::notebook::NotebookStatusProbe {
                        id: "sess-f8".into(),
                        path: Some(path.clone()),
                        path_digest: None,
                        event: 13,
                        kernel_generation: 0,
                        drive_state: crate::notebook::DriveSyncServerState::from_in_flight(false),
                    },
                    w,
                    cx,
                );
                assert!(book.pending_destructive_pull.is_none());
                assert_eq!(book.fields["row-0"].input.read(cx).value(), "draft_f8 = 1");
            })
            .unwrap();
    }
}
