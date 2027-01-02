//! Google Drive picker modal, Drive sync badge, and Colab file download modal.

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
    protocol::Reply,
};

use crate::{
    appearance::Colors,
    notebook::{
        DrivePullDiscardConfirmation, DriveSyncRequestSpec, FieldSnapshot, Notebook,
        PendingDrivePullConfirm, build_drive_sync_request,
    },
};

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

pub(crate) struct DriveSyncReplyContext<'a> {
    pub pull: bool,
    pub discard_local: bool,
    pub expected_session_id: Option<&'a str>,
    pub sync_id: Option<u64>,
    pub operation_id: Option<&'a str>,
    pub pre_pull_drafts: &'a std::collections::HashMap<String, FieldSnapshot>,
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
        if self.drive_sync.active_local_push_id() != Some(local_push_id)
            || self.has_pending_destructive_pull()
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
        if self.drive_sync.active_local_push_id() != Some(local_push_id)
            || self.has_pending_destructive_pull()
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
        if self.connection_client().is_none()
            && let Some(transport) = &mut self.test_transport
        {
            transport.push_new_copy_paths.push(path);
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

    pub(crate) fn finish_push_local_notebook_result_for_sync(
        &mut self,
        result: anyhow::Result<turbobook::drive::DriveOpenReport>,
        local_push_id: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        if let Some(expected_id) = local_push_id
            && self.drive_sync.active_local_push_id() != Some(expected_id)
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
                    self.drive_sync
                        .set_pending_local_meta(report.local_path.clone(), refreshed);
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
        self.drive_sync.is_in_flight()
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
        let stored = self.drive_sync.take_pending_pull_confirm();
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
            self.drive_sync.set_pending_pull_confirm(confirm.clone());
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
                        this.drive_sync.clear_pending_pull_confirm_if(&confirm);
                    });
                    return;
                };
                let _ = weak.update_in(cx, |this, window, cx| {
                    if choice != 0 {
                        this.drive_sync.clear_pending_pull_confirm_if(&confirm);
                        return;
                    }
                    if let Some(reason) = this.drive_sync_preflight_error(true) {
                        this.drive_sync.clear_pending_pull_confirm_if(&confirm);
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
        let drive_request = build_drive_sync_request(DriveSyncRequestSpec {
            force,
            pull,
            discard_local,
            confirm: confirm.as_ref(),
            fallback_path: fallback_path.as_deref(),
            fallback_session_id: fallback_session_id.as_deref(),
            fallback_file_id: fallback_file_id.as_deref(),
            operation_id: Some(operation_id.clone()),
        });
        let Some((sync_id, pre_pull_drafts)) =
            self.begin_remote_drive_sync(operation_id.clone(), pull && discard_local, cx)
        else {
            self.message = Some(
                "A Google Drive sync is already in progress. Try again after it finishes.".into(),
            );
            cx.notify();
            return;
        };
        self.message = Some(if pull {
            "Pulling from Google Drive…".into()
        } else {
            "Syncing with Google Drive…".into()
        });
        cx.notify();
        #[cfg(test)]
        if self.connection_client().is_none()
            && let Some(transport) = &mut self.test_transport
        {
            transport.drive_sync_requests.push(drive_request);
            return;
        }
        self.request_remote(
            move |client| check_drive_sync_reply(client.call(drive_request)?),
            move |this, result, window, cx| {
                this.finish_drive_sync_reply(
                    DriveSyncReplyContext {
                        pull,
                        discard_local,
                        expected_session_id: expected_session_id.as_deref(),
                        sync_id: Some(sync_id),
                        operation_id: None,
                        pre_pull_drafts: &pre_pull_drafts,
                    },
                    result,
                    window,
                    cx,
                );
            },
            window,
            cx,
        );
    }

    pub(crate) fn finish_drive_sync_reply(
        &mut self,
        ctx: DriveSyncReplyContext<'_>,
        result: anyhow::Result<Reply>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(Reply::DriveSynced(outcome)) => {
                let status_message = if outcome.conflict {
                    "Google Drive conflict: use Drive menu to Pull or Force Push.".into()
                } else {
                    format!("Google Drive: {} {}", outcome.action, outcome.drive.name)
                };
                self.finish_drive_sync_outcome(&ctx, outcome, status_message, false, window, cx);
            }
            Ok(Reply::DriveSyncCommittedWithError { outcome, message }) => {
                let warning_message = if message.trim().is_empty() {
                    format!(
                        "Google Drive pull saved {}, but sync metadata could not be finalized.",
                        outcome.drive.name
                    )
                } else {
                    message
                };
                self.finish_drive_sync_outcome(&ctx, outcome, warning_message, true, window, cx);
            }
            Ok(_) => {
                let (_, was_destructive) = self.clear_remote_drive_sync(ctx.sync_id);
                if was_destructive {
                    self.note_draft_sync(window, cx);
                    self.drain_pending_replacements(window, cx);
                }
                self.message = Some("Unexpected Drive sync response.".into());
            }
            Err(err) if is_confirmed_drive_sync_refusal(&err) => {
                let (_, was_destructive) = self.clear_remote_drive_sync(ctx.sync_id);
                if was_destructive {
                    self.note_draft_sync(window, cx);
                    self.drain_pending_replacements(window, cx);
                }
                self.message = Some(format!("Google Drive sync failed: {err:#}"));
            }
            Err(err) => {
                // Transport error (connection closed/EOF/timeout) — outcome on the server is
                // unknown! Retain active Drive sync & destructive pull protection and query
                // authoritative session state before releasing protection or discarding drafts.
                if self.mark_drive_sync_awaiting_status(ctx.sync_id) {
                    self.request_drive_sync_status_snapshot(ctx.expected_session_id, window, cx);
                    self.message = Some(format!(
                        "Google Drive sync connection interrupted ({err:#}); checking session status…"
                    ));
                } else if ctx.sync_id.is_none() {
                    self.message = Some(format!("Google Drive sync failed: {err:#}"));
                }
            }
        }
        cx.notify();
    }

    fn finish_drive_sync_outcome(
        &mut self,
        ctx: &DriveSyncReplyContext<'_>,
        outcome: turbobook::drive::DriveSyncOutcome,
        status_message: String,
        preserve_error_message_on_unconfirmed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let resolved_operation_id = ctx
            .operation_id
            .map(str::to_owned)
            .or_else(|| self.drive_sync.operation_id_for_sync(ctx.sync_id));
        let operation_id = resolved_operation_id.as_deref();
        if !crate::workspace::same_notebook_path(self.path.as_deref(), &outcome.local_path) {
            let (_, was_destructive) = self.clear_remote_drive_sync(ctx.sync_id);
            if was_destructive {
                self.note_draft_sync(window, cx);
                self.drain_pending_replacements(window, cx);
            }
            self.message = Some(
                "Google Drive sync finished for a previous notebook path; current notebook metadata was left unchanged."
                    .into(),
            );
            return;
        }
        let current_session = self
            .connection_session_id()
            .or_else(|| self.state.as_ref().map(|s| s.id.as_str()));
        if let Some(expected) = ctx.expected_session_id
            && current_session != Some(expected)
        {
            let (_, was_destructive) = self.clear_remote_drive_sync(ctx.sync_id);
            if was_destructive {
                self.note_draft_sync(window, cx);
                self.drain_pending_replacements(window, cx);
            }
            self.message = Some(
                "Google Drive sync finished for a previous session; current notebook metadata was left unchanged."
                    .into(),
            );
            return;
        }
        if let Some(state) = &mut self.state {
            state.drive = Some(outcome.drive.clone());
        }
        self.drive_sync.clear_pending_local_meta();
        if !(ctx.pull && ctx.discard_local) {
            let (_, was_destructive) = self.clear_remote_drive_sync(ctx.sync_id);
            if was_destructive {
                self.note_draft_sync(window, cx);
                self.drain_pending_replacements(window, cx);
            }
            self.message = Some(status_message);
            return;
        }
        match self.drive_pull_direct_reply_confirmation(operation_id, outcome.conflict) {
            DrivePullDiscardConfirmation::ConfirmedDiscard => {
                let (_, was_destructive) = self.clear_remote_drive_sync(ctx.sync_id);
                if ctx.sync_id.is_none() || was_destructive {
                    self.discard_local_drafts_after_pull(ctx.pre_pull_drafts, window, cx);
                }
                if was_destructive {
                    self.drain_pending_replacements(window, cx);
                }
                self.message = Some(status_message);
            }
            DrivePullDiscardConfirmation::ConfirmedPreserve => {
                let (_, was_destructive) = self.clear_remote_drive_sync(ctx.sync_id);
                if was_destructive {
                    self.note_draft_sync(window, cx);
                    self.drain_pending_replacements(window, cx);
                }
                self.message = Some(status_message);
            }
            DrivePullDiscardConfirmation::Unconfirmed => {
                // Direct reply arrived before server confirmation of `(op_id, committed, discard_drafts)`:
                // retain the active destructive pull guard, preserve drafts, and probe `Request::Status`.
                let retained = self.mark_drive_sync_awaiting_status(ctx.sync_id);
                if retained || self.has_pending_destructive_pull() {
                    self.request_drive_sync_status_snapshot(ctx.expected_session_id, window, cx);
                }
                self.message = Some(if preserve_error_message_on_unconfirmed {
                    status_message
                } else {
                    "Confirming Google Drive pull status…".into()
                });
            }
        }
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
    use crate::test_fixtures::{
        sample_cell, sample_drive_meta, sample_drive_status, sample_session_state, sample_snapshot,
        sample_snapshot_cells, sample_status_probe,
    };
    use turbobook::drive::{
        DriveOpenReport, DriveSyncAction, DriveSyncManifest, DriveSyncOutcome, save_manifest,
    };
    use turbobook::protocol::{Cursor, Request, SessionChange};

    #[gpui_kit::test]
    fn drive_guards_report_disconnected_and_remote_errors_and_restore_modal_focus(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(PathBuf::from("/remote/demo.tb")), cx);
            book.receive(sample_snapshot(1, "x = 1"), w, cx);
            book.enter_now("cell", false, false, w, cx);
            book
        });
        cx.run_until_parked();
        window
            .update(cx, |book, w, cx| {
                book.sync_notebook_with_drive(false, false, w, cx);
                assert!(
                    book.message
                        .as_deref()
                        .is_some_and(|m| m.contains("Reconnect"))
                );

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
    fn open_drive_web_link_blocks_unsafe_urls_and_allows_google_https(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(PathBuf::from("/local/demo.tb")), cx);
            book.receive(sample_snapshot(1, "x = 1"), w, cx);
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
                    assert!(!book.open_drive_web_link(evil, cx));
                    assert!(
                        book.message
                            .as_deref()
                            .is_some_and(|m| m.contains("Blocked unsafe Google Drive link"))
                    );
                })
                .unwrap();
            assert_eq!(cx.opened_url(), None);
        }

        for safe in [
            "https://colab.research.google.com/drive/1AbCdEfGhIjK",
            "https://drive.google.com/file/d/1AbCdEfGhIjK/view",
        ] {
            window
                .update(cx, |book, _, cx| {
                    book.message = None;
                    assert!(book.open_drive_web_link(safe, cx));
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
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path_a = dir.path().join("a.tb");
        let path_b = dir.path().join("b.tb");
        std::fs::write(&path_a, "{}").unwrap();
        std::fs::write(&path_b, "{}").unwrap();

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path_b.clone()), cx);
            let mut snap = sample_snapshot(1, "x = 1");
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

        let drive_a = sample_drive_meta("drive-file-a", DriveSyncState::Synced);
        let drive_b = sample_drive_meta("drive-file-b", DriveSyncState::Synced);

        window
            .update(cx, |book, w, cx| {
                // Stale push for path_a must not overwrite path_b.
                book.finish_push_local_notebook_result_for_sync(
                    Ok(DriveOpenReport {
                        file: DriveFileMeta {
                            id: "drive-file-a".into(),
                            name: "a.ipynb".into(),
                            ..Default::default()
                        },
                        local_path: path_a.clone(),
                        drive: drive_a.clone(),
                    }),
                    None,
                    cx,
                );
                assert!(book.state.as_ref().unwrap().drive.is_none());

                // Stale DriveSynced for path_a must not attach metadata or discard path_b drafts.
                let pre_pull = book.snapshot_local_drafts_for_pull(cx);
                book.finish_drive_sync_reply(
                    DriveSyncReplyContext {
                        pull: true,
                        discard_local: true,
                        expected_session_id: None,
                        sync_id: None,
                        operation_id: None,
                        pre_pull_drafts: &pre_pull,
                    },
                    Ok(Reply::DriveSynced(DriveSyncOutcome {
                        action: DriveSyncAction::Pulled,
                        conflict: false,
                        local_path: path_a.clone(),
                        drive: drive_a,
                        remote: None,
                    })),
                    w,
                    cx,
                );
                assert!(book.state.as_ref().unwrap().drive.is_none());
                assert_eq!(book.fields["cell"].input.read(cx).value(), "b_draft");

                // Matching path_b push applies metadata.
                book.finish_push_local_notebook_result_for_sync(
                    Ok(DriveOpenReport {
                        file: DriveFileMeta {
                            id: "drive-file-b".into(),
                            name: "b.ipynb".into(),
                            ..Default::default()
                        },
                        local_path: path_b.clone(),
                        drive: drive_b,
                    }),
                    None,
                    cx,
                );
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
    fn pending_drive_pull_confirm_rejects_stale_changes_and_wraps_confirmed_request_in_at_notebook(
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
            let mut snap = sample_snapshot(3, "x = 1");
            snap.id = "sess-a".into();
            snap.path = Some(path_a.clone());
            snap.draft_generation = 9;
            snap.drive = Some(sample_drive_meta("file-a", DriveSyncState::Conflict));
            book.receive(snap, w, cx);
            book.enter_now("cell", false, false, w, cx);
            book
        });
        cx.run_until_parked();

        let confirm_draft = window
            .update(cx, |book, w, cx| {
                // 1. Unchanged snapshot verifies and wraps request in Request::AtNotebook.
                let confirm = book.capture_drive_pull_confirm().unwrap();
                let req = build_drive_sync_request(DriveSyncRequestSpec {
                    force: false,
                    pull: true,
                    discard_local: true,
                    confirm: Some(&confirm),
                    fallback_path: Some(&path_a),
                    fallback_session_id: Some("sess-a"),
                    fallback_file_id: None,
                    operation_id: Some("op-confirm-1".into()),
                });
                assert!(matches!(
                    req,
                    Request::AtNotebook {
                        ref path,
                        expected_session: Some(ref sess),
                        request: ref inner,
                    } if path == &path_a && sess == "sess-a" && matches!(
                        **inner,
                        Request::DriveSync {
                            pull: true,
                            discard_local: true,
                            expected_revision: Some(3),
                            expected_draft_generation: Some(9),
                            expected_file_id: Some(ref fid),
                            operation_id: Some(ref op),
                            ..
                        } if fid == "file-a" && op == "op-confirm-1"
                    )
                ));
                book.drive_sync.set_pending_pull_confirm(confirm.clone());
                assert!(book.verify_and_consume_drive_pull_confirm(&confirm).is_ok());

                // 2. Revision bump, path change, server draft_generation, or session change rejects.
                let c_rev = book.capture_drive_pull_confirm().unwrap();
                book.drive_sync.set_pending_pull_confirm(c_rev.clone());
                book.state.as_mut().unwrap().revision = 4;
                assert!(book.verify_and_consume_drive_pull_confirm(&c_rev).is_err());

                let c_path = book.capture_drive_pull_confirm().unwrap();
                book.drive_sync.set_pending_pull_confirm(c_path.clone());
                book.path = Some(path_b.clone());
                assert!(book.verify_and_consume_drive_pull_confirm(&c_path).is_err());
                book.path = Some(path_a.clone());

                let c_srv = book.capture_drive_pull_confirm().unwrap();
                book.drive_sync.set_pending_pull_confirm(c_srv.clone());
                book.state.as_mut().unwrap().draft_generation = 10;
                assert!(book.verify_and_consume_drive_pull_confirm(&c_srv).is_err());

                let c_sess = book.capture_drive_pull_confirm().unwrap();
                book.drive_sync.set_pending_pull_confirm(c_sess.clone());
                book.state.as_mut().unwrap().id = "sess-b".into();
                assert!(book.verify_and_consume_drive_pull_confirm(&c_sess).is_err());
                book.state.as_mut().unwrap().id = "sess-a".into();

                // 3. Local draft edit while confirmation dialog is open rejects pull.
                let c_local = book.capture_drive_pull_confirm().unwrap();
                book.drive_sync.set_pending_pull_confirm(c_local.clone());
                book.fields["cell"].input.update(cx, |i, cx| {
                    i.set_value("x = 999", w, cx);
                    cx.emit(InputEvent::Change);
                });
                c_local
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
    fn finish_drive_sync_reply_reconciles_committed_with_error_conflict_and_post_confirm_edits(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path_a = dir.path().join("a.tb");
        let path_b = dir.path().join("b.tb");
        std::fs::write(&path_a, "{}").unwrap();
        std::fs::write(&path_b, "{}").unwrap();

        let unsynced_drive = DriveSyncMeta {
            message: Some("manifest write failed".into()),
            ..sample_drive_meta("file-a", DriveSyncState::Dirty)
        };
        let outcome_a = DriveSyncOutcome {
            action: DriveSyncAction::Pulled,
            conflict: false,
            local_path: path_a.clone(),
            drive: unsynced_drive.clone(),
            remote: None,
        };

        // check_drive_sync_reply preserves CommittedWithError while rejecting Reply::Error.
        let preserved = check_drive_sync_reply(Reply::DriveSyncCommittedWithError {
            outcome: outcome_a.clone(),
            message: "Manifest update failed after commit.".into(),
        })
        .expect("committed-with-error reply must be preserved");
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
            let mut snap = sample_snapshot_cells(
                "sess-a",
                1,
                vec![
                    sample_cell("row-0", 1, "x = 0"),
                    sample_cell("row-1", 1, "y = 0"),
                ],
            );
            snap.path = Some(path_a.clone());
            book.receive(snap, w, cx);
            book.enter_now("row-0", false, false, w, cx);
            book.ensure_field("row-1", w, cx);
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                for (id, val) in [("row-0", "pre_confirm_0"), ("row-1", "pre_confirm_1")] {
                    book.fields[id].input.update(cx, |i, cx| {
                        i.set_value(val, w, cx);
                        cx.emit(InputEvent::Change);
                    });
                }
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                let pre_pull = book.snapshot_local_drafts_for_pull(cx);
                // User edits row-1 AFTER confirming pull (must be preserved).
                book.fields["row-1"].input.update(cx, |i, cx| {
                    i.set_value("typed_after_confirm_1", w, cx);
                    cx.emit(InputEvent::Change);
                });
                book.state.as_mut().unwrap().cells[0].revision = 2;
                book.state.as_mut().unwrap().cells[0].source = "pulled_0 = 10".into();
                book.state.as_mut().unwrap().cells[1].revision = 2;
                book.state.as_mut().unwrap().cells[1].source = "pulled_1 = 20".into();

                // 1. Conflict reply MUST preserve drafts even with matching path/session.
                book.finish_drive_sync_reply(
                    DriveSyncReplyContext {
                        pull: true,
                        discard_local: true,
                        expected_session_id: Some("sess-a"),
                        sync_id: None,
                        operation_id: Some("op-cwe-1"),
                        pre_pull_drafts: &pre_pull,
                    },
                    Ok(Reply::DriveSynced(DriveSyncOutcome {
                        conflict: true,
                        ..outcome_a.clone()
                    })),
                    w,
                    cx,
                );
                assert_eq!(book.fields["row-0"].input.read(cx).value(), "pre_confirm_0");

                // 2. Unconfirmed direct reply (no server pull outcome yet) preserves drafts.
                book.finish_drive_sync_reply(
                    DriveSyncReplyContext {
                        pull: true,
                        discard_local: true,
                        expected_session_id: Some("sess-a"),
                        sync_id: None,
                        operation_id: Some("op-cwe-1"),
                        pre_pull_drafts: &pre_pull,
                    },
                    Ok(Reply::DriveSynced(outcome_a.clone())),
                    w,
                    cx,
                );
                assert_eq!(book.fields["row-0"].input.read(cx).value(), "pre_confirm_0");

                // 3. Mismatched path or session is ignored even with confirmed server outcome.
                let mut confirmed_state = sample_session_state(2);
                confirmed_state.path = Some(path_a.clone());
                confirmed_state.last_drive_pull_outcome =
                    Some(turbobook::protocol::DrivePullCompletion {
                        operation_id: "op-cwe-1".into(),
                        committed: true,
                        discard_drafts: true,
                    });
                book.apply(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-a".into(),
                            sequence: 2,
                        },
                        kind: "drive_synced".into(),
                        actor: None,
                        state: Some(confirmed_state),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    w,
                    cx,
                );
                book.finish_drive_sync_reply(
                    DriveSyncReplyContext {
                        pull: true,
                        discard_local: true,
                        expected_session_id: Some("sess-stale"),
                        sync_id: None,
                        operation_id: Some("op-cwe-1"),
                        pre_pull_drafts: &pre_pull,
                    },
                    Ok(Reply::DriveSyncCommittedWithError {
                        outcome: DriveSyncOutcome {
                            local_path: path_b.clone(),
                            ..outcome_a.clone()
                        },
                        message: "ignored".into(),
                    }),
                    w,
                    cx,
                );
                assert_eq!(book.fields["row-0"].input.read(cx).value(), "pre_confirm_0");

                // 4. Matching path + session + server confirmation discards pre-confirm row-0,
                // preserves post-confirm row-1, applies Dirty status, and surfaces warning.
                book.finish_drive_sync_reply(
                    DriveSyncReplyContext {
                        pull: true,
                        discard_local: true,
                        expected_session_id: Some("sess-a"),
                        sync_id: None,
                        operation_id: Some("op-cwe-1"),
                        pre_pull_drafts: &pre_pull,
                    },
                    Ok(preserved),
                    w,
                    cx,
                );
                assert_eq!(book.fields["row-0"].input.read(cx).value(), "pulled_0 = 10");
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
                    Some("Manifest update failed after commit.")
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn second_destructive_drive_pull_rejected_without_clearing_first_pull_protection(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.tb");
        std::fs::write(&path, "{}").unwrap();

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            book.test_transport = Some(Default::default());
            let mut snap = sample_snapshot_cells(
                "sess-1",
                1,
                vec![
                    sample_cell("row-0", 1, "x = 0"),
                    sample_cell("row-1", 1, "y = 0"),
                ],
            );
            snap.path = Some(path.clone());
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
                let t = book.test_transport.as_mut().unwrap();
                t.submitted_cells.clear();
                t.sent_drafts.clear();
                t.drive_sync_requests.clear();
                assert!(!book.drive_sync_actions_disabled());

                let confirm1 = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm1.clone()), w, cx);
                assert_eq!(
                    book.test_transport
                        .as_ref()
                        .unwrap()
                        .drive_sync_requests
                        .len(),
                    1
                );
                assert!(book.drive_sync_actions_disabled());
                let pull_1 = book
                    .drive_sync
                    .active_destructive_pull()
                    .cloned()
                    .expect("destructive pull #1 active");
                let sync_id_1 = pull_1.id;

                // Second pull attempt is rejected without replacing pull #1 or opening a prompt.
                book.sync_notebook_with_drive(false, true, w, cx);
                assert!(
                    book.message
                        .as_deref()
                        .is_some_and(|m| m.contains("already in progress"))
                );
                book.execute_drive_sync(false, true, true, Some(confirm1), w, cx);
                assert_eq!(
                    book.test_transport
                        .as_ref()
                        .unwrap()
                        .drive_sync_requests
                        .len(),
                    1
                );
                assert_eq!(book.drive_sync.active_destructive_pull(), Some(&pull_1));

                // Mismatched sync_id error reply does not clear pull #1.
                book.finish_drive_sync_reply(
                    DriveSyncReplyContext {
                        pull: true,
                        discard_local: true,
                        expected_session_id: Some("sess-1"),
                        sync_id: Some(sync_id_1 + 99),
                        operation_id: None,
                        pre_pull_drafts: pull_1.drafts().unwrap(),
                    },
                    Err(anyhow::anyhow!("rejected concurrent pull")),
                    w,
                    cx,
                );
                assert_eq!(book.drive_sync.active_destructive_pull(), Some(&pull_1));

                // Navigating away while pull #1 is active neither publishes nor sends drafts.
                book.enter("row-1", true, w, cx);
                book.enter("row-0", true, w, cx);
                book.note_draft_public(w, cx);
                assert!(
                    book.test_transport
                        .as_ref()
                        .unwrap()
                        .submitted_cells
                        .is_empty()
                );
                assert!(book.test_transport.as_ref().unwrap().sent_drafts.is_empty());
                (sync_id_1, pull_1)
            })
            .unwrap();

        cx.background_executor
            .advance_clock(std::time::Duration::from_millis(250));
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                assert!(
                    book.test_transport
                        .as_ref()
                        .unwrap()
                        .submitted_cells
                        .is_empty()
                );
                assert!(book.test_transport.as_ref().unwrap().sent_drafts.is_empty());

                // Confirmed server outcome + matching reply releases pull #1 and discards draft.
                book.state.as_mut().unwrap().cells[0].revision = 2;
                book.state.as_mut().unwrap().cells[0].source = "pulled_remote = 99".into();
                let mut confirmed_state = sample_session_state(2);
                confirmed_state.path = Some(path.clone());
                confirmed_state.last_drive_pull_outcome =
                    Some(turbobook::protocol::DrivePullCompletion {
                        operation_id: pull_1.operation_id.clone(),
                        committed: true,
                        discard_drafts: true,
                    });
                book.apply(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-1".into(),
                            sequence: 2,
                        },
                        kind: "drive_synced".into(),
                        actor: None,
                        state: Some(confirmed_state),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    w,
                    cx,
                );
                book.finish_drive_sync_reply(
                    DriveSyncReplyContext {
                        pull: true,
                        discard_local: true,
                        expected_session_id: Some("sess-1"),
                        sync_id: Some(sync_id_1),
                        operation_id: None,
                        pre_pull_drafts: pull_1.drafts().unwrap(),
                    },
                    Ok(Reply::DriveSynced(DriveSyncOutcome {
                        action: DriveSyncAction::Pulled,
                        conflict: false,
                        local_path: path.clone(),
                        drive: sample_drive_meta("file-1", DriveSyncState::Synced),
                        remote: None,
                    })),
                    w,
                    cx,
                );
                assert!(!book.drive_sync.has_destructive_pull());
                assert!(!book.drive_sync_actions_disabled());
                assert_eq!(
                    book.fields["row-0"].input.read(cx).value(),
                    "pulled_remote = 99"
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn push_as_new_drive_copy_serializes_survives_disconnect_and_preserves_link_on_delayed_saved(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.tb");
        std::fs::write(&path, "{}").unwrap();
        let drive_a = sample_drive_meta("file-a", DriveSyncState::Synced);
        let drive_b = sample_drive_meta("file-b", DriveSyncState::Synced);

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            book.test_transport = Some(Default::default());
            let mut snap = sample_snapshot(2, "x = 2");
            snap.id = "sess-push".into();
            snap.path = Some(path.clone());
            snap.saved_revision = 2;
            snap.drive = Some(drive_a.clone());
            book.receive(snap, w, cx);
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                // 1. Local push blocks concurrent Sync/Pull/Push and survives disconnect.
                book.push_notebook_to_drive(w, cx);
                let push_id = book
                    .drive_sync
                    .active_local_push_id()
                    .expect("local push active");
                assert_eq!(
                    book.test_transport.as_ref().unwrap().push_new_copy_paths,
                    vec![path.clone()]
                );
                assert!(book.drive_sync_actions_disabled());
                assert!(book.push_notebook_to_drive_disabled());

                book.sync_notebook_with_drive(false, false, w, cx);
                assert!(
                    book.test_transport
                        .as_ref()
                        .unwrap()
                        .drive_sync_requests
                        .is_empty()
                );

                book.disconnect_session();
                assert_eq!(book.drive_sync.active_local_push_id(), Some(push_id));
                assert!(book.push_notebook_to_drive_disabled());

                // 2. Completing local push updates metadata to file-b and resists delayed stale `saved`.
                save_manifest(
                    &path,
                    &DriveSyncManifest {
                        file_id: "file-b".into(),
                        name: "demo.ipynb".into(),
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
                book.finish_push_local_notebook_result_for_sync(
                    Ok(DriveOpenReport {
                        file: DriveFileMeta {
                            id: "file-b".into(),
                            name: "demo.ipynb".into(),
                            ..Default::default()
                        },
                        local_path: path.clone(),
                        drive: drive_b.clone(),
                    }),
                    Some(push_id),
                    cx,
                );
                assert!(book.drive_sync.active_local_push_id().is_none());
                assert_eq!(
                    book.state
                        .as_ref()
                        .unwrap()
                        .drive
                        .as_ref()
                        .map(|d| d.file_id.as_str()),
                    Some("file-b")
                );

                let mut stale_state = sample_session_state(2);
                stale_state.path = Some(path.clone());
                stale_state.saved_revision = 2;
                stale_state.drive = Some(drive_a);
                book.apply(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-push".into(),
                            sequence: 3,
                        },
                        kind: "saved".into(),
                        actor: None,
                        state: Some(stale_state),
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    w,
                    cx,
                );
                assert_eq!(
                    book.state
                        .as_ref()
                        .unwrap()
                        .drive
                        .as_ref()
                        .map(|d| d.file_id.as_str()),
                    Some("file-b"),
                    "delayed saved event carrying stale file-a must not revert file-b"
                );

                // 3. Dirty push releases guard automatically if async save publish fails.
                book.test_transport.as_mut().unwrap().hold_submitted_cells = true;
                book.enter_now("cell", false, false, w, cx);
                book.fields["cell"]
                    .input
                    .update(cx, |i, cx| i.set_value("x = 3", w, cx));
                book.note_draft_public(w, cx);
                book.push_notebook_to_drive(w, cx);
                assert!(book.drive_sync.active_local_push_id().is_some());
                book.complete_held_submit_cell_for_test(
                    Err(anyhow::anyhow!("publish failed")),
                    w,
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |book, _, _| {
                assert!(book.drive_sync.active_local_push_id().is_none());
                assert!(!book.drive_sync_in_flight());
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn drive_pull_transport_error_retains_guard_until_authoritative_status_while_refusal_clears(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transport.tb");
        std::fs::write(&path, "{}").unwrap();

        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(Some(path.clone()), cx);
            book.test_transport = Some(Default::default());
            let mut snap = sample_snapshot(2, "x = 0");
            snap.id = "sess-tr".into();
            snap.path = Some(path.clone());
            book.receive(snap, w, cx);
            book.enter_now("cell", false, false, w, cx);
            book.fields["cell"].input.update(cx, |i, cx| {
                i.set_value("unsaved_draft = 1", w, cx);
                cx.emit(InputEvent::Change);
            });
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                // 1. Confirmed server refusal clears the destructive pull guard immediately.
                let confirm = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm), w, cx);
                let pull = book.drive_sync.active_destructive_pull().cloned().unwrap();
                let refusal: anyhow::Error = turbobook::protocol::SessionRefusal {
                    code: "conflict".into(),
                    message: "revision changed".into(),
                    cause: None,
                }
                .into();
                book.finish_drive_sync_reply(
                    DriveSyncReplyContext {
                        pull: true,
                        discard_local: true,
                        expected_session_id: Some("sess-tr"),
                        sync_id: Some(pull.id),
                        operation_id: None,
                        pre_pull_drafts: pull.drafts().unwrap(),
                    },
                    Err(refusal),
                    w,
                    cx,
                );
                assert!(!book.drive_sync.has_destructive_pull());
                assert_eq!(
                    book.fields["cell"].input.read(cx).value(),
                    "unsaved_draft = 1"
                );

                // 2. Transport error retains guard in awaiting-status mode until authoritative status.
                let confirm2 = book.capture_drive_pull_confirm().unwrap();
                book.execute_drive_sync(false, true, true, Some(confirm2), w, cx);
                let pull2 = book.drive_sync.active_destructive_pull().cloned().unwrap();
                book.finish_drive_sync_reply(
                    DriveSyncReplyContext {
                        pull: true,
                        discard_local: true,
                        expected_session_id: Some("sess-tr"),
                        sync_id: Some(pull2.id),
                        operation_id: None,
                        pre_pull_drafts: pull2.drafts().unwrap(),
                    },
                    Err(anyhow::Error::new(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "connection reset",
                    ))),
                    w,
                    cx,
                );
                assert!(book.drive_sync.has_destructive_pull());
                assert!(book.drive_sync.is_awaiting_authoritative_status());
                assert!(book.drive_sync_actions_disabled());

                // Status reply at future event 3 (> current event 2) defers until stream catches up,
                // then releases guard while preserving the user's draft!
                let probe_gen = book.reconnect.probe_generation();
                book.finish_resumed_status_reply(
                    "sess-tr",
                    probe_gen,
                    sample_status_probe(
                        "sess-tr",
                        3,
                        Some(path.clone()),
                        0,
                        sample_drive_status(false, None, None),
                    ),
                    w,
                    cx,
                );
                assert!(book.drive_sync.has_destructive_pull());

                book.apply(
                    SessionChange {
                        cursor: Cursor {
                            session: "sess-tr".into(),
                            sequence: 3,
                        },
                        kind: "noop".into(),
                        actor: None,
                        state: None,
                        cell: None,
                        run: None,
                        edit: None,
                    },
                    w,
                    cx,
                );
                assert!(!book.drive_sync.has_destructive_pull());
                assert!(!book.drive_sync_actions_disabled());
                assert_eq!(
                    book.fields["cell"].input.read(cx).value(),
                    "unsaved_draft = 1"
                );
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
            book.test_transport = Some(Default::default());
            let mut snap = sample_snapshot(1, "x = 1");
            snap.saved_revision = 1;
            snap.drive = Some(sample_drive_meta("file-1", DriveSyncState::Synced));
            book.receive(snap, w, cx);
            book
        });
        cx.run_until_parked();

        window
            .update(cx, |book, w, cx| {
                assert!(!book.drive_pull_blocked_by_runs());
                assert!(!book.drive_pull_has_unsaved());
                assert!(!book.drive_pull_has_unpushed());
                assert_eq!(book.drive_sync_preflight_error(true), None);

                // Dirty and Conflict states trigger unpushed discard confirmation even when saved locally.
                book.state.as_mut().unwrap().drive.as_mut().unwrap().state = DriveSyncState::Dirty;
                assert!(book.drive_pull_has_unpushed());
                book.state.as_mut().unwrap().drive.as_mut().unwrap().state =
                    DriveSyncState::Conflict;
                assert!(book.drive_pull_has_unpushed());

                // Unsaved revision triggers unsaved discard confirmation.
                book.state.as_mut().unwrap().revision = 2;
                assert!(book.drive_pull_has_unsaved());

                // Active, queued, or paused runs block pull before discarding drafts.
                book.state.as_mut().unwrap().active = Some("run-active".into());
                assert!(book.drive_pull_blocked_by_runs());
                assert!(
                    book.drive_sync_preflight_error(true)
                        .is_some_and(|msg| msg.contains("active or queued runs"))
                );
                book.state.as_mut().unwrap().active = None;
                book.state.as_mut().unwrap().pending.push("run-1".into());
                assert!(book.drive_pull_blocked_by_runs());
                book.state.as_mut().unwrap().pending.clear();
                book.state.as_mut().unwrap().pause = Some(turbobook::protocol::Pause {
                    id: "pause-1".into(),
                    run: "run-paused".into(),
                    reason: turbobook::protocol::PauseReason::RunFailed,
                    submitted_revision: Some(1),
                    current_revision: Some(1),
                });
                assert!(book.drive_pull_blocked_by_runs());
                book.state.as_mut().unwrap().pause = None;
                assert!(!book.drive_pull_blocked_by_runs());

                // Recovered drafts also mark unsaved for pull.
                book.state.as_mut().unwrap().revision = 1;
                book.state
                    .as_mut()
                    .unwrap()
                    .recovered_drafts
                    .push(turbobook::protocol::Draft {
                        cell: Some("cell".into()),
                        base_revision: Some(1),
                        base: "x = 1".into(),
                        source: "recovered".into(),
                    });
                assert!(book.drive_pull_has_unsaved());
                book.state.as_mut().unwrap().recovered_drafts.clear();
                assert!(!book.drive_pull_has_unsaved());

                // Local unsaved editor drafts mark unsaved for pull.
                book.enter_now("cell", false, false, w, cx);
                book.fields["cell"]
                    .input
                    .update(cx, |input, cx| input.set_value("x = 2", w, cx));
                book.note_draft_public(w, cx);
                assert!(book.drive_pull_has_unsaved());
            })
            .unwrap();
    }
}
