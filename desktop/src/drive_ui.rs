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

use crate::{appearance::Colors, connection::request, notebook::Notebook};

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

    pub(crate) fn push_notebook_to_drive(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.remote.is_some() {
            self.message = Some(
                "Push as New Drive Copy is only available for local notebooks. Use Sync with Google Drive for remote notebooks."
                    .into(),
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
        if self.is_dirty() {
            if !self.connected() {
                self.message = Some(
                    "Reconnect to Python and save your local changes before pushing to Google Drive."
                        .into(),
                );
                cx.notify();
                return;
            }
            self.save_then(
                |this, saved_path, window, cx| {
                    this.run_push_local_notebook(saved_path, window, cx);
                },
                window,
                cx,
            );
            return;
        }
        self.run_push_local_notebook(path, window, cx);
    }

    fn run_push_local_notebook(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let py = self
            .state
            .as_ref()
            .map(|s| s.python.clone())
            .filter(|p| !p.as_os_str().is_empty());
        self.message = Some("Pushing notebook to Google Drive…".into());
        cx.notify();
        let bg = cx.background_executor().spawn(async move {
            turbobook::drive::push_local_notebook(py.as_deref(), &path, None, None)
        });
        cx.spawn_in(window, async move |weak, cx| {
            let result = bg.await;
            let _ = weak.update_in(cx, |this, _, cx| {
                match result {
                    Ok(report) => {
                        if let Some(state) = &mut this.state {
                            state.drive = Some(report.drive.clone());
                        }
                        this.message =
                            Some(format!("Pushed to Google Drive: {}", report.file.name));
                    }
                    Err(err) => {
                        this.message = Some(format!("Push to Google Drive failed: {err:#}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn drive_pull_blocked_by_runs(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|s| s.active.is_some() || !s.pending.is_empty() || s.pause.is_some())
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

    pub(crate) fn sync_notebook_with_drive(
        &mut self,
        force: bool,
        pull: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.connected() {
            self.message = Some("Reconnect to Python before syncing with Google Drive.".into());
            cx.notify();
            return;
        }
        if pull && self.drive_pull_blocked_by_runs() {
            self.message = Some(
                "Wait for active or queued runs to finish before pulling from Google Drive.".into(),
            );
            cx.notify();
            return;
        }
        let has_unsaved = self.drive_pull_has_unsaved();
        let has_unpushed = self.drive_pull_has_unpushed();
        if pull && (has_unsaved || has_unpushed) {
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
                let Ok(choice) = answer.await else { return };
                if choice != 0 {
                    return;
                }
                let _ = weak.update_in(cx, |this, window, cx| {
                    if !this.connected() {
                        this.message =
                            Some("Reconnect to Python before syncing with Google Drive.".into());
                        cx.notify();
                        return;
                    }
                    if this.drive_pull_blocked_by_runs() {
                        this.message = Some(
                            "Wait for active or queued runs to finish before pulling from Google Drive."
                                .into(),
                        );
                        cx.notify();
                        return;
                    }
                    this.execute_drive_sync(force, true, true, window, cx);
                });
            })
            .detach();
            return;
        }
        if !pull && self.has_draft() {
            self.publish_and_run(
                false,
                Box::new(move |this, window, cx| {
                    this.execute_drive_sync(force, false, false, window, cx);
                }),
                window,
                cx,
            );
            return;
        }
        self.execute_drive_sync(force, pull, false, window, cx);
    }

    fn execute_drive_sync(
        &mut self,
        force: bool,
        pull: bool,
        discard_local: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pre_pull_drafts = if pull && discard_local {
            self.snapshot_local_drafts_for_pull(cx)
        } else {
            std::collections::HashMap::new()
        };
        self.message = Some(if pull {
            "Pulling from Google Drive…".into()
        } else {
            "Syncing with Google Drive…".into()
        });
        cx.notify();
        self.request_remote(
            move |client| {
                request(
                    &client,
                    Request::DriveSync {
                        force,
                        pull,
                        discard_local,
                    },
                )
            },
            move |this, result, window, cx| {
                this.finish_drive_sync_reply(
                    pull,
                    discard_local,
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

    pub(crate) fn finish_drive_sync_reply(
        &mut self,
        pull: bool,
        discard_local: bool,
        pre_pull_drafts: &std::collections::HashMap<String, String>,
        result: anyhow::Result<Reply>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(Reply::DriveSynced(outcome)) => {
                if pull && discard_local && !outcome.conflict {
                    self.discard_local_drafts_after_pull(pre_pull_drafts, window, cx);
                }
                if let Some(state) = &mut self.state {
                    state.drive = Some(outcome.drive.clone());
                }
                self.message = Some(if outcome.conflict {
                    "Google Drive conflict: use Drive menu to Pull or Force Push.".into()
                } else {
                    format!("Google Drive: {} {}", outcome.action, outcome.drive.name)
                });
            }
            Ok(_) => {
                self.message = Some("Unexpected Drive sync response.".into());
            }
            Err(err) => {
                self.message = Some(format!("Google Drive sync failed: {err:#}"));
            }
        }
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
        let connected = self.connected();
        let is_remote = self.remote.is_some();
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
                .dropdown_menu_with_anchor(gpui_kit::Anchor::TopRight, move |mut menu, _, _| {
                    let w_sync = weak.clone();
                    let w_pull = weak.clone();
                    let w_force = weak.clone();
                    let w_push_new = weak.clone();
                    menu = menu
                        .item(
                            PopupMenuItem::new("Sync to Google Drive")
                                .disabled(!connected)
                                .on_click(move |_, window, cx| {
                                    let _ = w_sync.update(cx, |this, cx| {
                                        this.sync_notebook_with_drive(false, false, window, cx)
                                    });
                                }),
                        )
                        .item(
                            PopupMenuItem::new("Pull from Google Drive")
                                .disabled(!connected)
                                .on_click(move |_, window, cx| {
                                    let _ = w_pull.update(cx, |this, cx| {
                                        this.sync_notebook_with_drive(false, true, window, cx)
                                    });
                                }),
                        )
                        .item(
                            PopupMenuItem::new("Force Push (Overwrite Drive)")
                                .disabled(!connected)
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
                            .disabled(is_remote)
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
}
