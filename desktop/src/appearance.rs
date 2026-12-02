use crate::{
    CloseNotebook,
    preferences::{AdapterConfig, Material, Preferences},
};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, Div, Entity, Global, Hsla, IntoElement,
    ParentElement as _, Render, Styled as _, Window, WindowBackgroundAppearance, WindowBounds,
    WindowOptions,
    base::Root,
    component::{
        ActiveTheme as _, Selectable as _, Sizable as _, Theme, TitleBar,
        button::Button,
        input::{Input, InputState},
    },
    div, px, rgb, size, transparent_black,
};
use gpui_kit::{InteractiveElement as _, StatefulInteractiveElement as _};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum PaneTab {
    #[default]
    Activity,
    Threads,
}

#[derive(Default)]
pub(crate) struct Shell {
    pub pane_open: bool,
    pub pane_focus: Option<gpui_kit::FocusHandle>,
    pub pane_return_focus: Option<gpui_kit::FocusHandle>,
    pub tab: PaneTab,
    pub selected_run: Option<String>,
}

impl Shell {
    pub fn navigator_pinned(window: &Window) -> bool {
        window.viewport_size().width >= px(1100.)
    }

    pub fn pane_pinned(window: &Window) -> bool {
        window.viewport_size().width >= px(900.)
    }

    pub fn pane_width(window: &Window) -> gpui_kit::Pixels {
        if Self::navigator_pinned(window) {
            px(320.)
        } else {
            (window.viewport_size().width * 0.34).clamp(px(255.), px(320.))
        }
    }
}

struct ReduceTransparency(bool);
impl Global for ReduceTransparency {}

fn reduced(cx: &App) -> bool {
    cx.try_global::<ReduceTransparency>()
        .is_some_and(|setting| setting.0)
}

pub(crate) fn init(cx: &mut App) {
    Theme::sync_system_appearance(None, cx);
    #[cfg(target_os = "macos")]
    observe_accessibility(cx);
}

#[cfg(target_os = "macos")]
fn observe_accessibility(cx: &mut App) {
    use block2::RcBlock;
    use objc2_app_kit::{NSWorkspace, NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification};
    use objc2_foundation::NSNotification;
    use std::ptr::NonNull;

    let workspace = NSWorkspace::sharedWorkspace();
    cx.set_global(ReduceTransparency(
        workspace.accessibilityDisplayShouldReduceTransparency(),
    ));
    let center = workspace.notificationCenter();
    let (sender, receiver) = async_channel::bounded(1);
    let block = RcBlock::new(move |_: NonNull<NSNotification>| {
        let _ = sender.try_send(());
    });
    // SAFETY: the notification center copies the block. Its only capture is a thread-safe sender.
    let observation = unsafe {
        center.addObserverForName_object_queue_usingBlock(
            Some(NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification),
            None,
            None,
            &block,
        )
    };
    cx.spawn(async move |cx| {
        while receiver.recv().await.is_ok() {
            cx.update(|cx| {
                let value = workspace.accessibilityDisplayShouldReduceTransparency();
                if value == reduced(cx) {
                    return;
                }
                cx.set_global(ReduceTransparency(value));
                cx.refresh_windows();
            });
        }
        // SAFETY: this token came from this notification center.
        unsafe { center.removeObserver((*observation).as_ref()) };
    })
    .detach();
}

/// Install the standard component host with a clear background above the AppKit material.
pub(crate) fn open_window<V: Render>(
    options: WindowOptions,
    cx: &mut App,
    build: impl FnOnce(&mut Window, &mut App) -> Entity<V>,
) -> anyhow::Result<AnyWindowHandle> {
    let handle = cx.open_window(
        WindowOptions {
            window_background: native_background(cx),
            ..options
        },
        |window, cx| {
            window
                .observe_window_appearance(|window, cx| {
                    let dark = matches!(
                        window.appearance(),
                        gpui_kit::WindowAppearance::Dark | gpui_kit::WindowAppearance::VibrantDark
                    );
                    if dark != cx.theme().is_dark() {
                        Theme::sync_system_appearance(Some(window), cx);
                    }
                })
                .detach();
            window
                .observe_global::<ReduceTransparency>(cx, |window, cx| {
                    window.set_background_appearance(native_background(cx));
                })
                .detach();
            window
                .observe_global::<Preferences>(cx, |window, _| window.refresh())
                .detach();
            let view = build(window, cx);
            cx.new(|cx| Root::new(view, window, cx).bg(transparent_black()))
        },
    )?;
    Ok(handle.into())
}

