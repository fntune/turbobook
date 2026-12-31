mod connections;
use crate::{
    CloseNotebook,
    preferences::{
        AdapterConfig, AgentSide, DEFAULT_FONT_SIZE, EditingMode, FontSize, MAX_FONT_SIZE,
        MIN_FONT_SIZE, Material, Preferences, ThemePreference, WorkspaceOpacity,
        current_lsp_backend,
    },
};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, Div, Entity, Global, Hsla, IntoElement,
    ParentElement as _, Render, Styled as _, Window, WindowBackgroundAppearance, WindowBounds,
    WindowOptions,
    base::Root,
    component::{
        ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, Theme, ThemeMode,
        TitleBar,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        input::{Input, InputState},
        slider::{Slider, SliderEvent, SliderState},
    },
    div, px, rgb, size, transparent_black,
};
use gpui_kit::{
    InteractiveElement as _, StatefulInteractiveElement as _, prelude::FluentBuilder as _,
};
use turbobook::lsp::LspBackend;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PaneTab {
    #[default]
    Threads,
    Activity,
    Vars,
    Data,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum NavigatorTab {
    #[default]
    Projects,
    Outline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SidebarResize {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ChromeState {
    pub navigator_open: bool,
    pub navigator_tab: NavigatorTab,
    pub pane_open: bool,
    pub pane_tab: PaneTab,
    pub left_width: f32,
    pub right_width: f32,
}

impl Default for ChromeState {
    fn default() -> Self {
        Self {
            navigator_open: false,
            navigator_tab: NavigatorTab::default(),
            pane_open: false,
            pane_tab: PaneTab::default(),
            left_width: crate::workspace_state::DEFAULT_LEFT_WIDTH,
            right_width: crate::workspace_state::DEFAULT_RIGHT_WIDTH,
        }
    }
}

pub(crate) struct Shell {
    pub pane_open: bool,
    pub pane_focus: Option<gpui_kit::FocusHandle>,
    pub pane_return_focus: Option<gpui_kit::FocusHandle>,
    pub tab: PaneTab,
    pub navigator_tab: NavigatorTab,
    pub left_width: f32,
    pub right_width: f32,
    pub resizing: Option<SidebarResize>,
    pub selected_run: Option<String>,
}

impl Default for Shell {
    fn default() -> Self {
        Self {
            pane_open: false,
            pane_focus: None,
            pane_return_focus: None,
            tab: PaneTab::default(),
            navigator_tab: NavigatorTab::default(),
            left_width: crate::workspace_state::DEFAULT_LEFT_WIDTH,
            right_width: crate::workspace_state::DEFAULT_RIGHT_WIDTH,
            resizing: None,
            selected_run: None,
        }
    }
}

impl Shell {
    pub fn navigator_pinned(window: &Window) -> bool {
        window.viewport_size().width >= px(1100.)
    }

    pub fn pane_pinned(window: &Window) -> bool {
        window.viewport_size().width >= px(900.)
    }

    pub fn effective_left_width(&self) -> gpui_kit::Pixels {
        px(crate::workspace_state::clamp_left_width(self.left_width))
    }

    pub fn effective_right_width(&self, window: &Window) -> gpui_kit::Pixels {
        let clamped = crate::workspace_state::clamp_right_width(self.right_width);
        if Self::navigator_pinned(window) {
            px(clamped)
        } else if !Self::pane_pinned(window) {
            (window.viewport_size().width * 0.60)
                .clamp(px(crate::workspace_state::MIN_RIGHT_WIDTH), px(clamped))
        } else {
            (window.viewport_size().width * 0.34).clamp(px(255.), px(clamped))
        }
    }
}

pub(crate) const PANE_HEADER_HEIGHT: f32 = 36.;
pub(crate) const PANE_INSET: f32 = 12.;

pub(crate) fn agent_text_size(base: f32, cx: &App) -> gpui_kit::Pixels {
    let default = f32::from(DEFAULT_FONT_SIZE);
    let zoom = (f32::from(FontSize::current(cx).points()) - default) / default;
    px(base * (1. + 0.6 * zoom))
}

struct ReduceTransparency(bool);
impl Global for ReduceTransparency {}

fn reduced(cx: &App) -> bool {
    cx.try_global::<ReduceTransparency>()
        .is_some_and(|setting| setting.0)
}

pub(crate) fn init(cx: &mut App) {
    #[cfg(target_os = "macos")]
    observe_accessibility(cx);
    apply_theme_preference(ThemePreference::current(cx), cx);
    init_material(cx);
}

fn apply_theme_preference(preference: ThemePreference, cx: &mut App) {
    match preference {
        ThemePreference::System => Theme::sync_system_appearance(None, cx),
        ThemePreference::Light => Theme::change(ThemeMode::Light, None, cx),
        ThemePreference::Dark => Theme::change(ThemeMode::Dark, None, cx),
    }
}

fn init_material(cx: &mut App) {
    let initial_theme = ThemePreference::current(cx);
    if initial_theme != ThemePreference::System {
        apply_theme_preference(initial_theme, cx);
    }
    apply_theme(cx);
    let mut previous = (Material::current(cx), initial_theme, FontSize::current(cx));
    cx.observe_global::<Preferences>(move |cx| {
        let current = (
            Material::current(cx),
            ThemePreference::current(cx),
            FontSize::current(cx),
        );
        if current != previous {
            let theme_changed = current.1 != previous.1;
            previous = current;
            if theme_changed {
                apply_theme_preference(current.1, cx);
            }
            apply_theme(cx);
        }
    })
    .detach();
    cx.observe_global::<ReduceTransparency>(apply_theme)
        .detach();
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
                    if ThemePreference::current(cx) != ThemePreference::System {
                        return;
                    }
                    let dark = matches!(
                        window.appearance(),
                        gpui_kit::WindowAppearance::Dark | gpui_kit::WindowAppearance::VibrantDark
                    );
                    if dark != cx.theme().is_dark() {
                        Theme::sync_system_appearance(Some(window), cx);
                        apply_theme(cx);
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
    pub dark: bool,
    pub surface: Hsla,
    pub frame: Hsla,
    pub overlay: Hsla,
    pub foreground: Hsla,
    pub muted: Hsla,
    pub panel: Hsla,
    pub border: Hsla,
    pub accent: Hsla,
    pub success: Hsla,
    pub warning: Hsla,
    pub danger: Hsla,
}

impl Colors {
    pub fn from(cx: &App) -> Self {
        Self::material(Material::current(cx), cx)
    }

    /// Translucent foreground ink, matching MonoCode's `content(alpha)` system.
    pub fn ink(self, alpha: f32) -> Hsla {
        self.foreground.opacity(alpha)
    }

    /// Structural outer/panel hairline separator (MonoCode `--color-stroke`).
    pub fn stroke(self) -> Hsla {
        self.ink(if self.dark { 0.08 } else { 0.09 })
    }

    /// Quiet inner divider between code and output or grouped rows.
    pub fn hairline(self) -> Hsla {
        self.ink(if self.dark { 0.05 } else { 0.06 })
    }

    /// Elevated card surface for code cells and settings groups.
    pub fn card_fill(self, active: bool) -> Hsla {
        if self.dark {
            self.ink(if active { 0.05 } else { 0.028 })
        } else {
            let lift = if active { 0.14 } else { 0.06 };
            Hsla::from(rgb(0xffffff)).opacity((self.surface.a + lift).clamp(0.18, 1.))
        }
    }

    /// Translucent plate fill for titlebar pills, segmented tracks, and active rows.
    pub fn plate_fill(self, active: bool) -> Hsla {
        self.ink(if active { 0.10 } else { 0.05 })
    }

    fn material(material: Material, cx: &App) -> Self {
        let dark = cx.theme().is_dark();
        let color = |light, night| Hsla::from(rgb(if dark { night } else { light }));
        let paper = color(0xfafafc, 0x16191f);
        let chrome = color(0xe7edf5, 0x0c1017);
        let foreground = color(0x1c2028, 0xf2f4fa);
        let reduce = reduced(cx);
        let workspace = material == Material::Workspace && !reduce;
        let explicit = workspace
            .then(|| {
                OpacityPreview::value(cx).or_else(|| {
                    cx.try_global::<Preferences>()
                        .and_then(|p| p.workspace_opacity)
                })
            })
            .flatten();
        let tint = f32::from(
            explicit
                .unwrap_or_else(|| WorkspaceOpacity::for_mode(dark))
                .percent(),
        ) / 100.;
        // A manual opacity applies to the entire window, including both sidebars.
        let frame_alpha = if reduce {
            1.
        } else if explicit.is_some() {
            tint
        } else if dark {
            0.71
        } else {
            0.78
        };
        Self {
            dark,
            surface: paper.opacity(if workspace { tint } else { 1. }),
            frame: chrome.opacity(frame_alpha),
            // Floating panes and dialogs cover other text in the same window.
            overlay: color(0xffffff, 0x242830).opacity(if workspace { 0.993 } else { 1. }),
            foreground,
            muted: color(0x5c6470, 0xaab3c2),
            panel: if workspace {
                let boost = (1.0 - tint).clamp(0.0, 1.0) * 0.14;
                foreground.opacity((if dark { 0.07 } else { 0.06 }) + boost)
            } else {
                color(0xf1f1f3, 0x1e1e21)
            },
            border: foreground.opacity(if dark { 0.10 } else { 0.11 }),
            accent: color(0x0066d7, 0x64aeff),
            success: color(0x15803d, 0x6ee7b7),
            warning: color(0xb45309, 0xffb900),
            danger: color(0xb91c1c, 0xf87171),
        }
    }
}

struct OpacityPreview(Option<WorkspaceOpacity>);
impl Global for OpacityPreview {}

impl OpacityPreview {
    fn value(cx: &App) -> Option<WorkspaceOpacity> {
        cx.try_global::<Self>().and_then(|preview| preview.0)
    }

    fn set(value: Option<WorkspaceOpacity>, cx: &mut App) {
        if Self::value(cx) != value {
            cx.set_global(Self(value));
            cx.refresh_windows();
        }
    }
}

impl WorkspaceOpacity {
    fn current(cx: &App) -> Self {
        cx.try_global::<Preferences>()
            .and_then(|prefs| prefs.workspace_opacity)
            .unwrap_or_else(|| Self::for_mode(cx.theme().is_dark()))
    }
}

impl Material {
    fn current(cx: &App) -> Self {
        cx.try_global::<Preferences>()
            .map_or_else(Self::default, |prefs| prefs.material)
    }
}

// The editor and table paint their own backgrounds inside a workspace region.
fn apply_theme(cx: &mut App) {
    let colors = Colors::from(cx);
    let font_size = FontSize::current(cx).px();
    let nested = if !reduced(cx) && Material::current(cx) == Material::Workspace {
        transparent_black()
    } else {
        colors.surface
    };
    Theme::update(cx, |theme| {
        theme.background = colors.overlay;
        theme.foreground = colors.foreground;
        theme.muted_foreground = colors.muted;
        theme.accent = colors.accent.opacity(if colors.dark { 0.20 } else { 0.12 });
        theme.ring = colors.accent.opacity(0.55);
        theme.radius = px(7.);
        theme.radius_lg = px(12.);
        theme.primary = rgb(if colors.dark { 0x0866cf } else { 0x0064d7 }).into();
        theme.primary_foreground = rgb(0xffffff).into();
        theme.switch_thumb = theme.primary_foreground;
        theme.switch = colors.ink(if colors.dark { 0.26 } else { 0.38 });
        theme.primary_hover = rgb(0x005abc).into();
        theme.primary_active = rgb(0x004fa7).into();
        theme.button_primary = theme.primary;
        theme.button_primary_hover = theme.primary_hover;
        theme.button_primary_active = theme.primary_active;
        theme.button_primary_foreground = theme.primary_foreground;
        theme.mono_font_size = font_size;
        theme.table = nested;
        theme.table_even = colors.ink(if colors.dark { 0.025 } else { 0.022 });
        theme.table_head = colors.ink(if colors.dark { 0.05 } else { 0.04 });
        theme.table_foot = colors.ink(if colors.dark { 0.04 } else { 0.03 });
        theme.table_hover = colors.ink(0.06);
        let editor = &mut std::sync::Arc::make_mut(&mut theme.highlight_theme).style;
        editor.editor_background = Some(nested);
        // Wrapped source cannot scroll beneath the line numbers.
        editor.editor_gutter_background = Some(nested);
        editor.editor_active_line = Some(colors.ink(if colors.dark { 0.02 } else { 0.016 }));
    });
}

pub(crate) fn open_settings(cx: &mut App) {
    show_settings(None, cx);
}

pub(crate) fn open_agent_settings(cx: &mut App) {
    show_settings(Some(SettingsPage::LocalAgent), cx);
}

pub(crate) fn open_colab_settings(cx: &mut App) {
    show_settings(Some(SettingsPage::Colab), cx);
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
    Editor,
    LocalAgent,
    Colab,
    Privacy,
}

#[derive(Default)]
enum RuntimeList {
    #[default]
    Unchecked,
    Checking,
    Failed(String),
    Ready {
        checked: chrono::DateTime<chrono::Local>,
        rows: Vec<turbobook::colab::ColabRuntime>,
    },
}

impl RuntimeList {
    fn from_response(result: anyhow::Result<Vec<turbobook::colab::ColabRuntime>>) -> Self {
        match result {
            Ok(rows) => Self::Ready {
                checked: chrono::Local::now(),
                rows,
            },
            Err(error) => Self::Failed(format!("{error:#}")),
        }
    }

    fn caption(&self) -> String {
        match self {
            Self::Unchecked => "Active runtimes · Not checked".into(),
            Self::Checking => "Checking active runtimes…".into(),
            Self::Failed(reason) => {
                format!("Could not check active runtimes. {reason} Select Refresh to retry.")
            }
            Self::Ready { checked, rows } => format!(
                "Active runtimes ({}) · Checked {}",
                rows.len(),
                checked.format("%d %b %H:%M:%S")
            ),
        }
    }
}

struct Settings {
    #[cfg_attr(feature = "mac-app-store", allow(dead_code))]
    connections: connections::Connections,
    focus: gpui_kit::FocusHandle,
    page: SettingsPage,
    opacity: Entity<SliderState>,
    saved_opacity: WorkspaceOpacity,
    opacity_pressed: bool,
    #[cfg_attr(feature = "mac-app-store", allow(dead_code))]
    executable: Entity<InputState>,
    #[cfg_attr(feature = "mac-app-store", allow(dead_code))]
    arguments: Vec<Entity<gpui_kit::component::input::TextareaState>>,
    #[cfg_attr(feature = "mac-app-store", allow(dead_code))]
    advanced: bool,
    colab_auth: Option<turbobook::colab::ColabAuthStatus>,
    colab_runtimes: RuntimeList,
    colab_refresh: Option<gpui_kit::Task<()>>,
    colab_busy: bool,
    analytics: Option<turbobook::analytics::Status>,
    privacy_refresh: Option<gpui_kit::Task<()>>,
    notice: Option<String>,
}

impl Settings {
    fn new(page: SettingsPage, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let prefs = Preferences::current(cx);
        let saved_opacity = WorkspaceOpacity::current(cx);
        let opacity =
            cx.new(|_| SliderState::new().default_value(f32::from(saved_opacity.percent())));
        cx.subscribe_in(&opacity, window, Self::change_opacity)
            .detach();
        cx.on_release(|_, cx| OpacityPreview::set(None, cx))
            .detach();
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
            opacity,
            saved_opacity,
            opacity_pressed: false,
            connections: connections::Connections::new(prefs.remote, window, cx),
            executable: cx.new(|cx| InputState::new(window, cx).default_value(path)),
            arguments: args
                .into_iter()
                .map(|arg| Self::argument(arg, window, cx))
                .collect(),
            advanced: false,
            colab_auth: None,
            colab_runtimes: RuntimeList::Unchecked,
            colab_refresh: None,
            colab_busy: false,
            analytics: None,
            privacy_refresh: None,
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
        self.notice = match prefs.save(cx) {
            Ok(outcome) => outcome.into_durability_warning(),
            Err(e) => Some(format!("Could not save appearance. {e:#}")),
        };
        cx.notify();
    }

    fn set_theme(&mut self, theme: ThemePreference, cx: &mut Context<Self>) {
        let mut prefs = Preferences::current(cx);
        if prefs.theme == theme {
            return;
        }
        prefs.theme = theme;
        self.notice = match prefs.save(cx) {
            Ok(outcome) => outcome.into_durability_warning(),
            Err(e) => Some(format!("Could not save theme. {e:#}")),
        };
        cx.notify();
    }

    fn set_font_size(&mut self, size: FontSize, cx: &mut Context<Self>) {
        let mut prefs = Preferences::current(cx);
        let next = (size.points() != DEFAULT_FONT_SIZE).then_some(size);
        if prefs.font_size == next {
            return;
        }
        prefs.font_size = next;
        self.notice = match prefs.save(cx) {
            Ok(outcome) => outcome.into_durability_warning(),
            Err(e) => Some(format!("Could not save font size. {e:#}")),
        };
        cx.notify();
    }

    fn set_editing_mode(&mut self, mode: EditingMode, cx: &mut Context<Self>) {
        let mut prefs = Preferences::current(cx);
        if prefs.editing_mode == mode {
            return;
        }
        prefs.editing_mode = mode;
        self.notice = match prefs.save(cx) {
            Ok(outcome) => outcome.into_durability_warning(),
            Err(error) => {
                eprintln!("Could not save editing preferences: {error:#}");
                Some("Could not save the editing preference.".into())
            }
        };
        cx.notify();
    }

    fn set_lsp_backend(&mut self, backend: LspBackend, cx: &mut Context<Self>) {
        let mut prefs = Preferences::current(cx);
        if prefs.lsp_backend == backend {
            return;
        }
        prefs.lsp_backend = backend;
        self.notice = match prefs.save(cx) {
            Ok(outcome) => outcome.into_durability_warning(),
            Err(error) => {
                eprintln!("Could not save LSP preference: {error:#}");
                Some("Could not save the Python LSP setting.".into())
            }
        };
        cx.notify();
    }

    #[cfg_attr(feature = "mac-app-store", allow(dead_code))]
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
                        this.notice = Some(crate::connection::explain(
                            turbobook::feedback::Action::ChooseFile,
                            &error,
                        ))
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    #[cfg_attr(feature = "mac-app-store", allow(dead_code))]
    fn adapter(&self, cx: &App) -> anyhow::Result<Option<AdapterConfig>> {
        let arguments = self
            .arguments
            .iter()
            .map(|input| input.read(cx).value().to_string())
            .collect();
        AdapterConfig::from_fields(self.executable.read(cx).value().as_ref(), arguments)
    }

    #[cfg_attr(feature = "mac-app-store", allow(dead_code))]
    fn save_adapter(&mut self, cx: &mut Context<Self>) {
        let mut prefs = Preferences::current(cx);
        let result = self.adapter(cx).and_then(|adapter| {
            prefs.adapter = adapter;
            prefs.default_cli = None;
            prefs.save(cx)
        });
        self.notice = Some(match result {
            Ok(crate::preferences::PersistOutcome::Synced) => "Local agent settings saved.".into(),
            Ok(crate::preferences::PersistOutcome::ReplacedWithoutDirSync(warning)) => warning,
            Err(e) => format!("Could not save local agent settings. {e:#}"),
        });
        cx.notify();
    }

    fn select_page(&mut self, page: SettingsPage, cx: &mut Context<Self>) {
        if self.page != page {
            self.page = page;
            self.notice = None;
            self.privacy_refresh = None;
            if page == SettingsPage::Privacy {
                self.update_analytics(turbobook::analytics::status());
                // The CLI can change consent while the Privacy tab is visible.
                let executor = cx.background_executor().clone();
                self.privacy_refresh = Some(cx.spawn(async move |weak, cx| {
                    loop {
                        executor.timer(std::time::Duration::from_secs(1)).await;
                        if weak
                            .update(cx, |this, cx| {
                                if this.update_analytics(turbobook::analytics::status()) {
                                    cx.notify();
                                }
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                }));
            }
            cx.notify();
        }
    }

    fn update_analytics(&mut self, result: anyhow::Result<turbobook::analytics::Status>) -> bool {
        let (status, notice) = match result {
            Ok(status) => (Some(status), None),
            Err(error) => (
                None,
                Some(format!("Could not access the analytics setting. {error}")),
            ),
        };
        if self.analytics == status && self.notice == notice {
            return false;
        }
        self.analytics = status;
        self.notice = notice;
        true
    }

    fn privacy(&self, colors: Colors, cx: &mut Context<Self>) -> Div {
        let enabled = self.analytics.is_some_and(|status| status.enabled);
        let explain = match self.analytics {
            None => "You can clear saved consent and try again.",
            Some(status) if status.do_not_track => {
                "DO_NOT_TRACK is set. This process cannot send events."
            }
            Some(status) if !status.available => "This build has no analytics destination.",
            Some(status) if status.active => {
                "On for new sessions. Turn off to stop future requests."
            }
            Some(_) => "Off for new sessions.",
        };
        let reset = self.analytics.is_none();
        let label = if reset {
            "Clear consent"
        } else if enabled {
            "Turn off"
        } else {
            "Turn on"
        };
        let blocked = self
            .analytics
            .is_some_and(|s| !s.enabled && (!s.available || s.do_not_track));
        div()
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .rounded(px(10.)).border_1()
            .border_color(colors.stroke())
            .bg(colors.card_fill(false))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_sm().child("Share usage with PostHog"))
                    .child(
                        Button::new("analytics-consent")
                            .small()
                            .label(label)
                            .disabled(blocked)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.update_analytics(turbobook::analytics::set_enabled(!reset && !enabled));
                                cx.notify();
                            })),
                    ),
            )
            .child(div().text_xs().child(explain))
            .child(div().text_xs().text_color(colors.muted).child(
                "Count sessions and successful notebook cell runs in the Mac app and terminal. PostHog receives a new random ID for each session, the product, version, build type and event time.",
            ))
            .child(div().text_xs().text_color(colors.muted).child(
                "Turbobook excludes notebook content, file names, prompts and credentials. PostHog receives your network address when you connect.",
            ))
    }

    fn refresh_colab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.colab_busy = true;
        self.colab_runtimes = RuntimeList::Checking;
        cx.notify();
        let bg = cx.background_executor().spawn(async move {
            match turbobook::colab::auth_status(None) {
                Ok(status) if status.authenticated => (
                    Some(status),
                    RuntimeList::from_response(turbobook::colab::list_runtimes(None)),
                ),
                Ok(status) => {
                    let reason = status
                        .error
                        .clone()
                        .unwrap_or_else(|| "Sign in to Google Colab first.".into());
                    (Some(status), RuntimeList::Failed(reason))
                }
                Err(error) => (None, RuntimeList::Failed(format!("{error:#}"))),
            }
        });
        // Replacing the task cancels an older response after credentials change.
        self.colab_refresh = Some(cx.spawn_in(window, async move |weak, cx| {
            let (auth, runtimes) = bg.await;
            let _ = weak.update_in(cx, |this, _, cx| {
                this.colab_busy = false;
                this.colab_auth = auth;
                this.colab_runtimes = runtimes;
                cx.notify();
            });
        }));
    }

    fn import_colab_oauth(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pick = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose Google Desktop OAuth JSON".into()),
        });
        cx.spawn_in(window, async move |weak, cx| {
            let Ok(Ok(Some(paths))) = pick.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = weak.update_in(cx, |this, window, cx| {
                match turbobook::colab::import_oauth_client_json(&path) {
                    Ok(dest) => {
                        this.notice = Some(format!("Imported OAuth client to {}", dest.display()));
                        this.refresh_colab(window, cx);
                    }
                    Err(err) => {
                        this.notice = Some(format!("Invalid OAuth JSON: {err:#}"));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn sign_in_colab_oauth(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.colab_busy = true;
        self.notice = Some("Opening Google sign-in in browser…".into());
        cx.notify();
        let bg = cx
            .background_executor()
            .spawn(async move { turbobook::colab::auth_oauth_login(None) });
        cx.spawn_in(window, async move |weak, cx| {
            let result = bg.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                this.colab_busy = false;
                match result {
                    Ok(_) => {
                        this.notice = Some("Signed in to Google Colab.".into());
                        this.refresh_colab(window, cx);
                    }
                    Err(err) => {
                        this.notice = Some(format!("OAuth sign-in failed: {err:#}"));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn sign_out_colab_oauth(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.colab_busy {
            return;
        }
        self.colab_busy = true;
        self.notice = Some("Signing out of Google Colab…".into());
        cx.notify();
        let bg = cx
            .background_executor()
            .spawn(async move { turbobook::colab::auth_logout(None) });
        cx.spawn_in(window, async move |weak, cx| {
            let result = bg.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                this.colab_busy = false;
                match result {
                    Ok(_) => {
                        this.notice = Some("Cleared stored Turbobook OAuth token.".into());
                        this.refresh_colab(window, cx);
                    }
                    Err(err) => {
                        this.notice = Some(format!("Sign out failed: {err:#}"));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn terminate_settings_runtime(
        &mut self,
        runtime_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.colab_busy {
            return;
        }
        self.colab_busy = true;
        self.notice = Some(format!("Terminating {runtime_name}…"));
        cx.notify();
        let bg = cx
            .background_executor()
            .spawn(async move { turbobook::colab::delete_runtime(None, &runtime_name) });
        cx.spawn_in(window, async move |weak, cx| {
            let result = bg.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                this.colab_busy = false;
                match result {
                    Ok(deleted) => {
                        this.notice = Some(format!("Terminated {deleted}"));
                        this.refresh_colab(window, cx);
                    }
                    Err(err) => {
                        this.notice = Some(format!("Terminate failed: {err:#}"));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn colab_settings(&self, colors: Colors, cx: &mut Context<Self>) -> Div {
        let prefs = Preferences::current(cx);
        let mono = cx.theme().mono_font_family.clone();
        let authenticated = self.colab_auth.as_ref().is_some_and(|a| a.authenticated);
        let source_label = self
            .colab_auth
            .as_ref()
            .and_then(|a| a.source.clone())
            .unwrap_or_else(|| {
                if self.colab_auth.is_none() {
                    "Click Refresh to check credentials".into()
                } else {
                    "Not signed in".into()
                }
            });
        let custom_oauth_ready = self
            .colab_auth
            .as_ref()
            .is_some_and(|a| a.custom_oauth_configured);
        let is_tb_oauth =
            self.colab_auth.as_ref().and_then(|a| a.source.as_deref()) == Some("turbobook-oauth");

        let cred_card = div()
            .flex()
            .flex_col()
            .gap_2()
            .px_3()
            .py_2()
            .rounded(px(10.))
            .border_1()
            .border_color(colors.stroke())
            .bg(colors.card_fill(false))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(div().size(px(7.)).rounded_full().bg(if authenticated {
                                colors.success
                            } else {
                                colors.warning
                            }))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(colors.foreground)
                                    .child(source_label),
                            ),
                    )
                    .child(
                        Button::new("colab-refresh")
                            .small()
                            .ghost()
                            .rounded(px(10.))
                            .border_1()
                            .border_color(colors.stroke())
                            .disabled(self.colab_busy)
                            .label(if self.colab_busy { "…" } else { "Refresh" })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.refresh_colab(window, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(6.))
                    .child(
                        Button::new("colab-copy-gcloud")
                            .small()
                            .ghost()
                            .rounded(px(10.))
                            .border_1()
                            .border_color(colors.stroke())
                            .label("Copy gcloud auth cmd")
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                                    turbobook::colab::GCLOUD_AUTH_COMMAND.to_owned(),
                                ));
                                this.notice = Some("Copied gcloud login command.".into());
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("colab-import-oauth")
                            .small()
                            .ghost()
                            .rounded(px(10.))
                            .border_1()
                            .border_color(colors.stroke())
                            .label("Import OAuth JSON…")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.import_colab_oauth(window, cx);
                            })),
                    )
                    .when(custom_oauth_ready, |row| {
                        row.child(
                            Button::new("colab-oauth-login")
                                .small()
                                .disabled(self.colab_busy)
                                .label("Sign in (OAuth)")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.sign_in_colab_oauth(window, cx);
                                })),
                        )
                    })
                    .when(is_tb_oauth, |row| {
                        row.child(
                            Button::new("colab-oauth-logout")
                                .small()
                                .ghost()
                                .rounded(px(10.))
                                .border_1()
                                .border_color(colors.stroke())
                                .disabled(self.colab_busy)
                                .label("Sign out")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.sign_out_colab_oauth(window, cx);
                                })),
                        )
                    }),
            );

        let mut accel_bar = div()
            .id("colab-accelerators")
            .role(gpui_kit::Role::Group)
            .aria_label("Default Colab accelerator")
            .flex()
            .flex_wrap()
            .gap(px(2.))
            .p(px(2.))
            .bg(colors.ink(0.04))
            .rounded(px(10.))
            .border_1()
            .border_color(colors.stroke());
        for accel in ["CPU", "T4", "L4", "A100", "H100", "TPU"] {
            let selected = prefs.default_colab_accelerator.eq_ignore_ascii_case(accel);
            accel_bar = accel_bar.child(
                Button::new(gpui_kit::ElementId::from(format!("colab-accel-{accel}")))
                    .small()
                    .ghost()
                    .toggled(selected)
                    .selected(selected)
                    .accessibility_label(format!("Colab accelerator {accel}"))
                    .h(px(22.))
                    .px(px(8.))
                    .font_family(mono.clone())
                    .text_size(px(11.))
                    .text_color(if selected {
                        colors.foreground
                    } else {
                        colors.muted
                    })
                    .when(selected, |d| d.bg(colors.plate_fill(true)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if selected {
                            return;
                        }
                        let mut next = Preferences::current(cx);
                        next.default_colab_accelerator = accel.to_owned();
                        match next.save(cx) {
                            Ok(outcome) => this.notice = outcome.into_durability_warning(),
                            Err(err) => this.notice = Some(err.to_string()),
                        }
                        cx.notify();
                    }))
                    .child(accel),
            );
        }

        let high_mem = prefs.colab_high_mem;
        let runtime_card = div()
            .flex()
            .flex_col()
            .gap_2()
            .px_3()
            .py_2()
            .rounded(px(10.))
            .border_1()
            .border_color(colors.stroke())
            .bg(colors.card_fill(false))
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(colors.foreground)
                    .child("Default accelerator"),
            )
            .child(accel_bar)
            .child(
                Checkbox::new("colab-high-mem-toggle")
                    .small()
                    .label("High-RAM runtime shape")
                    .checked(high_mem)
                    .on_change(cx.listener(|this, checked, _, cx| {
                        let mut next = Preferences::current(cx);
                        next.colab_high_mem = *checked;
                        match next.save(cx) {
                            Ok(outcome) => this.notice = outcome.into_durability_warning(),
                            Err(err) => this.notice = Some(err.to_string()),
                        }
                        cx.notify();
                    })),
            );

        let caption = self.colab_runtimes.caption();
        let mut active_card = div()
            .flex()
            .flex_col()
            .gap_1()
            .px_3()
            .py_2()
            .rounded(px(10.))
            .border_1()
            .border_color(colors.stroke())
            .bg(colors.card_fill(false))
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(colors.foreground)
                    .id("colab-list-summary")
                    .role(gpui_kit::Role::Label)
                    .aria_label(caption.clone())
                    .child(caption),
            );
        if let RuntimeList::Ready { rows, .. } = &self.colab_runtimes {
            for (idx, rt) in rows.iter().enumerate() {
                let rt_name = rt.name.clone();
                active_card = active_card.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .py(px(3.))
                        .border_t_1()
                        .border_color(colors.hairline())
                        .child(
                            div()
                                .font_family(mono.clone())
                                .text_size(px(11.))
                                .text_color(colors.foreground)
                                .child(format!("{} · {}", rt.label(), rt.short_id())),
                        )
                        .child(
                            Button::new(("colab-term", idx))
                                .small()
                                .ghost()
                                .rounded(px(10.))
                                .border_1()
                                .border_color(colors.danger.opacity(0.5))
                                .disabled(self.colab_busy)
                                .label("Terminate")
                                .accessibility_label(format!("Terminate {}", rt.short_id()))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.terminate_settings_runtime(rt_name.clone(), window, cx);
                                })),
                        ),
                );
            }
        }

        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(cred_card)
            .child(runtime_card)
            .child(active_card)
    }

    fn tab(&self, page: SettingsPage, title: &'static str, cx: &mut Context<Self>) -> Button {
        Button::new(title)
            .label(title)
            .small()
            .ghost()
            .when(self.page == page, |b| {
                b.bg(Colors::from(cx).plate_fill(true))
            })
            .selected(self.page == page)
            .toggled(self.page == page)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.select_page(page, cx);
            }))
    }

    #[cfg_attr(feature = "mac-app-store", allow(dead_code))]
    fn local_agent(&self, colors: Colors, cx: &mut Context<Self>) -> Div {
        let mut form = div()
            .flex()
            .flex_col()
            .gap_2()
            .child("Coding agent program")
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div().min_w_0().flex_1().child(
                            Input::new(&self.executable)
                                .bg(colors.panel)
                                .aria_label("Coding agent program"),
                        ),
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
            .child(div().text_sm().text_color(colors.muted).child(
                "Custom ACP programs run with your account permissions. Only choose a program you trust.",
            ))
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
            form = form.child("Launch arguments").child(
                div()
                    .text_sm()
                    .text_color(colors.muted)
                    .child("Use an agent that supports the Agent Client Protocol (ACP). Enter one launch argument per row. A blank row passes an empty argument."),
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
                                    .bg(colors.panel)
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
                    .label("Save agent settings")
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
        let preview = Colors::material(material, cx);
        let current = Colors::from(cx);
        let miniature = div()
            .flex()
            .flex_col()
            .h(px(46.))
            .w_full()
            .rounded(px(10.))
            .border_1()
            .border_color(if selected {
                current.accent.opacity(0.65)
            } else {
                current.stroke()
            })
            .overflow_hidden()
            .child(
                div()
                    .h(px(11.))
                    .rounded_t(px(9.))
                    .w_full()
                    .bg(preview.frame)
                    .border_b_1()
                    .border_color(preview.stroke()),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .child(
                        div()
                            .flex_1()
                            .rounded_bl(px(9.))
                            .bg(preview.surface)
                            .px_2()
                            .py_1()
                            .child(div().w(px(44.)).h(px(3.)).bg(preview.ink(0.35)))
                            .child(div().mt_1().w(px(30.)).h(px(3.)).bg(preview.ink(0.2))),
                    )
                    .child(
                        div()
                            .w(px(34.))
                            .rounded_br(px(9.))
                            .bg(preview.frame)
                            .border_l_1()
                            .border_color(preview.stroke()),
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

    fn change_opacity(
        &mut self,
        slider: &Entity<SliderState>,
        event: &SliderEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if reduced(cx) || Material::current(cx) != Material::Workspace {
            return;
        }
        let (SliderEvent::Change(value) | SliderEvent::Release(value)) = event;
        let opacity =
            WorkspaceOpacity::try_from(value.end() as u8).expect("slider uses 0–100 percent");
        if matches!(event, SliderEvent::Change(_)) && self.opacity_pressed {
            OpacityPreview::set(Some(opacity), cx);
            return;
        }
        if opacity != WorkspaceOpacity::current(cx) {
            let mut prefs = Preferences::current(cx);
            prefs.workspace_opacity = Some(opacity);
            self.notice = match prefs.save(cx) {
                Ok(outcome) => outcome.into_durability_warning(),
                Err(error) => {
                    let saved = f32::from(WorkspaceOpacity::current(cx).percent());
                    slider.update(cx, |slider, cx| slider.set_value(saved, window, cx));
                    Some(format!("Could not save opacity. {error:#}"))
                }
            };
            cx.notify();
        }
        OpacityPreview::set(None, cx);
    }

    fn opacity_control(&self, colors: Colors, cx: &mut Context<Self>) -> Div {
        let disabled = reduced(cx);
        let ring = cx.theme().ring;
        div()
            .flex()
            .flex_col()
            .gap_1()
            .pt_2()
            .border_t_1()
            .border_color(colors.hairline())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .child(
                        div()
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(colors.foreground)
                            .child("Background opacity"),
                    )
                    .child(
                        div()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(colors.muted)
                            .child(format!("{}%", self.opacity.read(cx).value().end())),
                    ),
            )
            .child(
                div()
                    // Disabling during a press must discard the track's pending drag.
                    .id(("opacity-slider", usize::from(disabled)))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(transparent_black())
                    .when(!disabled, |control| {
                        control
                            .tab_index(0)
                            .capture_any_mouse_down(cx.listener(
                                |settings, event: &gpui_kit::MouseDownEvent, _, _| {
                                    if event.button == gpui_kit::MouseButton::Left {
                                        settings.opacity_pressed = true;
                                    }
                                },
                            ))
                            .capture_any_mouse_up(cx.listener(
                                |settings, event: &gpui_kit::MouseUpEvent, _, _| {
                                    if event.button == gpui_kit::MouseButton::Left {
                                        settings.opacity_pressed = false;
                                    }
                                },
                            ))
                            .on_mouse_up_out(
                                gpui_kit::MouseButton::Left,
                                cx.listener(|settings, _, _, _| {
                                    settings.opacity_pressed = false;
                                }),
                            )
                            .focus_visible(|style| style.border_color(ring))
                            .on_key_down(cx.listener(
                                |settings, event: &gpui_kit::KeyDownEvent, window, cx| {
                                    if event.keystroke.modifiers.modified() {
                                        return;
                                    }
                                    let direction = match event.keystroke.key.as_str() {
                                        "left" | "down" => -1.,
                                        "right" | "up" => 1.,
                                        _ => return,
                                    };
                                    settings.opacity.update(cx, |slider, cx| {
                                        slider.step_thumb(
                                            false,
                                            direction * slider.step_value(),
                                            window,
                                            cx,
                                        );
                                    });
                                    window.prevent_default();
                                    cx.stop_propagation();
                                },
                            ))
                    })
                    .child(
                        Slider::new(&self.opacity)
                            .accessibility_label("Background opacity")
                            .disabled(disabled),
                    ),
            )
    }

    fn pane_control(&self, colors: Colors, cx: &mut Context<Self>) -> Div {
        let current = Preferences::current(cx).agent_side;
        let sides = [(AgentSide::Left, "Left"), (AgentSide::Right, "Right")];
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .px_3()
            .py_2()
            .rounded(px(10.))
            .border_1()
            .border_color(colors.stroke())
            .bg(colors.card_fill(false))
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .child("Agent pane"),
            )
            .child(
                sides.into_iter().fold(
                    div()
                        .flex()
                        .gap_1()
                        .p_1()
                        .rounded(px(9.))
                        .bg(colors.ink(0.05)),
                    |bar, (side, title)| {
                        bar.child(
                            Button::new(title)
                                .small()
                                .ghost()
                                .label(title)
                                .selected(side == current)
                                .toggled(side == current)
                                .when(side == current, |b| b.bg(colors.plate_fill(true)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let mut prefs = Preferences::current(cx);
                                    if prefs.agent_side == side {
                                        return;
                                    }
                                    prefs.agent_side = side;
                                    this.notice = match prefs.save(cx) {
                                        Ok(outcome) => outcome.into_durability_warning(),
                                        Err(error) => Some(format!(
                                            "Could not save the agent pane position. {error}"
                                        )),
                                    };
                                    cx.notify();
                                })),
                        )
                    },
                ),
            )
    }

    fn theme_control(&self, colors: Colors, cx: &mut Context<Self>) -> Div {
        let current = ThemePreference::current(cx);
        let themes = [
            (ThemePreference::System, "System"),
            (ThemePreference::Light, "Light"),
            (ThemePreference::Dark, "Dark"),
        ];
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .px_3()
            .py_2()
            .rounded(px(10.))
            .border_1()
            .border_color(colors.stroke())
            .bg(colors.card_fill(false))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(colors.foreground)
                            .child("Theme"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(colors.muted)
                            .child("System follows macOS appearance."),
                    ),
            )
            .child(
                themes.into_iter().fold(
                    div()
                        .flex()
                        .gap_1()
                        .p_1()
                        .rounded(px(9.))
                        .bg(colors.ink(0.05)),
                    |bar, (theme, title)| {
                        bar.child(
                            Button::new(title)
                                .small()
                                .label(title)
                                .ghost()
                                .when(theme == current, |b| b.bg(colors.plate_fill(true)))
                                .selected(theme == current)
                                .toggled(theme == current)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_theme(theme, cx);
                                })),
                        )
                    },
                ),
            )
    }

    fn editing(&self, colors: Colors, cx: &mut Context<Self>) -> Div {
        let current = EditingMode::current(cx);
        let font_size = FontSize::current(cx);
        let modes = [
            (EditingMode::Vim, "Vim"),
            (EditingMode::Standard, "Standard"),
        ];
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .px_3()
                    .py_3()
                    .rounded(px(10.)).border_1()
                    .border_color(colors.stroke())
                    .bg(colors.card_fill(false))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(colors.foreground)
                                    .child("Cell editing"),
                            )
                            .child(modes.into_iter().fold(
                                div().flex().gap_1().p_1().rounded(px(9.)).bg(colors.ink(0.05)),
                                |bar, (mode, title)| {
                                    bar.child(
                                        Button::new(title)
                                            .small()
                                            .label(title)
                                            .selected(mode == current)
                                            .toggled(mode == current)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.set_editing_mode(mode, cx)
                                            })),
                                    )
                                },
                            )),
                    )
                    .child(div().text_xs().text_color(colors.muted).child(
                        "Vim uses Normal and Insert modes. Standard uses regular Mac editing keys. Use Shift–Return or Command–Return to run the selected cell in either mode.",
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .px_3()
                    .py_3()
                    .rounded(px(10.)).border_1()
                    .border_color(colors.stroke())
                    .bg(colors.card_fill(false))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(colors.foreground)
                                            .child("Code font size"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(colors.muted)
                                            .child("Monospace size used in code cells."),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .px_2()
                                            .font_family(cx.theme().mono_font_family.clone())
                                            .text_xs()
                                            .text_color(colors.muted)
                                            .child(format!("{} px", font_size.points())),
                                    )
                                    .child(
                                        Button::new("font-size-decrease")
                                            .small()
                                            .label("−")
                                            .accessibility_label("Decrease font size")
                                            .disabled(font_size.points() <= MIN_FONT_SIZE)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.set_font_size(font_size.stepped(-1), cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("font-size-increase")
                                            .small()
                                            .label("+")
                                            .accessibility_label("Increase font size")
                                            .disabled(font_size.points() >= MAX_FONT_SIZE)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.set_font_size(font_size.stepped(1), cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("font-size-reset")
                                            .small()
                                            .label("Default")
                                            .disabled(font_size.points() == DEFAULT_FONT_SIZE)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.set_font_size(FontSize::default(), cx);
                                            })),
                                    ),
                            ),
                    ),
            )
            .child(self.lsp_control(colors, cx))
    }

    fn lsp_control(&self, colors: Colors, cx: &mut Context<Self>) -> Div {
        let current = current_lsp_backend(cx);
        let backends = [
            (LspBackend::Auto, "Auto"),
            (LspBackend::Ty, "ty"),
            (LspBackend::BasedPyright, "basedpyright"),
            (LspBackend::Pyright, "pyright"),
            (LspBackend::Pylsp, "pylsp"),
            (LspBackend::Off, "Off"),
        ];
        div()
            .flex()
            .flex_col()
            .gap_2()
            .px_3()
            .py_3()
            .rounded(px(10.))
            .border_1()
            .border_color(colors.stroke())
            .bg(colors.card_fill(false))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(colors.foreground)
                            .child("Python LSP"),
                    )
                    .child(
                        div()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_size(px(11.))
                            .text_color(colors.muted)
                            .child(current.as_str()),
                    ),
            )
            .child(
                backends.into_iter().fold(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .p_1()
                        .rounded(px(9.))
                        .bg(colors.ink(0.05)),
                    |bar, (backend, title)| {
                        bar.child(
                            Button::new(gpui_kit::SharedString::from(format!(
                                "lsp-{}",
                                backend.as_str()
                            )))
                            .small()
                            .label(title)
                            .selected(backend == current)
                            .toggled(backend == current)
                            .on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.set_lsp_backend(backend, cx)
                                }),
                            ),
                        )
                    },
                ),
            )
    }
}

