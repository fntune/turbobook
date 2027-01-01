//! Shared controls for the cell prompt, new conversations and replies.
use super::sharing::SourceScope;
use super::*;
use gpui_kit::{
    FontWeight, TestSupportExt as _,
    assets::IconName,
    component::{
        Disableable as _, Icon, Selectable as _,
        menu::{DropdownMenu as _, PopupMenuItem},
        switch::Switch,
        tooltip::Tooltip,
    },
    linear_color_stop, linear_gradient,
    prelude::FluentBuilder as _,
};
use turbobook::guided::{Mode, Policy};

pub(super) enum Composer<'a> {
    Inline,
    Draft,
    Reply {
        project: &'a Entity<Project>,
        target: &'a ThreadId,
        running: Option<bool>,
        busy: bool,
    },
}

pub(super) fn has_message(input: &TextareaState) -> bool {
    input.text().chars().any(|ch| !ch.is_whitespace())
}

fn strip() -> Div {
    row().flex_nowrap().min_w_0().gap(px(4.))
}

fn mode_help(mode: Mode) -> &'static str {
    match mode {
        Mode::Ask => "Explain the shared context. No code runs.",
        Mode::Explore => "Test ideas in a separate runtime. Review proposed cells.",
        Mode::Live => "Propose changes and run saved notebook cells.",
    }
}

fn permission(mode: Mode, turbo: bool, compact: bool) -> (&'static str, IconName, &'static str) {
    match (mode, turbo) {
        (Mode::Ask, _) => ("Read only", IconName::Eye, mode_help(Mode::Ask)),
        (Mode::Explore, false) => (
            if compact {
                "Review first"
            } else {
                "Review experiments"
            },
            IconName::ShieldCheck,
            "Review previews, imports and experiments before they run.",
        ),
        (Mode::Explore, true) => (
            if compact {
                "Auto-run"
            } else {
                "Auto-run experiments"
            },
            IconName::Zap,
            "Allow previews, imports and experiments automatically in Explore.",
        ),
        (Mode::Live, false) => (
            if compact {
                "Review first"
            } else {
                "Review edits and runs"
            },
            IconName::ShieldCheck,
            "Review notebook changes and runs before they start.",
        ),
        (Mode::Live, true) => (
            if compact {
                "Auto-run"
            } else {
                "Auto-edit and run"
            },
            IconName::Zap,
            "Automatically edit, save and run cells. Undo only restores notebook content.",
        ),
    }
}

