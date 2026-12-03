use super::*;
use crate::{agent_runtime::TurnRecord, agent_ui::LiveTurn};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::text::{TextView, TextViewState, TextViewStyle};
use gpui_kit::{
    FollowMode, ListSizingBehavior, Pixels, Role, ScrollHandle, StyleRefinement,
    TestSupportExt as _, base::Scrollbar, list, point,
};

// A build-only reference for measuring eager and virtualized rows in the same panel.
const EAGER_REFERENCE: bool = option_env!("TURBOBOOK_BENCH_EAGER").is_some();
const MARKDOWN_CACHE_ROWS: usize = 64;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CodeBlock {
    pub(super) language: Option<String>,
    pub(super) code: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum ReplySegment {
    Markdown(String),
    Code { block: CodeBlock, fenced: String },
}

pub(super) fn cell_kind_for_language(language: Option<&str>) -> CellKind {
    match language
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some(
            "sql" | "sqlite" | "sqlite3" | "postgres" | "postgresql" | "duckdb" | "mysql"
            | "snowflake" | "bigquery" | "clickhouse" | "tsql" | "plpgsql",
        ) => CellKind::Sql,
        _ => CellKind::Code,
    }
}

fn parse_fence_open(line: &str) -> Option<(char, usize, Option<String>)> {
    let stripped = line.strip_suffix('\r').unwrap_or(line);
    let leading = stripped.bytes().take_while(|&b| b == b' ').count();
    if leading > 3 {
        return None;
    }
    let rest = &stripped[leading..];
    let fence_char = rest.chars().next()?;
    if fence_char != '`' && fence_char != '~' {
        return None;
    }
    let fence_len = rest.bytes().take_while(|&b| b == fence_char as u8).count();
    if fence_len < 3 {
        return None;
    }
    let info = rest[fence_len..].trim();
    if fence_char == '`' && info.contains('`') {
        return None;
    }
    let language = info
        .split_whitespace()
        .next()
        .filter(|token| !token.is_empty())
        .map(str::to_owned);
    Some((fence_char, fence_len, language))
}

fn is_fence_close(line: &str, fence_char: char, fence_len: usize) -> bool {
    let stripped = line.strip_suffix('\r').unwrap_or(line);
    let leading = stripped.bytes().take_while(|&b| b == b' ').count();
    if leading > 3 {
        return false;
    }
    let rest = &stripped[leading..];
    let count = rest.bytes().take_while(|&b| b == fence_char as u8).count();
    count >= fence_len && rest[count..].bytes().all(|b| b == b' ' || b == b'\t')
}

pub(super) fn split_reply_segments(markdown: &str) -> Vec<ReplySegment> {
    let mut segments = Vec::new();
    let mut prose = Vec::new();
    let mut lines = markdown.lines().peekable();

    let flush_prose = |prose: &mut Vec<&str>, segments: &mut Vec<ReplySegment>| {
        let text = prose.join("\n");
        prose.clear();
        if !text.trim().is_empty() {
            segments.push(ReplySegment::Markdown(text));
        }
    };

    while let Some(line) = lines.next() {
        let clean = line.strip_suffix('\r').unwrap_or(line);
        if let Some((fence_char, fence_len, language)) = parse_fence_open(clean) {
            flush_prose(&mut prose, &mut segments);
            let mut code_lines = Vec::new();
            let mut raw_lines = vec![clean.to_owned()];
            let mut closed = false;
            for inner in lines.by_ref() {
                let inner_clean = inner.strip_suffix('\r').unwrap_or(inner);
                if is_fence_close(inner_clean, fence_char, fence_len) {
                    raw_lines.push(inner_clean.to_owned());
                    closed = true;
                    break;
                }
                code_lines.push(inner_clean);
                raw_lines.push(inner_clean.to_owned());
            }
            if !closed {
                raw_lines.push(std::iter::repeat_n(fence_char, fence_len).collect());
            }
            segments.push(ReplySegment::Code {
                block: CodeBlock {
                    language,
                    code: code_lines.join("\n"),
                },
                fenced: raw_lines.join("\n"),
            });
        } else {
            prose.push(clean);
        }
    }
    flush_prose(&mut prose, &mut segments);
    segments
}

#[cfg(test)]
pub(super) fn extract_code_blocks(markdown: &str) -> Vec<CodeBlock> {
    split_reply_segments(markdown)
        .into_iter()
        .filter_map(|segment| match segment {
            ReplySegment::Code { block, .. } => Some(block),
            ReplySegment::Markdown(_) => None,
        })
        .collect()
}

#[derive(Clone, Copy)]
pub(super) enum Turn<'a> {
    Saved(&'a TurnRecord),
    Live(&'a LiveTurn),
}

impl<'a> Turn<'a> {
    pub(super) fn context(self) -> &'a TurnContext {
        match self {
            Self::Saved(turn) => &turn.context,
            Self::Live(turn) => &turn.context,
        }
    }

    pub(super) fn id(self) -> &'a str {
        match self {
            Self::Saved(turn) => &turn.id,
            Self::Live(turn) => turn
                .id
                .as_deref()
                .expect("live turns have an ID at submission"),
        }
    }

    pub(super) fn revision(self) -> Option<u64> {
        match self {
            Self::Saved(_) => None,
            Self::Live(turn) => Some(turn.revision),
        }
    }
}

pub(super) struct Turns<'a> {
    saved: &'a [TurnRecord],
    live: Option<&'a LiveTurn>,
}