impl Render for Settings {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let material = Material::current(cx);
        let colors = Colors::from(cx);
        let saved_opacity = WorkspaceOpacity::current(cx);
        let cancel_preview = (self.opacity_pressed || OpacityPreview::value(cx).is_some())
            && (reduced(cx)
                || material != Material::Workspace
                || self.page != SettingsPage::Appearance);
        if cancel_preview {
            self.opacity_pressed = false;
            OpacityPreview::set(None, cx);
        }
        if cancel_preview || (self.saved_opacity != saved_opacity && !self.opacity_pressed) {
            self.saved_opacity = saved_opacity;
            let value = f32::from(saved_opacity.percent());
            if self.opacity.read(cx).value().end() != value {
                self.opacity
                    .update(cx, |slider, cx| slider.set_value(value, window, cx));
            }
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .text_color(colors.foreground)
            .track_focus(&self.focus)
            .on_action(cx.listener(|_, _: &CloseNotebook, window, _| window.remove_window()))
            .child(
                TitleBar::new()
                    .h(px(40.))
                    .bg(colors.frame)
                    .border_color(colors.stroke())
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .child("Settings"),
                    ),
            )
            .child(
                div()
                    .id("settings-content")
                    .tab_group()
                    .size_full()
                    .overflow_y_scroll()
                    .px_5()
                    .py_4()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .bg(colors.surface)
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_1()
                            .p_1()
                            .rounded(px(9.))
                            .bg(colors.ink(0.05))
                            .child(self.tab(SettingsPage::Appearance, "Appearance", cx))
                            .child(self.tab(SettingsPage::Editor, "Editor", cx))
                            .child(self.tab(SettingsPage::LocalAgent, "Connections", cx))
                            .child(self.tab(SettingsPage::Colab, "Colab", cx))
                            .child(self.tab(SettingsPage::Privacy, "Privacy", cx)),
                    )
                    .child(match self.page {
                        SettingsPage::Appearance => div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .px_3()
                                    .py_2()
                                    .rounded(px(10.))
                                    .border_1()
                                    .border_color(colors.stroke())
                                    .bg(colors.card_fill(false))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(colors.foreground)
                                            .child("Window translucency"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .gap_3()
                                            .child(self.choice(
                                                Material::Frame,
                                                "Sidebar & toolbar only",
                                                material == Material::Frame,
                                                cx,
                                            ))
                                            .child(self.choice(
                                                Material::Workspace,
                                                "Entire window",
                                                material == Material::Workspace,
                                                cx,
                                            )),
                                    )
                                    .children(
                                        (material == Material::Workspace)
                                            .then(|| self.opacity_control(colors, cx)),
                                    )
                                    .children(reduced(cx).then(|| {
                                        div()
                                            .text_xs()
                                            .text_color(colors.muted)
                                            .child("Reduce Transparency is on in macOS.")
                                    })),
                            )
                            .child(self.theme_control(colors, cx))
                            .child(self.pane_control(colors, cx)),
                        SettingsPage::Editor => self.editing(colors, cx),
                        SettingsPage::LocalAgent => self.connections_view(colors, cx),
                        SettingsPage::Colab => self.colab_settings(colors, cx),
                        SettingsPage::Privacy => self.privacy(colors, cx),
                    })
                    .children(
                        self.notice
                            .as_ref()
                            .filter(|_| self.page != SettingsPage::LocalAgent)
                            .cloned()
                            .map(|text| div().text_xs().text_color(colors.muted).child(text)),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::TestAppContext;

    #[gpui_kit::test]
    fn existing_agent_arguments_keep_each_boundary_in_settings(cx: &mut TestAppContext) {
        let prefs: Preferences = serde_json::from_str(r#"{"material":"frame","adapter":{"executable":"/my programs/agent","arguments":["","  two words ","a\nb","--flag",""]}}"#).unwrap();
        assert_eq!(prefs.editing_mode, EditingMode::Vim);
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

    #[test]
    fn opacity_preferences_validate_percentages_and_keep_saved_material() {
        let default: Preferences = serde_json::from_str("{}").unwrap();
        assert_eq!(default.material, Material::Workspace);
        assert_eq!(default.workspace_opacity, None);
        assert_eq!(default.agent_side, AgentSide::Right);
        let frame: Preferences = serde_json::from_str(r#"{"material":"frame"}"#).unwrap();
        assert_eq!(frame.material, Material::Frame);
        for value in ["-1", "101", "1.5"] {
            assert!(
                serde_json::from_str::<Preferences>(&format!(r#"{{"workspace_opacity":{value}}}"#))
                    .is_err()
            );
        }
    }

    #[gpui_kit::test]
    fn opacity_slider_updates_open_workspaces_and_survives_reduce_transparency(
        cx: &mut TestAppContext,
    ) {
        use crate::notebook::Notebook;
        use gpui_kit::{
            MouseButton, point,
            test::{TestEventExt as _, TestWindowExt as _},
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let original = br#"{"workspace_opacity":100}"#;
        std::fs::write(&path, original).unwrap();
        let (notebook, settings) = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::preferences::load(path.clone(), cx).unwrap();
            init_material(cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    point(px(0.), px(0.)),
                    size(px(1200.), px(700.)),
                ))),
                ..Default::default()
            };
            let notebook = open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    let mut book = Notebook::unconnected(None, cx);
                    book.shell.pane_open = true;
                    book.show_project_picker(window, cx);
                    book
                })
            })
            .unwrap();
            open_settings(cx);
            let settings = cx
                .windows()
                .into_iter()
                .find(|handle| *handle != notebook)
                .unwrap();
            (notebook, settings)
        });
        let paints = |cx: &mut TestAppContext, handle: AnyWindowHandle, points: &[(f32, f32)]| {
            cx.update_window(handle, |_, window, cx| {
                window.draw(cx).clear(cx);
                let quads = window.painted_quads();
                points
                    .iter()
                    .map(|&(x, y)| {
                        let point = point(px(x), px(y)).scale(window.scale_factor());
                        quads
                            .iter()
                            .filter(|quad| {
                                quad.bounds.contains(&point)
                                    && quad.content_mask.bounds.contains(&point)
                            })
                            .fold(0.0_f32, |alpha, quad| {
                                let fill = quad.background.as_solid().unwrap();
                                fill.a + (1. - fill.a) * alpha
                            })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap()
        };
        // Clear space in the title bar, navigator, notebook and activity pane.
        let regions = [(500., 18.), (100., 330.), (600., 330.), (1080., 330.)];
        assert_eq!(paints(cx, notebook, &regions), [1.; 4]);
        cx.update(|cx| {
            let editor = &cx.theme().highlight_theme.style;
            assert_eq!(editor.editor_background.unwrap().a, 0.);
            assert_eq!(editor.editor_gutter_background.unwrap().a, 0.);
            assert_eq!(cx.theme().tokens.table.a, 0.);
        });
        let track = cx
            .update_window(settings, |_, window, cx| {
                window.render_frame(cx);
                let track = window.find("slider-bar-container").bounds();
                window.pointer_move(track.center(), None, cx);
                window.pointer_down(track.center(), MouseButton::Left, cx);
                track
            })
            .unwrap();
        assert_eq!(paints(cx, notebook, &regions), [0.50; 4]);
        assert!(
            std::fs::read(&path).unwrap() == original,
            "Pressing the track saved an unfinished gesture"
        );
        let end = point(track.left() + px(1.), track.center().y);
        cx.update_window(settings, |_, window, cx| {
            window.pointer_move(
                track.center() + point(px(10.), px(0.)),
                Some(MouseButton::Left),
                cx,
            );
            window.pointer_move(end, Some(MouseButton::Left), cx);
        })
        .unwrap();
        assert_eq!(paints(cx, notebook, &regions), [0.; 4]);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            original,
            "Dragging saved the preview before release"
        );
        cx.update_window(settings, |_, window, cx| {
            window.pointer_up(end, MouseButton::Left, cx);
        })
        .unwrap();
        assert_eq!(paints(cx, notebook, &regions), [0.; 4]);
        assert_eq!(paints(cx, settings, &[(250., 420.)]), [0.]);
        let saved: Preferences = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.workspace_opacity.unwrap().percent(), 0);
        cx.update_window(settings, |_, window, cx| {
            window.pointer_move(track.center(), None, cx);
            window.pointer_down(track.center(), MouseButton::Left, cx);
        })
        .unwrap();
        assert_eq!(paints(cx, notebook, &regions), [0.50; 4]);
        cx.update(|cx| {
            assert_eq!(cx.theme().tokens.table.a, 0.);
            assert_eq!(
                cx.theme()
                    .highlight_theme
                    .style
                    .editor_background
                    .unwrap()
                    .a,
                0.
            );
            assert_eq!(
                cx.theme()
                    .highlight_theme
                    .style
                    .editor_gutter_background
                    .unwrap()
                    .a,
                0.
            );
            cx.set_global(ReduceTransparency(true));
        });
        assert_eq!(paints(cx, notebook, &regions), [1.; 4]);
        cx.update_window(settings, |_, window, cx| {
            window.render_frame(cx);
            window.pointer_up(track.center(), MouseButton::Left, cx);
        })
        .unwrap();
        cx.update(|cx| {
            assert_eq!(native_background(cx), WindowBackgroundAppearance::Opaque);
            assert_eq!(cx.theme().tokens.table.a, 1.);
            assert_eq!(
                cx.theme()
                    .highlight_theme
                    .style
                    .editor_background
                    .unwrap()
                    .a,
                1.
            );
            assert_eq!(
                cx.theme()
                    .highlight_theme
                    .style
                    .editor_gutter_background
                    .unwrap()
                    .a,
                1.
            );
            cx.set_global(ReduceTransparency(false));
        });
        assert_eq!(paints(cx, notebook, &regions), [0.; 4]);
        cx.update_window(settings, |_, window, cx| {
            window.render_frame(cx);
            window.click("Sidebar & toolbar only", cx);
        })
        .unwrap();
        assert_eq!(paints(cx, notebook, &regions), [0.78, 0.78, 1., 0.78]);
        cx.update_window(settings, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("slider-bar-container").is_none());
            window.click("Entire window", cx);
        })
        .unwrap();
        assert_eq!(paints(cx, notebook, &regions), [0.; 4]);
        cx.update(|cx| {
            crate::preferences::load(path, cx).unwrap();
            assert_eq!(Material::current(cx), Material::Workspace);
            assert_eq!(WorkspaceOpacity::current(cx).percent(), 0);
        });
    }

    #[gpui_kit::test]
    fn tab_reaches_opacity_and_arrow_keys_save_one_percent_steps(cx: &mut TestAppContext) {
        use gpui_kit::test::TestWindowExt as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let handle = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::preferences::load(path.clone(), cx).unwrap();
            init_material(cx);
            open_settings(cx);
            cx.windows()[0]
        });
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            for name in [
                "Appearance",
                "Editor",
                "Connections",
                "Colab",
                "Privacy",
                "Sidebar & toolbar only",
                "Entire window",
            ] {
                window.press("tab", cx);
                assert_eq!(window.find(name).focused(), Some(true), "{name}");
            }
            window.press("tab", cx);
            window.press("left", cx);
        })
        .unwrap();
        assert_eq!(cx.update(|cx| WorkspaceOpacity::current(cx).percent()), 89);
        cx.update_window(handle, |_, window, cx| {
            window.press("up", cx);
            window.press("right", cx);
            window.press("down", cx);
            window.press("shift-tab", cx);
            assert_eq!(window.find("Entire window").focused(), Some(true));
            window.press("left", cx);
        })
        .unwrap();
        let saved: Preferences = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.workspace_opacity.unwrap().percent(), 90);
        cx.update(|cx| cx.set_global(ReduceTransparency(true)));
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            for name in ["System", "Light", "Dark", "Left", "Right", "Appearance"] {
                window.press("tab", cx);
                assert_eq!(window.find(name).focused(), Some(true), "{name}");
            }
            window.press("left", cx);
        })
        .unwrap();
        assert_eq!(cx.update(|cx| WorkspaceOpacity::current(cx).percent()), 90);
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
                assert_eq!(
                    workspace.surface.a,
                    if mode == ThemeMode::Dark { 0.85 } else { 0.90 }
                );
                assert_eq!(frame.overlay.a, 1.);
                assert!(workspace.overlay.a < 1.);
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

    #[gpui_kit::test]
    fn theme_and_font_size_preferences_persist_and_apply(cx: &mut TestAppContext) {
        use gpui_kit::test::TestWindowExt as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let handle = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::preferences::load(path.clone(), cx).unwrap();
            init_material(cx);
            open_settings(cx);
            cx.windows()[0]
        });
        // Switch Theme to Dark, then Light in Appearance tab.
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("Dark", cx);
        })
        .unwrap();
        cx.update(|cx| {
            assert_eq!(ThemePreference::current(cx), ThemePreference::Dark);
            assert!(cx.theme().is_dark());
        });
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("Light", cx);
        })
        .unwrap();
        cx.update(|cx| {
            assert_eq!(ThemePreference::current(cx), ThemePreference::Light);
            assert!(!cx.theme().is_dark());
        });

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("Left", cx);
        })
        .unwrap();
        cx.update(|cx| assert!(AgentSide::on_left(cx)));

        // Switch to Editor tab and adjust Font Size.
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("Editor", cx);
        })
        .unwrap();
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("font-size-increase", cx);
            window.click("font-size-increase", cx);
        })
        .unwrap();
        cx.update(|cx| {
            assert_eq!(FontSize::current(cx).points(), DEFAULT_FONT_SIZE + 2);
            assert_eq!(
                cx.theme().mono_font_size,
                px((DEFAULT_FONT_SIZE + 2) as f32)
            );
        });

        let saved: Preferences = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.theme, ThemePreference::Light);
        assert_eq!(saved.agent_side, AgentSide::Left);
        assert_eq!(saved.font_size.unwrap().points(), DEFAULT_FONT_SIZE + 2);

        // Validate FontSize deserialization bounds.
        assert!(serde_json::from_str::<Preferences>(r#"{"font_size":10}"#).is_err());
        assert!(serde_json::from_str::<Preferences>(r#"{"font_size":25}"#).is_err());
        assert_eq!(
            serde_json::from_str::<Preferences>(r#"{"font_size":16}"#)
                .unwrap()
                .font_size
                .unwrap()
                .points(),
            16
        );
    }

    #[gpui_kit::test]
    fn dark_mode_separates_chrome_from_surface_and_boosts_low_opacity_panel(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            Theme::change(ThemeMode::Dark, None, cx);
            cx.set_global(ReduceTransparency(false));

            cx.set_global(Preferences {
                material: Material::Workspace,
                workspace_opacity: Some(WorkspaceOpacity::try_from(90).unwrap()),
                ..Default::default()
            });
            let high = Colors::material(Material::Workspace, cx);
            assert!(
                high.surface.l > high.frame.l,
                "dark cell surface should be lighter than chrome"
            );

            cx.set_global(Preferences {
                material: Material::Workspace,
                workspace_opacity: Some(WorkspaceOpacity::try_from(20).unwrap()),
                ..Default::default()
            });
            let low = Colors::material(Material::Workspace, cx);
            assert_eq!(low.surface.a, 0.20);
            assert_eq!(low.frame.a, 0.20);
            assert!(
                low.panel.a > high.panel.a,
                "panel alpha should increase at lower window opacity for legibility"
            );
        });
    }

    #[gpui_kit::test]
    fn editor_lsp_backend_preference_persists_in_settings(cx: &mut TestAppContext) {
        use gpui_kit::test::TestWindowExt as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let handle = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::preferences::load(path.clone(), cx).unwrap();
            init_material(cx);
            open_settings(cx);
            cx.windows()[0]
        });
        assert_eq!(cx.update(|cx| current_lsp_backend(cx)), LspBackend::Auto);

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("Editor", cx);
        })
        .unwrap();
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("lsp-ty", cx);
        })
        .unwrap();
        assert_eq!(cx.update(|cx| current_lsp_backend(cx)), LspBackend::Ty);

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("lsp-off", cx);
        })
        .unwrap();
        assert_eq!(cx.update(|cx| current_lsp_backend(cx)), LspBackend::Off);

        let saved: Preferences = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.lsp_backend, LspBackend::Off);
    }

    #[gpui_kit::test]
    fn visible_privacy_tab_refreshes_stale_consent(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::preferences::load(dir.path().join("settings.json"), cx).unwrap();
            init_material(cx);
        });
        let handle = cx.open_window(size(px(500.), px(445.)), |window, cx| {
            Settings::new(SettingsPage::Appearance, window, cx)
        });
        let current = turbobook::analytics::status().unwrap();
        handle
            .update(cx, |settings, _, cx| {
                settings.select_page(SettingsPage::Privacy, cx);
                // Simulate the previous value without writing the user's consent file.
                settings.analytics = Some(turbobook::analytics::Status {
                    enabled: !current.enabled,
                    ..current
                });
            })
            .unwrap();
        cx.run_until_parked();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        handle
            .update(cx, |settings, _, cx| {
                assert_eq!(settings.analytics, Some(current));
                settings.select_page(SettingsPage::Appearance, cx);
                assert!(settings.privacy_refresh.is_none());
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn privacy_tab_exposes_the_usage_choice_without_changing_it(cx: &mut TestAppContext) {
        use gpui_kit::test::TestWindowExt as _;

        let dir = tempfile::tempdir().unwrap();
        let handle = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::preferences::load(dir.path().join("settings.json"), cx).unwrap();
            init_material(cx);
            open_settings(cx);
            cx.windows()[0]
        });
        let before = turbobook::analytics::status().unwrap();
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("Privacy", cx);
            window.render_frame(cx);
            assert!(window.try_find("analytics-consent").is_some());
            window.click("Appearance", cx);
            window.render_frame(cx);
            assert!(window.try_find("analytics-consent").is_none());
        })
        .unwrap();
        assert_eq!(turbobook::analytics::status().unwrap(), before);
    }

    #[test]
    fn colab_only_reports_zero_after_a_successful_empty_response() {
        let ready = RuntimeList::from_response(Ok(vec![]));
        assert!(
            ready
                .caption()
                .starts_with("Active runtimes (0) · Checked ")
        );
        let failed = RuntimeList::from_response(Err(anyhow::anyhow!("Connection lost")));
        assert!(failed.caption().contains("Connection lost"));
        for state in [RuntimeList::Unchecked, RuntimeList::Checking, failed] {
            assert!(!state.caption().contains("(0)"));
        }
    }

    #[gpui_kit::test]
    fn colab_settings_tab_persists_default_accelerator_and_high_mem(cx: &mut TestAppContext) {
        use gpui_kit::test::TestWindowExt as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let handle = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::preferences::load(path.clone(), cx).unwrap();
            init_material(cx);
            open_colab_settings(cx);
            cx.windows()[0]
        });
        assert_eq!(
            cx.update(|cx| Preferences::current(cx).default_colab_accelerator),
            "T4"
        );
        assert!(!cx.update(|cx| Preferences::current(cx).colab_high_mem));

        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("colab-accel-A100", cx);
        })
        .unwrap();
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("colab-high-mem-toggle", cx);
        })
        .unwrap();

        let saved: Preferences = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.default_colab_accelerator, "A100");
        assert!(saved.colab_high_mem);
    }
}