fn modes(policy: Policy, compact: bool, colors: Colors, cx: &Context<Notebook>) -> Div {
    let text_size = agent_text_size(12., cx);
    let mut choices = strip()
        .flex_wrap()
        .gap(px(1.))
        .p(px(3.))
        .rounded(px(11.))
        .bg(gpui_kit::black().opacity(if colors.dark { 0.19 } else { 0.05 }));
    for (label, mode, icon) in [
        ("Ask", Mode::Ask, IconName::MessageCircle),
        ("Explore", Mode::Explore, IconName::Compass),
        ("Live", Mode::Live, IconName::SquareTerminal),
    ] {
        let selected = policy.mode == mode;
        choices = choices.child(
            Button::new((ElementId::from("agent-mode"), SharedString::from(label)))
                .ghost()
                .small()
                .h(text_size + px(13.))
                .px(px(if compact { 4. } else { 8. }))
                .flex_shrink_0()
                .rounded(px(8.))
                .selected(selected)
                .toggled(selected)
                .accessibility_label(label)
                .tooltip(mode_help(mode))
                .text_color(if selected {
                    colors.foreground
                } else {
                    colors.muted
                })
                .when(selected, |b| {
                    b.bg(if colors.dark {
                        colors.ink(0.14)
                    } else {
                        colors.overlay
                    })
                    .border_color(colors.stroke())
                    .shadow_xs()
                })
                .when(!compact, |b| {
                    b.child(
                        Icon::new(icon)
                            .with_size(px(14.))
                            .when(selected, |i| i.text_color(colors.accent)),
                    )
                })
                .child(
                    div()
                        .text_size(text_size)
                        .font_weight(if selected {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .child(label),
                )
                .on_click(cx.listener(move |book, _, _, cx| book.set_agent_policy(mode, None, cx))),
        );
    }
    strip()
        .flex_wrap()
        .justify_between()
        .child(choices)
        .when(policy.mode != Mode::Ask, |bar| {
            let label = if policy.mode == Mode::Live {
                "Live Turbo"
            } else {
                "Explore Turbo"
            };
            bar.child(
                Switch::new(label)
                    .xsmall()
                    .label("Turbo")
                    .accessibility_label(label)
                    .tooltip(permission(policy.mode, true, compact).2)
                    .checked(policy.turbo())
                    .when(policy.mode == Mode::Live, |s| s.color(colors.warning))
                    .on_change(cx.listener(move |book, &value, _, cx| {
                        book.set_agent_policy(policy.mode, Some(value), cx);
                    })),
            )
        })
}

impl Notebook {
    fn runtime_footer(
        &self,
        policy: Policy,
        compact: bool,
        colors: Colors,
        cx: &Context<Self>,
    ) -> Div {
        let target = self
            .state
            .as_ref()
            .and_then(|s| s.backend.display_label())
            .unwrap_or_else(|| "Python".into());
        let (icon, host) = self
            .remote_connection()
            .map_or((IconName::Laptop, "This Mac"), |h| {
                (IconName::Server, h.destination.as_str())
            });
        let runtime = format!("{host} · {target}");
        let (summary, symbol, detail) = permission(policy.mode, policy.turbo(), compact);
        let mut footer = strip()
            .px(px(4.))
            .h(px(24.))
            .text_size(px(11.))
            .text_color(colors.muted)
            .child(Icon::new(icon).xsmall())
            .child(
                div()
                    .id("agent-runtime")
                    .role(gpui_kit::Role::Label)
                    .aria_label(runtime.clone())
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(runtime.clone())
                    .tooltip(move |w, cx| Tooltip::new(runtime.clone()).build(w, cx)),
            )
            .child(
                strip()
                    .id("agent-approval")
                    .role(gpui_kit::Role::Label)
                    .aria_label(detail)
                    .flex_shrink_0()
                    .when(policy.turbo(), |bar| bar.text_color(colors.warning))
                    .child(Icon::new(symbol).xsmall())
                    .child(summary)
                    .tooltip(move |w, cx| Tooltip::new(detail).build(w, cx)),
            );
        if policy.mode == Mode::Live {
            footer = footer.child(
                Button::new("agent-undo")
                    .ghost()
                    .small()
                    .icon(IconName::Undo2)
                    .accessibility_label("Undo notebook change")
                    .tooltip("Undo the last notebook change. External effects remain.")
                    .on_click(cx.listener(|n, _, w, cx| n.undo_structure(w, cx))),
            );
        }
        footer
    }

    fn context_button(&self, compact: bool, colors: Colors, cx: &Context<Self>) -> Button {
        let enabled = self.agents.runtime_context.enabled;
        let (vars, schemas) = self.runtime_context_counts();
        let tip = if enabled {
            format!("Exclude runtime context · {vars} variables, {schemas} SQL connections")
        } else {
            "Include variable names, types and SQL schemas only. Cell output stays off.".into()
        };
        Button::new("agent-context")
            .small()
            .ghost()
            .h(px(28.))
            .px(px(6.))
            .rounded(px(8.))
            .toggled(enabled)
            .accessibility_label("Runtime context")
            .tooltip(tip)
            .text_color(if enabled { colors.accent } else { colors.muted })
            .when(enabled, |b| b.bg(colors.accent.opacity(0.12)))
            .child(
                Icon::new(if enabled {
                    IconName::DatabaseCheck
                } else {
                    IconName::Database
                })
                .with_size(px(14.)),
            )
            .when(!compact, |b| {
                let label = match (enabled, vars, schemas) {
                    (true, 0, 1..) => "Schema".to_owned(),
                    (true, 1.., _) => format!("Context · {vars}"),
                    _ => "Context".to_owned(),
                };
                b.child(div().text_size(px(12.)).child(label))
            })
            .on_click(cx.listener(|n, _, w, cx| n.toggle_runtime_context(w, cx)))
    }

    pub(super) fn composer(
        &self,
        input: &Entity<TextareaState>,
        target: Composer<'_>,
        attachments: Option<Div>,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let colors = Colors::from(cx);
        let inline = matches!(target, Composer::Inline);
        let reply = matches!(target, Composer::Reply { .. });
        let short = !inline && short_agent_pane(window);
        let compact = !inline && (short || self.shell.effective_right_width(window) < px(350.));
        let config = if reply { None } else { self.agent_config(cx) };
        let configured = reply || config.is_some();
        let policy = self.agent_policy(cx);
        let output_ready = self.output_preview_ready(input.entity_id(), cx);
        let field = input.read(cx);
        let focused = field.focus_handle(cx).is_focused(window);
        let editor = div().capture_action(cx.listener(move |n, enter: &Enter, w, cx| {
            if enter.secondary {
                cx.stop_propagation();
                if output_ready {
                    n.submit_message(inline, w, cx);
                }
            }
        }));
        let tools = strip()
            .gap(px(2.))
            .when(!reply, |bar| {
                bar.child(self.agent_picker(
                    if inline {
                        "inline-agent"
                    } else {
                        "draft-agent"
                    },
                    false,
                    config,
                    cx,
                ))
            })
            .when(!inline, |bar| bar.child(attach_button(cx)))
            .child(self.context_button(compact, colors, cx))
            .when(!short, |row| row.child(div().flex_1()))
            .when(focused && !compact && configured, |row| {
                row.child(
                    div()
                        .pr(px(4.))
                        .text_size(px(11.))
                        .text_color(colors.muted)
                        .child("⌘↩"),
                )
            })
            .child(if configured {
                self.submission(target, output_ready && has_message(field), colors, cx)
                    .into_any_element()
            } else if self.has_remote_agent_choices(cx) {
                self.choose_remote_agent_button(
                    if inline {
                        "inline-choose-agent"
                    } else {
                        "draft-choose-agent"
                    },
                    cx,
                )
                .into_any_element()
            } else {
                action(
                    "connect-agent",
                    "Connect",
                    |_, _, cx| crate::appearance::open_agent_settings(cx),
                    cx,
                )
                .accessibility_label("Connect agent")
                .primary()
                .h(px(28.))
                .rounded(px(9.))
                .into_any_element()
            });

        let surface = colors.overlay;
        let tint = if colors.dark { 0.14 } else { 0.09 };
        let background = linear_gradient(
            118.,
            linear_color_stop(surface.blend(colors.accent.opacity(tint)), 0.),
            linear_color_stop(
                surface.blend(gpui_kit::Hsla::from(gpui_kit::rgb(0x9875f8)).opacity(tint * 0.65)),
                1.,
            ),
        );
        let editor = editor.min_w_0().child(
            Textarea::new(input)
                .bg(gpui_kit::transparent_black())
                .aria_label(if inline {
                    "Cell agent prompt"
                } else {
                    "Project thread message"
                })
                .bordered(false),
        );
        let entry = if short {
            strip().child(editor.flex_1()).child(tools.flex_shrink_0())
        } else {
            stack().gap(px(5.)).child(editor).child(tools)
        };
        stack()
            .id("agent-composer")
            .test_support()
            .flex_shrink_0()
            .gap(px(3.))
            .child(
                stack()
                    .gap(px(5.))
                    .p(px(8.))
                    .rounded(px(18.))
                    .bg(background)
                    .border_1()
                    .border_color(if focused {
                        colors.accent.opacity(0.85)
                    } else {
                        colors.ink(0.13)
                    })
                    .shadow_sm()
                    .child(modes(policy, compact, colors, cx))
                    .children(attachments)
                    .when(policy.mode == Mode::Ask, |dock| {
                        dock.child(self.output_control(input.entity_id(), cx))
                    })
                    .child(entry),
            )
            .child(self.runtime_footer(policy, compact, colors, cx))
    }

    fn submit_message(&mut self, inline: bool, window: &mut Window, cx: &mut Context<Self>) {
        if inline {
            self.send_inline(window, cx);
        } else {
            self.send_thread(false, window, cx);
        }
    }

    fn submission(
        &self,
        target: Composer<'_>,
        ready: bool,
        colors: Colors,
        cx: &Context<Self>,
    ) -> Button {
        if let Composer::Reply {
            project,
            target,
            running: Some(stopping),
            ..
        } = target
        {
            return stop(project, target, stopping, cx);
        }
        let (id, pending) = match target {
            Composer::Inline => (
                "inline-send",
                self.agents
                    .inline
                    .as_ref()
                    .is_some_and(|i| i.pending.is_some()),
            ),
            Composer::Draft => ("draft-send", self.agents.pending_draft.is_some()),
            Composer::Reply { busy, .. } => ("thread-send", busy),
        };
        let inline = matches!(target, Composer::Inline);
        Button::new(id)
            .small()
            .size(px(30.))
            .rounded(px(15.))
            .primary()
            .icon(IconName::ArrowUp)
            .accessibility_label("Send")
            .tooltip("Send  ⌘↩")
            .loading(pending)
            .disabled(!ready)
            .when(!ready, |b| {
                b.bg(colors.ink(0.09))
                    .text_color(colors.muted)
                    .border_color(colors.stroke())
            })
            .on_click(cx.listener(move |n, _, w, cx| {
                n.submit_message(inline, w, cx);
            }))
    }
}

pub(super) fn stop(
    project: &Entity<Project>,
    target: &ThreadId,
    stopping: bool,
    cx: &Context<Notebook>,
) -> Button {
    let project = project.clone();
    let target = target.clone();
    Button::new("agent-cancel")
        .small()
        .size(px(30.))
        .rounded(px(15.))
        .secondary()
        .icon(IconName::Square)
        .loading(stopping)
        .accessibility_label(if stopping { "Stopping…" } else { "Stop" })
        .tooltip("Stop agent")
        .on_click(cx.listener(move |_, _, _, cx| project.update(cx, |p, cx| p.cancel(&target, cx))))
}

fn attach_button(cx: &Context<Notebook>) -> impl IntoElement + use<> {
    let weak = cx.weak_entity();
    Button::new("attach-context")
        .small()
        .ghost()
        .size(px(28.))
        .rounded(px(8.))
        .icon(IconName::Paperclip)
        .accessibility_label("Attach context")
        .tooltip("Attach source only. Select a range with Shift and the arrow keys.")
        .dropdown_menu_with_anchor(gpui_kit::Anchor::TopLeft, move |mut menu, _, cx| {
            let Some(book) = weak.upgrade() else {
                return menu;
            };
            let book = book.read(cx);
            let rows = book.selection();
            let mut choices = Vec::new();
            if book.cell(&book.active).is_some() {
                choices.push((
                    format!("{} · Source only", book.agent_cell_label(&book.active)),
                    SourceScope::Current,
                ));
            }
            if rows.start() != rows.end() {
                choices.push((
                    format!(
                        "Cells {}–{} · Source only",
                        rows.start() + 1,
                        rows.end() + 1
                    ),
                    SourceScope::Selected,
                ));
            }
            choices.push((
                format!("Notebook · {} cells · Source only", book.cell_count()),
                SourceScope::Notebook,
            ));
            for (label, scope) in choices {
                let book = weak.clone();
                menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                    let _ = book.update(cx, |n, cx| n.attach_source(scope, cx));
                }));
            }
            menu.separator()
                .item(PopupMenuItem::new("Up to 12 cells · 32 KiB").disabled(true))
        })
}