impl<'a> Turns<'a> {
    pub(super) fn new(mut saved: &'a [TurnRecord], mut live: Option<&'a LiveTurn>) -> Self {
        if let Some(last) = saved.last()
            && let Some(current) = live.filter(|turn| turn.id.as_deref() == Some(last.id.as_str()))
        {
            if last.status == TurnStatus::Running
                || (current.status == TurnStatus::Complete && current.status != last.status)
            {
                saved = &saved[..saved.len() - 1];
            } else {
                live = None;
            }
        }
        Self { saved, live }
    }

    pub(super) fn len(&self) -> usize {
        self.saved.len() + usize::from(self.live.is_some())
    }

    pub(super) fn get(&self, index: usize) -> Option<Turn<'a>> {
        if index == self.saved.len() {
            self.live.map(Turn::Live)
        } else {
            self.saved.get(index).map(Turn::Saved)
        }
    }
}

#[derive(Eq, PartialEq)]
struct TurnStamp {
    id: String,
    live_revision: Option<u64>,
}

enum CachedSegment {
    Markdown {
        view: Entity<TextViewState>,
        source_len: usize,
    },
    Code {
        block: CodeBlock,
        view: Entity<TextViewState>,
        source_len: usize,
    },
}

impl CachedSegment {
    fn view(&self) -> &Entity<TextViewState> {
        match self {
            Self::Markdown { view, .. } | Self::Code { view, .. } => view,
        }
    }

    fn is_ready(&self, cx: &App) -> bool {
        let expected = match self {
            Self::Markdown { source_len, .. } | Self::Code { source_len, .. } => *source_len,
        };
        self.view().read(cx).rendered_text().source().len() == expected
    }
}

struct Markdown {
    text: Entity<TextViewState>,
    segments: Vec<CachedSegment>,
    source: SharedString,
    revision: Option<u64>,
    generation: u64,
    row: usize,
    last_used: u64,
    _ready: Vec<Subscription>,
}

impl Markdown {
    fn is_focused(&self, window: &Window, cx: &App) -> bool {
        self.text.read(cx).focus_handle().is_focused(window)
            || self
                .segments
                .iter()
                .any(|segment| segment.view().read(cx).focus_handle().is_focused(window))
    }

    fn is_ready(&self, cx: &App) -> bool {
        if self.segments.is_empty() {
            self.text.read(cx).rendered_text().source().len() == self.source.len()
        } else {
            self.segments.iter().all(|segment| segment.is_ready(cx))
        }
    }
}

pub(super) struct Conversation {
    scroll: ListState,
    pub(super) focus: FocusHandle,
    last: Option<TurnStamp>,
    markdown: HashMap<String, Markdown>,
    markdown_use: u64,
    markdown_gen: u64,
    eager: ScrollHandle,
    expanded_activity: HashSet<String>,
}

#[derive(Clone)]
pub(super) struct ReadingPosition {
    anchor: ListOffset,
    following: bool,
}

impl Conversation {
    pub(super) fn position(&self) -> ReadingPosition {
        ReadingPosition {
            anchor: self.scroll.logical_scroll_top(),
            following: self.scroll.is_following_tail(),
        }
    }

    pub(super) fn restore_position(&self, position: ReadingPosition) {
        if position.following {
            self.scroll.set_follow_mode(FollowMode::Tail);
        } else {
            self.scroll.scroll_to(position.anchor);
        }
    }

    pub(super) fn new(cx: &mut App) -> Self {
        let scroll = ListState::new(0, ListAlignment::Top, px(96.));
        scroll.set_follow_mode(FollowMode::Tail);
        Self {
            scroll,
            focus: cx.focus_handle(),
            last: None,
            markdown: HashMap::new(),
            markdown_use: 0,
            markdown_gen: 0,
            eager: ScrollHandle::new(),
            expanded_activity: HashSet::new(),
        }
    }

    pub(super) fn activity_open(&self, turn: &str) -> bool {
        self.expanded_activity.contains(turn)
    }

    pub(super) fn toggle_activity(&mut self, turn: &str, row: usize) {
        if !self.expanded_activity.remove(turn) {
            self.expanded_activity.insert(turn.into());
        }
        self.invalidate(row);
    }

    pub(super) fn sync(&mut self, turns: &Turns<'_>) {
        let old_count = self.scroll.item_count();
        let new_count = turns.len();
        let old_last = old_count.checked_sub(1);
        let tail = new_count.checked_sub(1).and_then(|index| turns.get(index));
        // Only the previous last row can change identity. A durable turn that
        // replaces its live row retains the same ID and pixel offset.
        let old_tail_at_same_index = old_last
            .and_then(|index| turns.get(index))
            .zip(self.last.as_ref())
            .filter(|(turn, previous)| turn.id() == previous.id);
        let common = if old_tail_at_same_index.is_some() {
            old_count
        } else {
            old_count.saturating_sub(1).min(new_count)
        };
        if old_count != common || new_count != common {
            self.scroll.splice(common..old_count, new_count - common);
        }
        if let Some((turn, previous)) = old_tail_at_same_index
            && turn.revision() != previous.live_revision
        {
            self.invalidate(common - 1);
        }
        match (&mut self.last, tail) {
            (Some(last), Some(turn)) if last.id == turn.id() => {
                last.live_revision = turn.revision()
            }
            (_, Some(turn)) => {
                self.last = Some(TurnStamp {
                    id: turn.id().into(),
                    live_revision: turn.revision(),
                })
            }
            (_, None) => self.last = None,
        }
    }

