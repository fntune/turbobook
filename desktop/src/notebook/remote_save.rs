//! A path field for Save As on an SSH host.

use super::Notebook;
use crate::appearance::Colors;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _,
    IntoElement as _, KeyDownEvent, MouseButton, ParentElement as _, Styled as _, Window,
    component::{
        Sizable as _,
        button::{Button, ButtonVariants as _},
        input::{Input, InputEvent, InputState},
    },
    div, px,
};
use std::path::PathBuf;

pub(super) struct RemoteSave {
    input: Entity<InputState>,
    focus: FocusHandle,
    close_attempt: Option<u64>,
    strip_outputs: bool,
    error: Option<String>,
}

impl Notebook {
    pub(super) fn choose_remote_save(
        &mut self,
        close_attempt: Option<u64>,
        strip_outputs: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder("/home/me/notebooks/Untitled.tb"));
        if let Some(path) = &self.path {
            input.update(cx, |input, cx| {
                input.set_value(path.display().to_string(), window, cx)
            });
        }
        cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.confirm_remote_save(window, cx);
            }
        })
        .detach();
        input.update(cx, |input, cx| input.focus(window, cx));
        self.remote_save = Some(RemoteSave {
            input,
            focus: cx.focus_handle(),
            close_attempt,
            strip_outputs,
            error: None,
        });
        cx.notify();
    }

    fn dismiss_remote_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(save) = self.remote_save.take()
            && save
                .close_attempt
                .is_some_and(|id| self.is_close_attempt_active(id))
        {
            self.cancel_pending_close(window, cx);
        }
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn confirm_remote_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(save) = &mut self.remote_save else {
            return;
        };
        let path = PathBuf::from(save.input.read(cx).value().trim());
        if !path.is_absolute()
            || !path.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("tb") || ext.eq_ignore_ascii_case("ipynb")
            })
        {
            save.error = Some("Enter an absolute path ending in .tb or .ipynb.".into());
            cx.notify();
            return;
        }
        let (close_attempt, strip_outputs) = (save.close_attempt, save.strip_outputs);
        self.remote_save = None;
        self.focus.focus(window, cx);
        self.save_snapshot_with_options(
            Some(path),
            false,
            close_attempt,
            strip_outputs,
            window,
            cx,
        );
        cx.notify();
    }

    pub(crate) fn render_remote_save(
        &self,
        colors: Colors,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let save = self.remote_save.as_ref()?;
        let host = &self.remote_connection()?.destination;
        Some(
            div()
                .id("remote-save-backdrop")
                .absolute()
                .inset_0()
                .occlude()
                .bg(gpui_kit::black().opacity(0.45))
                .flex()
                .items_start()
                .justify_center()
                .pt(px(96.))
                .track_focus(&save.focus)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        this.dismiss_remote_save(window, cx);
                    }
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.dismiss_remote_save(window, cx)),
                )
                .child(
                    div()
                        .id("remote-save-dialog")
                        .w(px(480.))
                        .border_1()
                        .border_color(colors.stroke())
                        .bg(colors.overlay)
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .p_3()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(div().text_sm().child(format!("Save on {host}")))
                        .child(
                            Input::new(&save.input)
                                .small()
                                .aria_label("Notebook path on SSH host"),
                        )
                        .children(
                            save.error.clone().map(|error| {
                                div().text_xs().text_color(colors.danger).child(error)
                            }),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap_2()
                                .child(
                                    Button::new("remote-save-cancel")
                                        .small()
                                        .ghost()
                                        .label("Cancel")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.dismiss_remote_save(window, cx)
                                        })),
                                )
                                .child(
                                    Button::new("remote-save-confirm")
                                        .small()
                                        .label("Save")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.confirm_remote_save(window, cx)
                                        })),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }
}