fn native_background(cx: &App) -> WindowBackgroundAppearance {
    if reduced(cx) {
        WindowBackgroundAppearance::Opaque
    } else {
        WindowBackgroundAppearance::Blurred
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Colors {
    pub surface: Hsla,
    pub frame: Hsla,
    pub background: Hsla,
    pub foreground: Hsla,
    pub muted: Hsla,
    pub panel: Hsla,
    pub border: Hsla,
    pub accent: Hsla,
    pub warning: Hsla,
}

impl Colors {
    pub fn from(cx: &App) -> Self {
        Self::material(
            cx.try_global::<Preferences>()
                .map(|p| p.material)
                .unwrap_or_default(),
            cx,
        )
    }

    fn material(material: Material, cx: &App) -> Self {
        let dark = cx.theme().is_dark();
        let color = |light, night| Hsla::from(rgb(if dark { night } else { light }));
        let paper = color(0xfcfcfb, 0x202122);
        let chrome = color(0xf3f3f2, 0x262728);
        let reduce = reduced(cx);
        Self {
            surface: paper.opacity(if !reduce && material == Material::Workspace {
                0.78
            } else {
                1.
            }),
            frame: chrome.opacity(if reduce { 1. } else { 0.67 }),
            background: color(0xf5f5f4, 0x28292b),
            foreground: color(0x29292b, 0xe7e7e6),
            muted: color(0x616165, 0xb0b0b5),
            panel: color(0xebebea, 0x323335),
            border: color(0xd6d6d5, 0x454547),
            accent: color(0x305eb4, 0x9dbffc),
            warning: color(0x974109, 0xf5ad7e),
        }
    }
}

pub(crate) fn open_settings(cx: &mut App) {
    show_settings(None, cx);
}

pub(crate) fn open_agent_settings(cx: &mut App) {
    show_settings(Some(SettingsPage::LocalAgent), cx);
}

fn show_settings(page: Option<SettingsPage>, cx: &mut App) {
    for handle in cx.windows() {
        if handle
            .update(cx, |root, window, cx| {
                let Some(root) = root.downcast::<Root>().ok() else {
                    return false;
                };
                let Ok(settings) = root.read(cx).view().clone().downcast::<Settings>() else {
                    return false;
                };
                if let Some(page) = page {
                    settings.update(cx, |settings, cx| settings.select_page(page, cx));
                }
                window.activate_window();
                true
            })
            .unwrap_or(false)
        {
            return;
        }
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(500.), px(445.)),
            cx,
        ))),
        window_min_size: Some(size(px(430.), px(380.))),
        ..TitleBar::window_options()
    };
    if let Err(error) = open_window(options, cx, |window, cx| {
        window.set_window_title("Turbobook Settings");
        cx.new(|cx| Settings::new(page.unwrap_or(SettingsPage::Appearance), window, cx))
    }) {
        eprintln!("Turbobook settings: {error:#}");
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsPage {
    Appearance,
    LocalAgent,
}

struct Settings {
    focus: gpui_kit::FocusHandle,
    page: SettingsPage,
    executable: Entity<InputState>,
    arguments: Vec<Entity<gpui_kit::component::input::TextareaState>>,
    advanced: bool,
    notice: Option<String>,
}

impl Settings {
    fn new(page: SettingsPage, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let prefs = Preferences::current(cx);
        let (path, args) = prefs.adapter.map_or_else(Default::default, |adapter| {
            (
                adapter.executable.to_string_lossy().into_owned(),
                adapter.arguments,
            )
        });
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        Self {
            focus,
            page,
            executable: cx.new(|cx| InputState::new(window, cx).default_value(path)),
            arguments: args
                .into_iter()
                .map(|arg| Self::argument(arg, window, cx))
                .collect(),
            advanced: false,
            notice: None,
        }
    }

    fn argument(
        value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<gpui_kit::component::input::TextareaState> {
        cx.new(|cx| gpui_kit::component::input::TextareaState::new(window, cx).default_value(value))
    }

    fn set_material(&mut self, material: Material, cx: &mut Context<Self>) {
        let mut prefs = Preferences::current(cx);
        if prefs.material == material {
            return;
        }
        prefs.material = material;
        self.notice = prefs
            .save(cx)
            .err()
            .map(|e| format!("Could not save appearance. {e:#}"));
        cx.notify();
    }

    fn choose_executable(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let answer = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose Agent Executable".into()),
        });
        cx.spawn_in(window, async move |weak, cx| {
            let Ok(answer) = answer.await else { return };
            let _ = weak.update_in(cx, |this, window, cx| {
                match answer {
                    Ok(Some(paths)) => {
                        let Some(path) = paths.first() else { return };
                        if let Some(path) = path.to_str() {
                            this.executable.update(cx, |input, cx| {
                                input.set_value(path.to_owned(), window, cx)
                            });
                            this.notice = None;
                        } else {
                            this.notice =
                                Some("Choose an executable with a UTF-8 file name.".into());
                        }
                    }
                    Ok(None) => return,
                    Err(error) => {
                        this.notice = Some(format!("Could not choose an executable. {error:#}"))
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn adapter(&self, cx: &App) -> anyhow::Result<Option<AdapterConfig>> {
        let arguments = self
            .arguments
            .iter()
            .map(|input| input.read(cx).value().to_string())
            .collect();
        AdapterConfig::from_fields(self.executable.read(cx).value().as_ref(), arguments)
    }

    fn save_adapter(&mut self, cx: &mut Context<Self>) {
        let mut prefs = Preferences::current(cx);
        let result = self.adapter(cx).and_then(|adapter| {
            prefs.adapter = adapter;
            prefs.save(cx)
        });
        self.notice = Some(match result {
            Ok(()) => "Local agent settings saved.".into(),
            Err(e) => format!("Could not save local agent settings. {e:#}"),
        });
        cx.notify();
    }

    fn select_page(&mut self, page: SettingsPage, cx: &mut Context<Self>) {
        if self.page != page {
            self.page = page;
            self.notice = None;
            cx.notify();
        }
    }

    fn tab(&self, page: SettingsPage, title: &'static str, cx: &mut Context<Self>) -> Button {
        Button::new(title)
            .label(title)
            .small()
            .selected(self.page == page)
            .toggled(self.page == page)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.select_page(page, cx);
            }))
    }

    fn local_agent(&self, colors: Colors, cx: &mut Context<Self>) -> Div {
        let mut form = div()
            .flex()
            .flex_col()
            .gap_2()
            .child("Agent executable")
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .child(Input::new(&self.executable).aria_label("Agent executable")),
                    )
                    .child(
                        Button::new("choose-agent")
                            .small()
                            .label("Choose…")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.choose_executable(window, cx)
                            })),
                    ),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(colors.muted)
                    .child("Choose a local program that supports the Agent Client Protocol (ACP)."),
            )
            .child(
                div().child(
                    Button::new("advanced-agent-options")
                        .small()
                        .label(if self.advanced {
                            "Hide advanced options"
                        } else {
                            "Show advanced options"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.advanced = !this.advanced;
                            cx.notify();
                        })),
                ),
            );
        if self.advanced {
            form = form.child("Arguments").child(
                div()
                    .text_sm()
                    .text_color(colors.muted)
                    .child("Each row is one argument. A blank row passes an empty argument."),
            );
            for (index, input) in self.arguments.iter().enumerate() {
                form = form.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div().min_w_0().flex_1().child(
                                gpui_kit::component::input::Textarea::new(input)
                                    .h(px(36.))
                                    .aria_label(format!("Argument {}", index + 1)),
                            ),
                        )
                        .child(
                            Button::new(("remove-argument", index))
                                .small()
                                .label("Remove")
                                .accessibility_label(format!("Remove argument {}", index + 1))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.arguments.remove(index);
                                    cx.notify();
                                })),
                        ),
                );
            }
            form = form.child(
                div().child(
                    Button::new("add-argument")
                        .small()
                        .label("Add argument")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.arguments
                                .push(Self::argument(String::new(), window, cx));
                            cx.notify();
                        })),
                ),
            );
        }
        form.child(
            div().mt_2().child(
                Button::new("save-adapter")
                    .small()
                    .label("Save Agent")
                    .on_click(cx.listener(|this, _, _, cx| this.save_adapter(cx))),
            ),
        )
    }
    fn choice(
        &self,
        material: Material,
        name: &'static str,
        selected: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let colors = Colors::material(material, cx);
        let miniature = div()
            .flex()
            .flex_col()
            .h(px(50.))
            .w_full()
            .border_1()
            .rounded(px(5.))
            .border_color(colors.border)
            .overflow_hidden()
            .child(
                div()
                    .h(px(12.))
                    .w_full()
                    .bg(colors.frame)
                    .border_b_1()
                    .border_color(colors.border),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .child(
                        div()
                            .flex_1()
                            .bg(colors.surface)
                            .px_2()
                            .py_1()
                            .child(div().w(px(46.)).h(px(3.)).bg(colors.muted))
                            .child(div().mt_1().w(px(32.)).h(px(3.)).bg(colors.muted)),
                    )
                    .child(
                        div()
                            .w(px(35.))
                            .bg(colors.frame)
                            .border_l_1()
                            .border_color(colors.border),
                    ),
            );
        div()
            .flex_1()
            .flex()
            .flex_col()
            .gap_1()
            .child(miniature)
            .child(
                Button::new(name)
                    .small()
                    .label(name)
                    .selected(selected)
                    .toggled(selected)
                    .on_click(cx.listener(move |this, _, _, cx| this.set_material(material, cx))),
            )
    }
}