    fn invalidate(&self, index: usize) {
        if index < self.scroll.item_count() {
            self.scroll.remeasure_items(index..index + 1);
        }
    }

    pub(super) fn prepare_markdown(
        &mut self,
        row: usize,
        turn: &str,
        revision: Option<u64>,
        source: SharedString,
        window: &mut Window,
        cx: &mut Context<Notebook>,
    ) -> AnyElement {
        {
            if !EAGER_REFERENCE
                && self.markdown.len() >= MARKDOWN_CACHE_ROWS
                && let Some((id, _)) = self
                    .markdown
                    .iter()
                    .filter(|(_, cached)| !cached.is_focused(window, cx))
                    .min_by_key(|(_, cached)| cached.last_used)
            {
                let id = id.clone();
                self.markdown.remove(&id);
            }
            self.markdown_gen += 1;
            let generation = self.markdown_gen;
            let parsed_segments = split_reply_segments(source.as_ref());
            let has_code_blocks = parsed_segments
                .iter()
                .any(|segment| matches!(segment, ReplySegment::Code { .. }));

            let make_view = |content: &str, cx: &mut Context<Notebook>| {
                let text = content.to_owned();
                cx.new(|cx| {
                    // GPUI Kit parses an append off the UI thread, including an append to an empty document.
                    let mut view = TextViewState::markdown("", cx);
                    view.push_str(&text, cx);
                    view
                })
            };

            let observe_view = |view: &Entity<TextViewState>,
                                expected_len: usize,
                                turn_id: &str,
                                cx: &mut Context<Notebook>| {
                let id = turn_id.to_owned();
                let mut finished = false;
                cx.observe(view, move |notebook, text, cx| {
                    if finished || text.read(cx).rendered_text().source().len() != expected_len {
                        return;
                    }
                    finished = true;
                    notebook.finish_conversation_markdown(&id, generation, cx);
                })
            };

            let (text, segments, subscriptions) = if has_code_blocks {
                let mut cached_segments = Vec::with_capacity(parsed_segments.len());
                let mut subscriptions = Vec::with_capacity(parsed_segments.len());
                for segment in parsed_segments {
                    match segment {
                        ReplySegment::Markdown(md) => {
                            let expected_len = md.len();
                            let view = make_view(&md, cx);
                            subscriptions.push(observe_view(&view, expected_len, turn, cx));
                            cached_segments.push(CachedSegment::Markdown {
                                view,
                                source_len: expected_len,
                            });
                        }
                        ReplySegment::Code { block, fenced } => {
                            let expected_len = fenced.len();
                            let view = make_view(&fenced, cx);
                            subscriptions.push(observe_view(&view, expected_len, turn, cx));
                            cached_segments.push(CachedSegment::Code {
                                block,
                                view,
                                source_len: expected_len,
                            });
                        }
                    }
                }
                let primary = cached_segments[0].view().clone();
                (primary, cached_segments, subscriptions)
            } else {
                let view = make_view(source.as_ref(), cx);
                let sub = observe_view(&view, source.len(), turn, cx);
                (view, Vec::new(), vec![sub])
            };

            self.markdown.insert(
                turn.into(),
                Markdown {
                    text,
                    segments,
                    source: source.clone(),
                    revision,
                    generation,
                    row,
                    last_used: self.markdown_use,
                    _ready: subscriptions,
                },
            );
        }
        div().child(source).into_any_element()
    }

    pub(super) fn cached_markdown(
        &mut self,
        row: usize,
        turn: &str,
        revision: Option<u64>,
        source: &str,
        colors: Colors,
        cx: &Context<Notebook>,
    ) -> Option<AnyElement> {
        self.markdown_use += 1;
        let cached = self.markdown.get_mut(turn)?;
        if cached.revision != revision {
            if cached.source.as_ref() != source {
                return None;
            }
            cached.revision = revision;
        }
        cached.last_used = self.markdown_use;
        cached.row = row;
        if !cached.is_ready(cx) {
            return Some(div().child(cached.source.clone()).into_any_element());
        }
        let code_tint = colors.panel;
        let render_view = |view: &Entity<TextViewState>| {
            let mut reply = TextView::new(view).selectable(true);
            if code_tint.a < 1. {
                let code_block = StyleRefinement::default().bg(code_tint);
                reply = reply.style(TextViewStyle::default().code_block(code_block));
            }
            reply.into_any_element()
        };
        if cached.segments.is_empty() {
            return Some(render_view(&cached.text));
        }

        let mono = cx.theme().mono_font_family.clone();
        let mut container = div().flex().flex_col().gap(px(4.)).min_w_0();
        let mut code_index = 0usize;
        for segment in &cached.segments {
            match segment {
                CachedSegment::Markdown { view, .. } => {
                    container = container.child(render_view(view));
                }
                CachedSegment::Code { block, view, .. } => {
                    let strip = render_code_block_action_strip(
                        turn,
                        code_index,
                        block,
                        colors,
                        mono.clone(),
                        cx,
                    );
                    code_index += 1;
                    container = container.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0()
                            .min_w_0()
                            .child(strip)
                            .child(render_view(view)),
                    );
                }
            }
        }
        Some(container.into_any_element())
    }

    fn key(&self, key: &str) -> bool {
        let scroll = &self.scroll;
        let viewport = if EAGER_REFERENCE {
            self.eager.bounds()
        } else {
            scroll.viewport_bounds()
        };
        let page = (viewport.size.height - px(28.)).max(px(28.));
        let delta = match key {
            "home" => -Pixels::MAX,
            "end" => Pixels::MAX,
            "up" => px(-28.),
            "down" => px(28.),
            "pageup" => -page,
            "pagedown" => page,
            _ => return false,
        };
        if EAGER_REFERENCE {
            let y = (-self.eager.offset().y + delta).clamp(px(0.), self.eager.max_offset().y);
            self.eager.set_offset(point(px(0.), -y));
        } else {
            let y = -scroll.scroll_px_offset_for_scrollbar().y;
            match key {
                "home" => scroll.scroll_to(ListOffset::default()),
                "end" => scroll.set_follow_mode(FollowMode::Tail),
                _ if delta > px(0.) && y + delta >= scroll.max_offset_for_scrollbar().y => {
                    scroll.set_follow_mode(FollowMode::Tail)
                }
                _ => scroll.scroll_by(delta),
            }
        }
        true
    }
}

fn code_block_action_button(
    id: impl Into<ElementId>,
    label: &'static str,
    colors: Colors,
    on_click: impl Fn(&mut Notebook, &mut Window, &mut Context<Notebook>) + 'static,
    cx: &Context<Notebook>,
) -> AnyElement {
    div()
        .id(id.into())
        .role(Role::Button)
        .aria_label(label)
        .cursor_pointer()
        .px(px(5.))
        .py(px(1.))
        .text_size(px(11.))
        .text_color(colors.muted)
        .hover(move |style| style.bg(colors.ink(0.08)).text_color(colors.foreground))
        .on_click(cx.listener(move |n, _, w, cx| on_click(n, w, cx)))
        .child(label)
        .test_support()
        .into_any_element()
}

fn render_code_block_action_strip(
    turn: &str,
    index: usize,
    block: &CodeBlock,
    colors: Colors,
    mono: SharedString,
    cx: &Context<Notebook>,
) -> Div {
    let badge = block
        .language
        .as_deref()
        .filter(|lang| !lang.is_empty())
        .unwrap_or("code")
        .to_owned();
    let copy_code = block.code.clone();
    let replace_code = block.code.clone();
    let insert_code = block.code.clone();
    let insert_lang = block.language.clone();
    let key = SharedString::from(format!("{turn}:{index}"));

    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(4.))
        .px(px(6.))
        .py(px(2.))
        .bg(colors.ink(0.04))
        .border_t_1()
        .border_color(colors.hairline())
        .child(
            div()
                .font_family(mono)
                .text_size(px(10.))
                .text_color(colors.muted)
                .child(badge),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(2.))
                .child(code_block_action_button(
                    (ElementId::from("reply-code-copy"), key.clone()),
                    "Copy",
                    colors,
                    move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_code.clone()));
                    },
                    cx,
                ))
                .child(code_block_action_button(
                    (ElementId::from("reply-code-replace"), key.clone()),
                    "Replace Cell",
                    colors,
                    move |n, w, cx| {
                        n.replace_active_cell_with_code(replace_code.clone(), w, cx);
                    },
                    cx,
                ))
                .child(code_block_action_button(
                    (ElementId::from("reply-code-insert"), key),
                    "Insert Below",
                    colors,
                    move |n, w, cx| {
                        n.insert_code_below_active_cell(
                            insert_code.clone(),
                            insert_lang.clone(),
                            w,
                            cx,
                        );
                    },
                    cx,
                )),
        )
}

impl Notebook {
    pub(super) fn conversation_view(
        &mut self,
        target: &ThreadId,
        project: &Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let conversation = self
            .agents
            .conversations
            .entry(target.clone())
            .or_insert_with(|| Conversation::new(cx));
        let turns = Self::conversation_turns(project.read(cx), target);
        conversation.sync(&turns);
        let count = turns.len();
        let scroll = conversation.scroll.clone();
        let focus = conversation.focus.clone();
        let eager = conversation.eager.clone();
        let conversation_target = target.clone();
        let view = cx.weak_entity();
        let (rows, scrollbar) = if EAGER_REFERENCE {
            if -eager.offset().y >= eager.max_offset().y {
                eager.scroll_to_bottom();
            }
            let mut body = div()
                .id("eager-conversation")
                .size_full()
                .flex()
                .flex_col()
                .overflow_y_scroll()
                .track_scroll(&eager);
            for index in 0..count {
                body =
                    body.child(self.render_conversation_turn(project, target, index, window, cx));
            }
            (body.into_any_element(), Scrollbar::vertical(&eager))
        } else {
            let project = project.clone();
            let target = target.clone();
            let rows = list(scroll.clone(), move |index, window, cx| {
                view.update(cx, |notebook, cx| {
                    notebook.render_conversation_turn(&project, &target, index, window, cx)
                })
                .unwrap_or_else(|_| div().into_any_element())
            })
            .with_sizing_behavior(ListSizingBehavior::Auto)
            .size_full();
            (rows.into_any_element(), Scrollbar::vertical(&scroll))
        };
        let colors = Colors::from(cx);
        div()
            .id("agent-transcript")
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .border_l_1()
            .border_color(gpui_kit::transparent_black())
            .focus_visible(|style| style.border_color(colors.accent.opacity(0.6)))
            .track_focus(&focus)
            .tab_stop(true)
            .role(Role::List)
            .aria_label("Agent conversation")
            .on_key_down(
                cx.listener(move |notebook, event: &KeyDownEvent, window, cx| {
                    if focus.is_focused(window)
                        && !event.keystroke.modifiers.modified()
                        && notebook
                            .agents
                            .conversations
                            .get(&conversation_target)
                            .is_some_and(|conversation| conversation.key(&event.keystroke.key))
                    {
                        cx.stop_propagation();
                        if let Some(detail) = &notebook.agents.detail {
                            detail.update(cx, |_, cx| cx.notify());
                        }
                    }
                }),
            )
            .child(rows)
            .child(
                div().absolute().inset_0().child(
                    scrollbar
                        .id("conversation-scrollbar")
                        .viewport_from_layout(),
                ),
            )
            .into_any_element()
    }