impl Render for Settings {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let material = Preferences::current(cx).material;
        let colors = Colors::from(cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .text_color(colors.foreground)
            .track_focus(&self.focus)
            .on_action(cx.listener(|_, _: &CloseNotebook, window, _| window.remove_window()))
            .child(TitleBar::new().bg(colors.frame).child("Settings"))
            .child(
                div()
                    .id("settings-content")
                    .size_full()
                    .overflow_y_scroll()
                    .p_5()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .bg(colors.frame)
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(self.tab(SettingsPage::Appearance, "Appearance", cx))
                            .child(self.tab(SettingsPage::LocalAgent, "Local Agent", cx)),
                    )
                    .child(match self.page {
                        SettingsPage::Appearance => div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .mt_2()
                            .child("Window material")
                            .child(
                                div()
                                    .flex()
                                    .gap_3()
                                    .child(self.choice(
                                        Material::Frame,
                                        "Translucent Frame",
                                        material == Material::Frame,
                                        cx,
                                    ))
                                    .child(self.choice(
                                        Material::Workspace,
                                        "Translucent Workspace",
                                        material == Material::Workspace,
                                        cx,
                                    )),
                            )
                            .children(reduced(cx).then(|| {
                                div()
                                    .text_sm()
                                    .text_color(colors.muted)
                                    .child("Reduce Transparency is on in macOS.")
                            })),
                        SettingsPage::LocalAgent => self.local_agent(colors, cx).mt_2(),
                    })
                    .children(self.notice.clone().map(|text| div().text_sm().child(text))),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::TestAppContext;
    use gpui_kit::component::ThemeMode;

    #[gpui_kit::test]
    fn existing_agent_arguments_keep_each_boundary_in_settings(cx: &mut TestAppContext) {
        let prefs: Preferences = serde_json::from_str(r#"{"material":"frame","adapter":{"executable":"/my programs/agent","arguments":["","  two words ","a\nb","--flag",""]}}"#).unwrap();
        let original = prefs.adapter.clone();
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(prefs);
        });
        let window = cx.open_window(size(px(500.), px(445.)), |window, cx| {
            Settings::new(SettingsPage::Appearance, window, cx)
        });
        window
            .update(cx, |settings, _, cx| {
                assert!(!settings.advanced);
                assert_eq!(settings.adapter(cx).unwrap(), original);
                settings.arguments.clear();
                assert_eq!(
                    settings.adapter(cx).unwrap().unwrap().arguments,
                    Vec::<String>::new()
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn sidebar_starts_closed_at_both_layout_widths(cx: &mut TestAppContext) {
        for (width, expected) in [(899., false), (900., true)] {
            let window = cx.open_window(size(px(width), px(600.)), |_, _| Empty);
            window
                .update(cx, |_, window, _| {
                    let mut shell = Shell::default();
                    assert!(!shell.pane_open);
                    assert_eq!(Shell::pane_pinned(window), expected);
                    shell.pane_open = true;
                    assert!(shell.pane_open);
                })
                .unwrap();
        }
    }

    struct Empty;
    impl Render for Empty {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    #[gpui_kit::test]
    fn system_theme_and_reduce_transparency_apply_to_both_materials(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            for mode in [ThemeMode::Light, ThemeMode::Dark] {
                Theme::change(mode, None, cx);
                cx.set_global(ReduceTransparency(false));
                let frame = Colors::material(Material::Frame, cx);
                let workspace = Colors::material(Material::Workspace, cx);
                assert_eq!(frame.surface.a, 1.);
                assert!(frame.frame.a < 1.);
                assert!(workspace.surface.a < 1.);
                assert_eq!(frame.background.a, 1.);
                assert_eq!(workspace.background.a, 1.);
                assert_eq!(
                    frame.foreground.l > frame.surface.l,
                    mode == ThemeMode::Dark
                );

                cx.set_global(ReduceTransparency(true));
                for material in [Material::Frame, Material::Workspace] {
                    let colors = Colors::material(material, cx);
                    assert_eq!((colors.surface.a, colors.frame.a), (1., 1.));
                }
                assert_eq!(native_background(cx), WindowBackgroundAppearance::Opaque);
            }
        });
    }
}