    fn finish_conversation_markdown(
        &mut self,
        turn: &str,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.agents.selected.as_ref() else {
            return;
        };
        let Some(conversation) = self.agents.conversations.get(target) else {
            return;
        };
        if let Some(cached) = conversation.markdown.get(turn)
            && cached.generation == generation
            && cached.is_ready(cx)
        {
            let Some(project) = &self.agents.project else {
                return;
            };
            if Self::conversation_turns(project.read(cx), target)
                .get(cached.row)
                .is_some_and(|current| current.id() == turn)
            {
                conversation.invalidate(cached.row);
                if let Some(detail) = &self.agents.detail {
                    detail.update(cx, |_, cx| cx.notify());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{agent_runtime::AgentThread, preferences::AdapterConfig};
    use gpui_kit::{TestAppContext, WindowHandle, size};
    use serde_json::json;

    fn saved_turn(index: usize) -> TurnRecord {
        serde_json::from_value(json!({
            "id": format!("turn-{index}"),
            "actor": "agent:test",
            "prompt": format!("Prompt {index}"),
            "response": format!("**Response {index}**\n\nOne more paragraph."),
            "activity": [],
            "links": [],
            "context": TurnContext::default(),
            "status": "Complete"
        }))
        .unwrap()
    }

    fn thread_window(count: usize, cx: &mut TestAppContext) -> (WindowHandle<Notebook>, ThreadId) {
        window_with_turns(px(850.), (0..count).map(saved_turn).collect(), cx)
    }

    fn window_with_turns(
        width: Pixels,
        turns: Vec<TurnRecord>,
        cx: &mut TestAppContext,
    ) -> (WindowHandle<Notebook>, ThreadId) {
        let target = ThreadId("test-thread".into());
        let project = cx.update(|cx| {
            cx.new(|_| {
                Project::with_threads(
                    PathBuf::from("/test-project"),
                    vec![AgentThread {
                        id: "test-thread".into(),
                        title: "Test thread".into(),
                        title_custom: false,
                        agent: AdapterConfig {
                            executable: "/test-adapter".into(),
                            arguments: vec![],
                        },
                        turns,
                        session: None,
                        updated: 0,
                    }],
                )
            })
        });
        let window = cx.open_window(size(width, px(600.)), |window, cx| {
            let mut notebook = Notebook::unconnected(None, cx);
            notebook.agents.binding_attempted = true;
            notebook.set_agent_project(Some(project), window, cx);
            notebook.select_agent(target.clone(), window, cx);
            notebook
        });
        (window, target)
    }

    #[gpui_kit::test]
    fn saved_reply_code_uses_the_workspace_panel_tint(cx: &mut TestAppContext) {
        use crate::preferences::{Material, Preferences, WorkspaceOpacity};
        use gpui_kit::component::ActiveTheme as _;

        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(Preferences {
                workspace_opacity: Some(WorkspaceOpacity::try_from(0).unwrap()),
                ..Preferences::default()
            });
        });
        let mut turn = saved_turn(0);
        turn.response = "```python\nprint('hello')\n```".into();
        let (window, target) = window_with_turns(px(950.), vec![turn], cx);
        let scroll = window
            .update(cx, |notebook, _, _| {
                notebook.agents.conversations[&target].scroll.clone()
            })
            .unwrap();
        let window = window.into();
        cx.run_until_parked();

        for material in [Material::Workspace, Material::Frame] {
            cx.update(|cx| {
                cx.global_mut::<Preferences>().material = material;
                cx.refresh_windows();
            });
            cx.update_window(window, |_, window, cx| {
                window.draw(cx).clear(cx);
                let tint = if material == Material::Frame {
                    cx.theme().muted
                } else {
                    Colors::from(cx).panel
                };
                assert_eq!(tint.a == 1., material == Material::Frame);
                let row = scroll
                    .bounds_for_item(0)
                    .unwrap()
                    .scale(window.scale_factor());
                let quads = window.painted_quads();
                let code = quads
                    .iter()
                    .find(|quad| {
                        quad.border_color == cx.theme().border
                            && quad.border_widths.left > Default::default()
                            && quad.border_widths.right > Default::default()
                            && quad.bounds.top() >= row.top()
                            && quad.bounds.bottom() <= row.bottom()
                    })
                    .expect("The reply draws a border around the fenced code.");
                assert!(
                    quads.iter().any(|quad| {
                        quad.bounds == code.bounds && quad.background.as_solid() == Some(tint)
                    }),
                    "The fenced code has the wrong background in {material:?} mode."
                );
            })
            .unwrap();
        }
    }

    #[gpui_kit::test]
    fn a_short_thread_starts_at_the_top_of_the_conversation(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, target) = thread_window(1, cx);
        cx.run_until_parked();
        window
            .update(cx, |notebook, _, _| {
                let scroll = &notebook.agents.conversations[&target].scroll;
                let row = scroll.bounds_for_item(0).unwrap();
                assert_eq!(row.top(), scroll.viewport_bounds().top());
                assert!(scroll.is_following_tail());
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn long_history_builds_the_same_rows_as_short_history(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let mut renders = Vec::new();
        for count in [100, 10_000] {
            let (window, target) = thread_window(count, cx);
            cx.run_until_parked();
            let count_rendered = window
                .update(cx, |notebook, _, cx| {
                    let transcript = &notebook.agents.conversations[&target];
                    assert_eq!(transcript.scroll.item_count(), count);
                    assert!(transcript.scroll.is_following_tail());
                    let newest = &transcript.markdown[&format!("turn-{}", count - 1)];
                    assert!(
                        newest
                            .text
                            .read(cx)
                            .rendered_text()
                            .as_str()
                            .starts_with("Response ")
                    );
                    assert!(!transcript.markdown.contains_key("turn-0"));
                    transcript.markdown_use
                })
                .unwrap();
            assert!(
                count_rendered < 50,
                "rendered {count_rendered} rows for {count} turns"
            );
            renders.push(count_rendered);
        }
        assert_eq!(renders[0], renders[1]);
    }

    #[gpui_kit::test]
    fn live_growth_and_saved_replacement_keep_the_reader_position(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, target) = thread_window(100, cx);
        cx.run_until_parked();
        let anchor = ListOffset {
            item_ix: 90,
            offset_in_item: px(17.),
        };
        window
            .update(cx, |notebook, _, cx| {
                notebook.agents.conversations[&target]
                    .scroll
                    .scroll_to(anchor);
                let project = notebook.agents.project.clone().unwrap();
                project.update(cx, |project, cx| {
                    let mut live = LiveTurn::fixture("turn-100", "Last prompt");
                    live.text = "First line".into();
                    project.live.insert(target.clone(), live);
                    project.turn_changed(&target, true, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        let assert_anchor = |cx: &mut TestAppContext| {
            window
                .update(cx, |notebook, _, _| {
                    let scroll = &notebook.agents.conversations[&target].scroll;
                    assert_eq!(scroll.logical_scroll_top(), anchor);
                    assert!(!scroll.is_following_tail());
                    assert_eq!(scroll.item_count(), 101);
                })
                .unwrap();
        };
        assert_anchor(cx);
        window
            .update(cx, |notebook, _, cx| {
                let project = notebook.agents.project.clone().unwrap();
                project.update(cx, |project, cx| {
                    let live = project.live.get_mut(&target).unwrap();
                    live.text.push_str(&"\nMore text".repeat(100));
                    live.status = TurnStatus::Complete;
                    project.turn_changed(&target, false, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        assert_anchor(cx);
        window
            .update(cx, |notebook, _, cx| {
                let project = notebook.agents.project.clone().unwrap();
                project.update(cx, |project, cx| {
                    project.threads[0].turns.push(saved_turn(100));
                    project.live.remove(&target);
                    project.turn_changed(&target, true, cx);
                });
            })
            .unwrap();
        cx.simulate_window_resize(window.into(), size(px(1000.), px(560.)));
        cx.run_until_parked();
        assert_anchor(cx);
        window
            .update(cx, |notebook, window, cx| {
                notebook.agents.conversations[&target]
                    .focus
                    .focus(window, cx);
            })
            .unwrap();
        cx.simulate_keystrokes(window.into(), "end");
        cx.run_until_parked();
        window
            .update(cx, |notebook, _, _| {
                let transcript = &notebook.agents.conversations[&target];
                assert!(transcript.scroll.is_following_tail());
                assert!(transcript.markdown.contains_key("turn-100"));
            })
            .unwrap();
        cx.simulate_keystrokes(window.into(), "home");
        cx.run_until_parked();
        window
            .update(cx, |notebook, _, _| {
                let transcript = &notebook.agents.conversations[&target];
                assert_eq!(
                    transcript.scroll.logical_scroll_top(),
                    ListOffset::default()
                );
                assert!(transcript.markdown.contains_key("turn-0"));
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn receipt_and_back_keep_reading_position_and_use_the_exact_run(cx: &mut TestAppContext) {
        use gpui_kit::base::test_support::snapshots;
        cx.update(gpui_kit::init);
        let (window, target) = thread_window(100, cx);
        cx.run_until_parked();
        let path = PathBuf::from("/test-project/book.tb");
        let anchor = ListOffset {
            item_ix: 88,
            offset_in_item: px(5.),
        };
        window
            .update(cx, |n, w, cx| {
                let mut state = crate::notebook::tests::state(1, "x = 1");
                state.path = Some(path.clone());
                n.receive(state, w, cx);
                n.agents.bound_path = Some(path.clone());
                n.agents.project.clone().unwrap().update(cx, |p, cx| {
                    p.threads[0].turns[89].links.push(NotebookLink {
                        notebook: path,
                        session: "test".into(),
                        cell: Some("cell".into()),
                        revision: Some(3),
                        edit: None,
                        run: Some("exact-run".into()),
                    });
                    p.turn_changed(&target, true, cx);
                });
                let conversation = &n.agents.conversations[&target];
                conversation.scroll.scroll_to(anchor);
                conversation.focus.focus(w, cx);
                n.agents
                    .detail
                    .as_ref()
                    .unwrap()
                    .update(cx, |_, cx| cx.notify());
            })
            .unwrap();
        cx.run_until_parked();
        let book = window
            .update(cx, |_, w, cx| {
                let book = cx.entity();
                w.replace_root(cx, |w, cx| Root::new(book.clone(), w, cx));
                book
            })
            .unwrap();
        let window = *window;
        cx.run_until_parked();
        window
            .update(cx, |_, w, cx| {
                book.read(cx).agents.conversations[&target]
                    .focus
                    .clone()
                    .focus(w, cx)
            })
            .unwrap();
        // Tab from the transcript onto the receipt, then activate its native button.
        let mut reached = false;
        for _ in 0..12 {
            cx.simulate_keystrokes(window, "tab");
            if window
                .update(cx, |_, w, _| {
                    snapshots(w).iter().any(|e| {
                        e.focused() == Some(true) && e.label() == Some("Inspect run · book.tb")
                    })
                })
                .unwrap()
            {
                reached = true;
                break;
            }
        }
        assert!(reached, "the exact run receipt must be keyboard reachable");
        let activate = |cx: &mut TestAppContext| {
            let mut visual = gpui_kit::VisualTestContext::from_window(window, cx);
            let enter = gpui_kit::Keystroke::parse("enter").unwrap();
            visual.simulate_event(gpui_kit::KeyDownEvent {
                keystroke: enter.clone(),
                is_held: false,
                prefer_character_input: false,
            });
            visual.simulate_event(gpui_kit::KeyUpEvent { keystroke: enter });
            cx.run_until_parked();
        };
        activate(cx);
        window
            .update(cx, |_, w, cx| {
                let n = book.read(cx);
                let review = n.agents.review.as_ref().unwrap();
                assert_eq!(review.link.run.as_deref(), Some("exact-run"));
                assert!(review.back.is_focused(w));
                assert_eq!(
                    n.agents.conversations[&target].scroll.logical_scroll_top(),
                    anchor
                );
            })
            .unwrap();
        activate(cx);
        window
            .update(cx, |_, w, cx| {
                let n = book.read(cx);
                assert!(n.agents.review.is_none());
                assert!(
                    n.agents.receipt_focus.as_ref().unwrap().focus.is_focused(w),
                    "Back restores the receipt button"
                );
                assert_eq!(n.agents.selected.as_ref(), Some(&target));
                assert_eq!(
                    n.agents.conversations[&target].scroll.logical_scroll_top(),
                    anchor
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn back_after_origin_closes_mounts_the_destination_transcript(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (source, target) = thread_window(100, cx);
        cx.run_until_parked();
        let anchor = ListOffset {
            item_ix: 21,
            offset_in_item: px(4.),
        };
        let (project, origin) = source
            .update(cx, |n, w, _| {
                let conversation = &n.agents.conversations[&target];
                conversation.scroll.scroll_to(anchor);
                let origin = ReviewReturn {
                    window: w.window_handle(),
                    target: target.clone(),
                    position: Some(conversation.position()),
                    receipt: None,
                };
                (n.agents.project.clone().unwrap(), origin)
            })
            .unwrap();
        let destination = cx.open_window(size(px(850.), px(600.)), move |w, cx| {
            let mut n = Notebook::unconnected(None, cx);
            let path = PathBuf::from("/test-project/other.tb");
            let mut state = crate::notebook::tests::state(3, "x = 2");
            state.path = Some(path.clone());
            n.receive(state, w, cx);
            n.agents.binding_attempted = true;
            n.agents.bound_path = Some(path.clone());
            n.set_agent_project(Some(project), w, cx);
            n.agents.navigation = Some((
                NotebookLink {
                    notebook: path,
                    session: "test".into(),
                    cell: Some("cell".into()),
                    revision: Some(3),
                    edit: None,
                    run: Some("run".into()),
                },
                Some(origin),
            ));
            n.finish_agent_navigation(w, cx);
            n
        });
        source.update(cx, |_, w, _| w.remove_window()).unwrap();
        cx.run_until_parked();
        destination
            .update(cx, |n, w, cx| {
                assert!(n.agents.conversations.is_empty());
                n.back_to_thread(w, cx);
            })
            .unwrap();
        cx.run_until_parked();
        destination
            .update(cx, |n, w, cx| {
                assert!(n.shell.pane_open);
                assert_eq!(n.agents.selected.as_ref(), Some(&target));
                let conversation = &n.agents.conversations[&target];
                assert!(conversation.focus.is_focused(w));
                assert_eq!(conversation.scroll.logical_scroll_top(), anchor);
                let link = NotebookLink {
                    notebook: n.path.clone().unwrap(),
                    session: "test".into(),
                    cell: Some("cell".into()),
                    revision: Some(3),
                    edit: None,
                    run: None,
                };
                n.follow_link(link, w, cx);
                assert!(!n.shell.pane_open);
                assert!(
                    n.fields["cell"]
                        .input
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(w)
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn eager_reference_builds_every_row_and_can_reach_the_tail(cx: &mut TestAppContext) {
        if !EAGER_REFERENCE {
            return;
        }
        cx.update(gpui_kit::init);
        let (window, target) = thread_window(100, cx);
        cx.run_until_parked();
        window
            .update(cx, |notebook, window, cx| {
                notebook.agents.conversations[&target]
                    .focus
                    .focus(window, cx);
            })
            .unwrap();
        cx.simulate_keystrokes(window.into(), "end");
        cx.run_until_parked();
        window
            .update(cx, |notebook, _, _| {
                let transcript = &notebook.agents.conversations[&target];
                let scroll = &transcript.eager;
                assert_eq!(transcript.markdown.len(), 100);
                assert!(scroll.max_offset().y > px(0.));
                assert_eq!(-scroll.offset().y, scroll.max_offset().y);
                assert_eq!(scroll.bottom_item(), 100);
            })
            .unwrap();
    }

    #[test]
    fn durable_running_turn_uses_the_live_row_until_finalized() {
        let mut turn = saved_turn(0);
        turn.status = TurnStatus::Running;
        let live = LiveTurn::fixture(&turn.id, "Live prompt");
        let saved = std::slice::from_ref(&turn);
        let rows = Turns::new(saved, Some(&live));
        assert_eq!(rows.len(), 1);
        assert!(matches!(rows.get(0), Some(Turn::Live(_))));
        turn.status = TurnStatus::Complete;
        let rows = Turns::new(std::slice::from_ref(&turn), Some(&live));
        assert_eq!(rows.len(), 1);
        assert!(matches!(rows.get(0), Some(Turn::Saved(_))));
    }

    #[test]
    fn extract_code_blocks_handles_python_sql_tilde_nested_and_unclosed_fences() {
        let reply = concat!(
            "Here is a fix using ```inline``` ticks:\n\n",
            "```python\n",
            "x = 1\n",
            "print(x)\n",
            "```\n\n",
            "And a SQL check:\n",
            "~~~postgres\n",
            "SELECT id FROM users;\n",
            "~~~\n\n",
            "````markdown\n",
            "```python\n",
            "nested = True\n",
            "```\n",
            "````\n\n",
            "```sql\n",
            "SELECT 42"
        );
        let blocks = extract_code_blocks(reply);
        assert_eq!(blocks.len(), 4);
        assert_eq!(blocks[0].language.as_deref(), Some("python"));
        assert_eq!(blocks[0].code, "x = 1\nprint(x)");
        assert_eq!(blocks[1].language.as_deref(), Some("postgres"));
        assert_eq!(blocks[1].code, "SELECT id FROM users;");
        assert_eq!(blocks[2].language.as_deref(), Some("markdown"));
        assert_eq!(blocks[2].code, "```python\nnested = True\n```");
        assert_eq!(blocks[3].language.as_deref(), Some("sql"));
        assert_eq!(blocks[3].code, "SELECT 42");

        assert_eq!(cell_kind_for_language(Some("python")), CellKind::Code);
        assert_eq!(cell_kind_for_language(None), CellKind::Code);
        assert_eq!(cell_kind_for_language(Some("sql")), CellKind::Sql);
        assert_eq!(cell_kind_for_language(Some("PostgreSQL")), CellKind::Sql);
        assert_eq!(cell_kind_for_language(Some("duckdb")), CellKind::Sql);
    }

    #[gpui_kit::test]
    fn saved_reply_code_blocks_render_action_strip_with_copy_replace_and_insert(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::{MouseButton, VisualTestContext, base::test_support::snapshots};

        cx.update(gpui_kit::init);
        let mut turn = saved_turn(0);
        turn.response =
            "Try this:\n```python\nanswer = 42\n```\nAnd query:\n```sql\nSELECT 1\n```".into();
        let (window, _target) = window_with_turns(px(950.), vec![turn], cx);
        window
            .update(cx, |notebook, window, cx| {
                notebook.receive(crate::notebook::tests::state(1, "x = 0"), window, cx);
                notebook.enter_now("cell", false, false, window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let (copy_centers, replace_centers) = window
            .update(cx, |_, window, _| {
                let snaps = snapshots(window);
                let mut copy: Vec<_> = snaps
                    .iter()
                    .filter(|e| e.label() == Some("Copy"))
                    .map(|e| e.bounds())
                    .collect();
                let mut replace: Vec<_> = snaps
                    .iter()
                    .filter(|e| e.label() == Some("Replace Cell"))
                    .map(|e| e.bounds())
                    .collect();
                let insert_count = snaps
                    .iter()
                    .filter(|e| e.label() == Some("Insert Below"))
                    .count();
                assert_eq!(copy.len(), 2);
                assert_eq!(replace.len(), 2);
                assert_eq!(insert_count, 2);
                copy.sort_by(|a, b| f32::from(a.origin.y).total_cmp(&f32::from(b.origin.y)));
                replace.sort_by(|a, b| f32::from(a.origin.y).total_cmp(&f32::from(b.origin.y)));
                (
                    [copy[0].center(), copy[1].center()],
                    [replace[0].center(), replace[1].center()],
                )
            })
            .unwrap();

        for (index, expected) in [(0, "answer = 42"), (1, "SELECT 1")] {
            let mut visual = VisualTestContext::from_window(window.into(), cx);
            visual.simulate_mouse_down(copy_centers[index], MouseButton::Left, Default::default());
            visual.simulate_mouse_up(copy_centers[index], MouseButton::Left, Default::default());
            cx.run_until_parked();
            assert_eq!(
                cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text())),
                Some(expected.into())
            );

            let mut visual = VisualTestContext::from_window(window.into(), cx);
            visual.simulate_mouse_down(
                replace_centers[index],
                MouseButton::Left,
                Default::default(),
            );
            visual.simulate_mouse_up(
                replace_centers[index],
                MouseButton::Left,
                Default::default(),
            );
            cx.run_until_parked();
            window
                .update(cx, |notebook, _, cx| {
                    assert_eq!(
                        notebook.fields["cell"].input.read(cx).value().as_ref(),
                        expected
                    );
                })
                .unwrap();
        }
    }
}
