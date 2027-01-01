use super::*;
use crate::{agent_runtime::TurnRecord, agent_ui::LiveTurn};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::text::{TextView, TextViewMotion, TextViewState, TextViewStyle};
use gpui_kit::{
    FollowMode, ListSizingBehavior, Pixels, Role, StyleRefinement, TestSupportExt as _,
    base::Scrollbar, list,
};
#[cfg(feature = "agent-benchmark")]
use gpui_kit::{ScrollHandle, point};
use std::{cell::Cell, rc::Rc, time::Instant};

// A build-only reference for measuring eager and virtualized rows in the same panel.
#[cfg(feature = "agent-benchmark")]
const EAGER_REFERENCE: bool = option_env!("TURBOBOOK_BENCH_EAGER").is_some();
const MARKDOWN_CACHE_ROWS: usize = 64;
const INLINE_PARSE_BYTES: usize = 2048;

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

pub(super) fn parse_fence_open(line: &str) -> Option<(char, usize, Option<String>)> {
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

pub(super) fn is_fence_close(line: &str, fence_char: char, fence_len: usize) -> bool {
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
            Self::Live(turn) => &turn.id,
        }
    }

    pub(super) fn revision(self) -> Option<(u64, u64)> {
        match self {
            Self::Saved(_) => None,
            Self::Live(turn) => Some(turn.live_revision()),
        }
    }
}

pub(super) struct Turns<'a> {
    saved: &'a [TurnRecord],
    live: Option<&'a LiveTurn>,
}

impl<'a> Turns<'a> {
    pub(super) fn new(
        mut saved: &'a [TurnRecord],
        mut live: Option<&'a LiveTurn>,
        live_unsaved: bool,
    ) -> Self {
        if let Some(last) = saved.last()
            && let Some(current) = live.filter(|turn| turn.id == last.id)
        {
            if last.status == TurnStatus::Running
                || (live_unsaved && *current.status() != last.status)
                || (*current.status() == TurnStatus::Complete && *current.status() != last.status)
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
    live_revision: Option<(u64, u64)>,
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

// The default rich text timer samples fades every 33 ms. Request the intervening
// display frames only while a visible reply has new, parsed text to reveal.
const REPLY_FADE: Duration = Duration::from_millis(180);

#[derive(Default)]
struct ReplyFade {
    changed: Cell<Option<Instant>>,
    pending: Cell<bool>,
}

impl ReplyFade {
    fn request(&self, now: Instant, reduced: bool) -> bool {
        if reduced
            || self
                .changed
                .get()
                .is_none_or(|start| now.duration_since(start) >= REPLY_FADE)
        {
            self.changed.set(None);
            return false;
        }
        !self.pending.replace(true)
    }

    fn animate(self: &Rc<Self>, view: &Entity<TextViewState>, window: &Window, cx: &App) {
        if !self.request(Instant::now(), cx.reduce_motion()) {
            return;
        }
        let fade = Rc::downgrade(self);
        let id = view.entity_id();
        window.on_next_frame(move |_, cx| {
            if let Some(fade) = fade.upgrade() {
                fade.pending.set(false);
                cx.notify(id);
            }
        });
    }
}

struct StreamingReply {
    turn: String,
    row: usize,
    revision: Option<(u64, u64)>,
    source: String,
    view: Entity<TextViewState>,
    fade: Rc<ReplyFade>,
    _parsed: Subscription,
}

pub(super) enum TextChange {
    Append(String),
    Replace(String),
    Unchanged,
}

impl StreamingReply {
    fn text_change(&self, revision: Option<(u64, u64)>, text: &str) -> TextChange {
        if self.revision.map(|(stream, _)| stream) != revision.map(|(stream, _)| stream) {
            return TextChange::Replace(text.to_owned());
        }
        // Verify prefix instead of slicing by source length so shorter,
        // equal-length, or mid-character replays after rejoin replace safely.
        match text.strip_prefix(&self.source) {
            Some("") => TextChange::Unchanged,
            Some(delta) => TextChange::Append(delta.to_owned()),
            None => TextChange::Replace(text.to_owned()),
        }
    }

    fn update_text(
        &mut self,
        revision: Option<(u64, u64)>,
        change: TextChange,
        _window: &Window,
        cx: &mut Context<Notebook>,
    ) {
        #[cfg(feature = "agent-benchmark")]
        let was_empty = self.source.is_empty();
        self.revision = revision;
        match change {
            TextChange::Append(delta) => {
                self.source.push_str(&delta);
                self.view.update(cx, |view, cx| view.push_str(&delta, cx));
            }
            TextChange::Replace(text) => {
                self.source = text;
                self.view
                    .update(cx, |view, cx| view.set_text(&self.source, cx));
            }
            TextChange::Unchanged => {}
        }
        #[cfg(feature = "agent-benchmark")]
        if was_empty && !self.source.is_empty() {
            Notebook::observe_stream(_window, cx);
        }
    }

    #[cfg(feature = "agent-benchmark")]
    fn record_text(&self, parsed_len: usize) {
        eprintln!(
            "tb-text {:.9} {} {}",
            objc2_quartz_core::CACurrentMediaTime(),
            self.source.len(),
            parsed_len
        );
    }
}

fn reply_view(view: &Entity<TextViewState>, colors: Colors, streaming: bool) -> AnyElement {
    let motion = if streaming {
        TextViewMotion::default()
            .with_stream_fade(REPLY_FADE)
            .with_stream_fade_easing(gpui_kit::base::Easing::EaseOut)
    } else {
        TextViewMotion::default()
    };
    let mut reply = TextView::new(view).selectable(true).motion(motion);
    if colors.panel.a < 1. {
        let code_block = StyleRefinement::default().bg(colors.panel);
        reply = reply.style(TextViewStyle::default().code_block(code_block));
    }
    reply.into_any_element()
}

struct Markdown {
    text: Entity<TextViewState>,
    preview: Option<Entity<TextViewState>>,
    segments: Vec<CachedSegment>,
    source: SharedString,
    revision: Option<(u64, u64)>,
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

pub(super) enum Section {
    Activity,
    Experiments,
}

pub(super) struct Conversation {
    scroll: ListState,
    pub(super) focus: FocusHandle,
    last: Option<TurnStamp>,
    streaming: Option<StreamingReply>,
    markdown: HashMap<String, Markdown>,
    markdown_use: u64,
    markdown_gen: u64,
    #[cfg(feature = "agent-benchmark")]
    eager: ScrollHandle,
    expanded_activity: HashSet<String>,
    pub(super) experiments: HashSet<String>,
}

#[derive(Clone)]
pub(super) struct ReadingPosition {
    anchor: ListOffset,
    following: bool,
}

impl Conversation {
    pub(super) fn scroll_to_reveal(&self, distance: Pixels) {
        #[cfg(feature = "agent-benchmark")]
        if EAGER_REFERENCE {
            let offset = self.eager.offset();
            let y = (offset.y - distance).clamp(-self.eager.max_offset().y, px(0.));
            self.eager.set_offset(point(offset.x, y));
            return;
        }
        self.scroll.scroll_by(distance);
    }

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
            streaming: None,
            markdown: HashMap::new(),
            markdown_use: 0,
            markdown_gen: 0,
            #[cfg(feature = "agent-benchmark")]
            eager: ScrollHandle::new(),
            expanded_activity: HashSet::new(),
            experiments: HashSet::new(),
        }
    }

    pub(super) fn latest_button(&self, cx: &Context<Notebook>) -> Option<Button> {
        #[cfg(feature = "agent-benchmark")]
        if EAGER_REFERENCE {
            return None;
        }
        if self.scroll.is_following_tail() || self.scroll.is_scrolled_to_end() == Some(true) {
            return None;
        }
        let scroll = self.scroll.clone();
        Some(
            action(
                "agent-latest",
                "↓ Latest",
                move |n, _, cx| {
                    scroll.set_follow_mode(FollowMode::Tail);
                    if let Some(detail) = &n.agents.detail {
                        detail.update(cx, |_, cx| cx.notify());
                    }
                },
                cx,
            )
            .secondary()
            .accessibility_label("Jump to the latest reply"),
        )
    }

    pub(super) fn activity_open(&self, turn: &str) -> bool {
        self.expanded_activity.contains(turn)
    }

    pub(super) fn toggle(&mut self, section: Section, turn: &str, row: usize) {
        let expanded = match section {
            Section::Activity => &mut self.expanded_activity,
            Section::Experiments => &mut self.experiments,
        };
        if !expanded.remove(turn) {
            expanded.insert(turn.into());
        }
        let position = self.position();
        self.invalidate(row);
        if !position.following && row < position.anchor.item_ix {
            self.restore_position(position);
        }
    }

    pub(super) fn sync(&mut self, turns: &Turns<'_>) {
        let old_count = self.scroll.item_count();
        let new_count = turns.len();
        let old_last = old_count.checked_sub(1);
        let tail = new_count.checked_sub(1).and_then(|index| turns.get(index));
        if old_count == new_count
            && match (&tail, &self.last) {
                (Some(turn), Some(last)) => {
                    turn.id() == last.id && turn.revision() == last.live_revision
                }
                (None, None) => true,
                _ => false,
            }
        {
            return;
        }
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

    pub(super) fn invalidate(&self, index: usize) {
        if index < self.scroll.item_count() {
            self.scroll.remeasure_items(index..index + 1);
        }
    }

    // End the project read before updating the text entity. Copy only the
    // appended bytes, including when several network chunks arrive per frame.
    pub(super) fn text_change(
        &self,
        turn: &str,
        revision: Option<(u64, u64)>,
        text: &str,
    ) -> TextChange {
        let Some(reply) = self.streaming.as_ref().filter(|r| r.turn == turn) else {
            return TextChange::Append(text.to_owned());
        };
        reply.text_change(revision, text)
    }

    // Feed an existing reply directly. Its parser notifies the view once the
    // new document is ready, so the old document needs no intervening layout.
    pub(super) fn update_stream_text(
        &mut self,
        project: &Entity<Project>,
        target: &ThreadId,
        window: &Window,
        cx: &mut Context<Notebook>,
    ) -> bool {
        let Some(turn) = project.read(cx).live.get(target) else {
            return false;
        };
        let Some(reply) = self
            .streaming
            .as_mut()
            .filter(|reply| turn.is_running() && turn.id == reply.turn)
        else {
            return false;
        };
        let revision = Some(turn.live_revision());
        let change = reply.text_change(revision, &turn.text);
        #[cfg(feature = "agent-benchmark")]
        let previous_parsed_len = reply.view.read(cx).rendered_text().source().len();
        reply.update_text(revision, change, window, cx);
        #[cfg(feature = "agent-benchmark")]
        reply.record_text(previous_parsed_len);
        true
    }

    pub(super) fn stream_reply(
        &mut self,
        row: usize,
        turn: &str,
        revision: Option<(u64, u64)>,
        change: TextChange,
        window: &Window,
        cx: &mut Context<Notebook>,
    ) -> AnyElement {
        if self.streaming.as_ref().is_none_or(|r| r.turn != turn) {
            let view = cx.new(|cx| TextViewState::markdown("", cx));
            let mut previous = view.read(cx).rendered_text();
            let parsed = cx.observe(&view, move |book, view, cx| {
                let Some(conversation) = book
                    .agents
                    .selected
                    .as_ref()
                    .and_then(|target| book.agents.conversations.get(target))
                else {
                    return;
                };
                let Some(reply) = conversation.streaming.as_ref().filter(|r| r.view == view) else {
                    return;
                };
                let current = view.read(cx).rendered_text();
                if !std::ptr::eq(previous.source(), current.source()) {
                    previous = current;
                    reply.fade.changed.set(Some(Instant::now()));
                    // The text entity already requests the repaint.
                    conversation.invalidate(reply.row);
                }
            });
            self.streaming = Some(StreamingReply {
                turn: turn.into(),
                row,
                revision,
                source: String::new(),
                view,
                fade: Rc::default(),
                _parsed: parsed,
            });
        }
        let reply = self.streaming.as_mut().expect("initialized stream");
        reply.row = row;
        reply.update_text(revision, change, window, cx);
        reply.fade.animate(&reply.view, window, cx);
        #[cfg(feature = "agent-benchmark")]
        reply.record_text(reply.view.read(cx).rendered_text().source().len());
        reply_view(&reply.view, Colors::from(cx), true)
    }

    pub(super) fn prepare_markdown(
        &mut self,
        row: usize,
        turn: &str,
        revision: Option<(u64, u64)>,
        source: SharedString,
        window: &mut Window,
        cx: &mut Context<Notebook>,
    ) -> AnyElement {
        let previous = self
            .streaming
            .take_if(|r| r.turn == turn)
            .filter(|r| r.source == source.as_ref())
            .map(|r| r.view);
        {
            #[cfg(feature = "agent-benchmark")]
            let evict_cache = !EAGER_REFERENCE;
            #[cfg(not(feature = "agent-benchmark"))]
            let evict_cache = true;
            if evict_cache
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
                cx.new(|cx| {
                    // Lay out short history entries once at their final height.
                    // Keep expensive documents on GPUI's background parser.
                    if content.len() <= INLINE_PARSE_BYTES {
                        return TextViewState::markdown(content, cx);
                    }
                    let mut view = TextViewState::markdown("", cx);
                    view.push_str(content, cx);
                    view
                })
            };

            let observe_view = |view: &Entity<TextViewState>,
                                expected_len: usize,
                                turn_id: &str,
                                cx: &mut Context<Notebook>| {
                if view.read(cx).rendered_text().source().len() == expected_len {
                    return None;
                }
                let id = turn_id.to_owned();
                let mut finished = false;
                Some(cx.observe(view, move |notebook, text, cx| {
                    if finished || text.read(cx).rendered_text().source().len() != expected_len {
                        return;
                    }
                    finished = true;
                    notebook.finish_conversation_markdown(&id, generation, cx);
                }))
            };

            let (text, segments, subscriptions) = if has_code_blocks {
                let mut cached_segments = Vec::with_capacity(parsed_segments.len());
                let mut subscriptions = Vec::with_capacity(parsed_segments.len());
                for segment in parsed_segments {
                    match segment {
                        ReplySegment::Markdown(md) => {
                            let expected_len = md.len();
                            let view = make_view(&md, cx);
                            subscriptions.extend(observe_view(&view, expected_len, turn, cx));
                            cached_segments.push(CachedSegment::Markdown {
                                view,
                                source_len: expected_len,
                            });
                        }
                        ReplySegment::Code { block, fenced } => {
                            let expected_len = fenced.len();
                            let view = make_view(&fenced, cx);
                            subscriptions.extend(observe_view(&view, expected_len, turn, cx));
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
                let view = previous
                    .clone()
                    .unwrap_or_else(|| make_view(source.as_ref(), cx));
                let sub = observe_view(&view, source.len(), turn, cx);
                (view, Vec::new(), sub.into_iter().collect())
            };

            self.markdown.insert(
                turn.into(),
                Markdown {
                    text,
                    preview: previous.clone(),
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
        self.cached_markdown(row, turn, revision, &source, Colors::from(cx), cx)
            .expect("newly cached reply")
    }

    pub(super) fn cached_markdown(
        &mut self,
        row: usize,
        turn: &str,
        revision: Option<(u64, u64)>,
        source: &str,
        colors: Colors,
        cx: &Context<Notebook>,
    ) -> Option<AnyElement> {
        let cached = self.markdown.get_mut(turn)?;
        self.markdown_use += 1;
        if cached.revision != revision {
            if cached.source.as_ref() != source {
                return None;
            }
            cached.revision = revision;
        }
        cached.last_used = self.markdown_use;
        cached.row = row;
        let render_view = |view: &Entity<TextViewState>| reply_view(view, colors, false);
        if !cached.is_ready(cx) {
            return Some(match &cached.preview {
                Some(view) => render_view(view),
                None => div().child(cached.source.clone()).into_any_element(),
            });
        }
        cached.preview = None;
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
        #[cfg(feature = "agent-benchmark")]
        let viewport = if EAGER_REFERENCE {
            self.eager.bounds()
        } else {
            scroll.viewport_bounds()
        };
        #[cfg(not(feature = "agent-benchmark"))]
        let viewport = scroll.viewport_bounds();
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
        #[cfg(feature = "agent-benchmark")]
        if EAGER_REFERENCE {
            let y = (-self.eager.offset().y + delta).clamp(px(0.), self.eager.max_offset().y);
            self.eager.set_offset(point(px(0.), -y));
            return true;
        }
        let y = -scroll.scroll_px_offset_for_scrollbar().y;
        match key {
            "home" => scroll.scroll_to(ListOffset::default()),
            "end" => scroll.set_follow_mode(FollowMode::Tail),
            _ if delta > px(0.) && y + delta >= scroll.max_offset_for_scrollbar().y => {
                scroll.set_follow_mode(FollowMode::Tail)
            }
            _ => scroll.scroll_by(delta),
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
        #[cfg_attr(not(feature = "agent-benchmark"), allow(unused_variables))] window: &mut Window,
        cx: &mut Context<Self>,
        min_height: Pixels,
    ) -> AnyElement {
        let conversation = self
            .agents
            .conversations
            .entry(target.clone())
            .or_insert_with(|| Conversation::new(cx));
        let turns = Self::conversation_turns(project.read(cx), target);
        conversation.sync(&turns);
        #[cfg(feature = "agent-benchmark")]
        let count = turns.len();
        let scroll = conversation.scroll.clone();
        let focus = conversation.focus.clone();
        #[cfg(feature = "agent-benchmark")]
        let eager = conversation.eager.clone();
        let conversation_target = target.clone();
        let view = cx.weak_entity();
        #[cfg(feature = "agent-benchmark")]
        let use_eager = EAGER_REFERENCE;
        #[cfg(not(feature = "agent-benchmark"))]
        let use_eager = false;
        let (rows, scrollbar) = if use_eager {
            #[cfg(feature = "agent-benchmark")]
            {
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
                    body = body
                        .child(self.render_conversation_turn(project, target, index, window, cx));
                }
                (body.into_any_element(), Scrollbar::vertical(&eager))
            }
            #[cfg(not(feature = "agent-benchmark"))]
            unreachable!()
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
            .test_support()
            .relative()
            .flex_1()
            .min_h(min_height)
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
    use crate::{
        agent_runtime::AgentThread, agent_ui::ProviderProgress, preferences::AdapterConfig,
    };
    use gpui_kit::{TestAppContext, WindowHandle, point, size};
    use serde_json::json;

    fn live_turn(id: &str, prompt: &str) -> LiveTurn {
        LiveTurn::new(
            id.into(),
            prompt.into(),
            crate::agent_runtime::TurnContext::default(),
        )
    }

    fn finish_live(live: &mut LiveTurn, status: TurnStatus) {
        live.state = crate::agent_ui::HostedTurnState::Finished {
            status,
            reload_in_flight: false,
            reload_error: None,
        };
    }

    #[test]
    fn stream_requests_one_frame_until_text_settles_and_honors_reduced_motion() {
        let fade = ReplyFade::default();
        let now = Instant::now();
        assert!(!fade.request(now, false));
        fade.changed.set(Some(now));
        assert!(fade.request(now, false));
        assert!(!fade.request(now, false));
        fade.pending.set(false);
        assert!(fade.request(now + Duration::from_millis(8), false));
        fade.pending.set(false);
        assert!(!fade.request(now + REPLY_FADE, false));
        fade.changed.set(Some(now + REPLY_FADE));
        assert!(!fade.request(now + REPLY_FADE, true));
        assert!(!fade.request(now + REPLY_FADE, false));
    }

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
                            cli: None,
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
    fn notebook_scroll_reuses_the_agent_view_between_chunks(cx: &mut TestAppContext) {
        use gpui_kit::{PlatformInput, ScrollDelta, ScrollEvent, TouchPhase};

        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let (window, target) = window_with_turns(px(1280.), vec![saved_turn(0)], cx);
        let project = window
            .update(cx, |book, window, cx| {
                let mut state = crate::notebook::tests::state(1, "epoch = 6");
                let cell = state.cells.pop().unwrap();
                state
                    .cells
                    .extend((0..20).map(|index| turbobook::protocol::Cell {
                        id: format!("cell-{index}"),
                        ..cell.clone()
                    }));
                book.receive(state, window, cx);
                book.agents.project.clone().unwrap()
            })
            .unwrap();
        let append = |text, cx: &mut TestAppContext| {
            project.update(cx, |project, cx| {
                project
                    .live
                    .entry(target.clone())
                    .or_insert_with(|| live_turn("live", "Which epoch?"))
                    .text
                    .push_str(text);
                cx.emit(ProjectEvent::ReplyAppended(target.clone()));
            });
        };
        append("**Epoch 6**", cx);
        cx.run_until_parked();

        let (before, position, renders) = window
            .update(cx, |book, _, _| {
                (
                    book.scroll.logical_scroll_top(),
                    book.scroll.viewport_bounds().center(),
                    book.agents.conversations[&target].markdown_use,
                )
            })
            .unwrap();
        assert!(renders > 0);
        cx.update_window(window.into(), |_, window, cx| {
            window.dispatch_event(
                PlatformInput::Scroll(ScrollEvent {
                    position,
                    delta: ScrollDelta::Pixels(point(px(0.), px(-180.))),
                    touch_phase: TouchPhase::Moved,
                    ..ScrollEvent::default()
                }),
                cx,
            );
        })
        .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |book, _, _| {
                assert_ne!(book.scroll.logical_scroll_top(), before);
                assert_eq!(book.agents.conversations[&target].markdown_use, renders);
            })
            .unwrap();

        let detail_notified = Rc::new(Cell::new(false));
        let (reply_view, _detail_observer) = window
            .update(cx, |book, _, cx| {
                let reply = book.agents.conversations[&target]
                    .streaming
                    .as_ref()
                    .unwrap();
                let notified = detail_notified.clone();
                let observer = cx.observe(book.agents.detail.as_ref().unwrap(), move |_, _, _| {
                    notified.set(true);
                });
                (reply.view.clone(), observer)
            })
            .unwrap();
        append(" is complete.", cx);
        window
            .update(cx, |book, _, cx| {
                let conversation = &book.agents.conversations[&target];
                let reply = conversation.streaming.as_ref().unwrap();
                assert_eq!(reply.source, "**Epoch 6** is complete.");
                assert_eq!(reply_view.read(cx).rendered_text().source(), "**Epoch 6**");
                assert_eq!(conversation.markdown_use, renders);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(!detail_notified.get());
        window
            .update(cx, |book, _, cx| {
                let conversation = &book.agents.conversations[&target];
                assert!(conversation.markdown_use > renders);
                let reply = conversation.streaming.as_ref().unwrap();
                assert_eq!(reply.view, reply_view);
                let rendered = reply.view.read(cx).rendered_text();
                assert_eq!(rendered.source(), "**Epoch 6** is complete.");
                assert_eq!(rendered.as_str().trim_end(), "Epoch 6 is complete.");
            })
            .unwrap();

        window
            .update(cx, |book, window, cx| book.close_pane(window, cx))
            .unwrap();
        append(" Loss fell.", cx);
        cx.run_until_parked();
        reply_view.read_with(cx, |reply, _| {
            assert_eq!(reply.rendered_text().source(), "**Epoch 6** is complete.");
        });
        window
            .update(cx, |book, window, cx| book.open_pane(window, cx))
            .unwrap();
        cx.run_until_parked();
        reply_view.read_with(cx, |reply, _| {
            assert_eq!(
                reply.rendered_text().source(),
                "**Epoch 6** is complete. Loss fell."
            );
        });
    }

    #[gpui_kit::test]
    fn provider_progress_keeps_stop_available_during_review(cx: &mut TestAppContext) {
        use crate::agent_runtime::ProviderPhase;
        use gpui_kit::base::test_support::snapshots;
        use std::time::{Duration, SystemTime};
        use turbobook::guided::{Action, Mode, Policy, Review, Submission};

        cx.update(gpui_kit::init);
        let (window, target) = thread_window(1, cx);
        let project = window
            .update(cx, |book, _, _| book.agents.project.clone().unwrap())
            .unwrap();
        let policy = Policy {
            mode: Mode::Explore,
            ..Policy::default()
        };
        project.update(cx, |p, cx| {
            let mut live = live_turn("turn-progress", "Plot loss");
            live.context.policy = Some(policy);
            live.provider = Some(ProviderProgress {
                started: SystemTime::now() - Duration::from_secs(137),
                phase: Some(ProviderPhase::Preparing { step: 1 }),
            });
            p.live.insert(target.clone(), live);
            p.turn_changed(&target, true, cx);
        });
        let labels = |cx: &mut TestAppContext| {
            cx.run_until_parked();
            window
                .update(cx, |_, win, _| {
                    snapshots(win)
                        .iter()
                        .filter_map(|e| e.label().map(str::to_owned))
                        .collect::<Vec<_>>()
                })
                .unwrap()
        };
        let preparing = labels(cx);
        assert!(preparing.iter().any(|s| s == "Explore · Preparing step 1"));
        assert!(preparing.iter().any(|s| s.starts_with("2m ")));
        assert_eq!(preparing.iter().filter(|s| *s == "Stop").count(), 1);

        window
            .update(cx, |book, _, cx| {
                book.agents.pending_reviews.push(Review {
                    id: "preview".into(),
                    actor: "agent:test".into(),
                    item: Submission {
                        turn: "turn-progress".into(),
                        request_id: "preview".into(),
                        policy,
                        anchor: None,
                        action: Action::Preview {
                            name: "history".into(),
                        },
                    },
                    decision: None,
                    runs: vec![],
                    cells: vec![],
                });
                book.agents
                    .detail
                    .as_ref()
                    .unwrap()
                    .update(cx, |_, cx| cx.notify());
            })
            .unwrap();
        let approval = labels(cx);
        assert!(approval.iter().any(|s| s == "Waiting for your approval"));
        assert_eq!(approval.iter().filter(|s| *s == "Stop").count(), 1);
        project.update(cx, |p, cx| p.cancel(&target, cx));
        assert!(labels(cx).iter().any(|s| s == "Stopping agent…"));
        project.update(cx, |p, cx| {
            finish_live(
                p.live.get_mut(&target).unwrap(),
                TurnStatus::Failed("Lost connection".into()),
            );
            p.turn_changed(&target, true, cx);
        });
        let failed = labels(cx);
        assert!(
            !failed
                .iter()
                .any(|s| s == "Stopping agent…" || s.starts_with("2m "))
        );
    }

    #[gpui_kit::test]
    fn stream_formats_in_place_and_waits_for_complete_code(cx: &mut TestAppContext) {
        use gpui_kit::base::test_support::snapshots;
        cx.update(gpui_kit::init);
        let (window, target) = thread_window(1, cx);
        cx.run_until_parked();
        let project = window
            .update(cx, |book, _, _| book.agents.project.clone().unwrap())
            .unwrap();
        let mut previous = None;
        for text in [
            "**Epoch 6**",
            "**Epoch 7**",
            "**Epoch 7**\n\n```python\nloss.min()\n```",
        ] {
            project.update(cx, |p, cx| {
                let live = p
                    .live
                    .entry(target.clone())
                    .or_insert_with(|| live_turn("new", "Which epoch?"));
                live.text = text.into();
                p.turn_changed(&target, true, cx);
            });
            cx.run_until_parked();
            window
                .update(cx, |book, win, cx| {
                    let live = book.agents.conversations[&target]
                        .streaming
                        .as_ref()
                        .unwrap();
                    let rendered = live.view.read(cx).rendered_text();
                    assert_eq!(rendered.source(), text);
                    assert!(rendered.as_str().starts_with("Epoch"));
                    if let Some(id) = previous {
                        assert_eq!(id, live.view.entity_id());
                    }
                    previous = Some(live.view.entity_id());
                    let controls = snapshots(win);
                    assert!(!controls.iter().any(|e| e.label() == Some("Insert Below")));
                    assert!(controls.iter().any(|e| e.label() == Some("Stop")));
                })
                .unwrap();
        }
        project.update(cx, |p, cx| {
            finish_live(p.live.get_mut(&target).unwrap(), TurnStatus::Complete);
            p.turn_changed(&target, true, cx);
        });
        cx.run_until_parked();
        window
            .update(cx, |book, win, _| {
                assert!(book.agents.conversations[&target].streaming.is_none());
                assert!(
                    snapshots(win)
                        .iter()
                        .any(|e| e.label() == Some("Insert Below"))
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn live_growth_and_saved_replacement_keep_the_reader_position(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store = crate::agent_runtime::ThreadStore::at(&root, &root.join("state")).unwrap();
        let created = store
            .create(
                "Long conversation",
                AdapterConfig {
                    cli: None,
                    executable: "/usr/bin/false".into(),
                    arguments: vec![],
                },
            )
            .unwrap();
        let thread_dir = std::fs::read_dir(root.join("state/threads"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let mut turns: Vec<_> = (0..100).map(saved_turn).collect();
        turns[89].links.push(NotebookLink {
            notebook: None,
            session: "test".into(),
            cell: None,
            revision: None,
            edit: None,
            run: Some("experiment".into()),
            interactive_chart: None,
        });
        let mut row = created.clone();
        row.turns = turns;
        std::fs::write(
            thread_dir.join(format!("{}.json", row.id)),
            serde_json::to_vec(&row).unwrap(),
        )
        .unwrap();
        let target = ThreadId(row.id.clone());
        let project = cx.new(|_| {
            let mut p = Project::with_threads(root.clone(), vec![row.clone()]);
            p.set_test_store(store);
            p
        });
        let window = cx.open_window(size(px(850.), px(600.)), |window, cx| {
            let mut notebook = Notebook::unconnected(None, cx);
            notebook.agents.binding_attempted = true;
            notebook.set_agent_project(Some(project.clone()), window, cx);
            notebook.select_agent(target.clone(), window, cx);
            notebook
        });
        window
            .update(cx, |book, window, cx| {
                book.receive(crate::notebook::tests::state(1, ""), window, cx);
                let id = "experiment".to_owned();
                book.runs.insert(
                    id.clone(),
                    RunView {
                        kind: ActorKind::Cli,
                        outputs: OutputRange {
                            owner: OutputOwner::Run { id: id.clone() },
                            count: 0,
                        },
                        run: Run {
                            id,
                            cell: None,
                            revision: None,
                            actor: "agent:test".into(),
                            source: "loss.min()\n".repeat(12),
                            started: true,
                            outputs: vec![],
                            outcome: Some(turbobook::protocol::Outcome::Succeeded),
                            duration_ms: Some(251),
                        },
                    },
                );
            })
            .unwrap();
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
                    let mut live = live_turn("turn-100", "Last prompt");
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
                notebook
                    .agents
                    .conversations
                    .get_mut(&target)
                    .unwrap()
                    .toggle(Section::Experiments, "turn-89", 89);
                let project = notebook.agents.project.clone().unwrap();
                project.update(cx, |project, cx| {
                    let live = project.live.get_mut(&target).unwrap();
                    live.text.push_str(&"\nMore text".repeat(100));
                    finish_live(live, TurnStatus::Complete);
                    project.turn_changed(&target, false, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        assert_anchor(cx);
        let saved_100 = saved_turn(100);
        row.turns.push(saved_100.clone());
        row.updated += 1;
        std::fs::write(
            thread_dir.join(format!("{}.json", row.id)),
            serde_json::to_vec(&row).unwrap(),
        )
        .unwrap();
        let verify = project.update(cx, |project, cx| {
            project.insert_test_unsaved_hosted_reply(
                &row.id,
                &saved_100.id,
                &saved_100.prompt,
                &saved_100.response,
                TurnStatus::Complete,
            );
            project.persist_and_verify_unsaved_replies(cx)
        });
        cx.spawn(|_| async move {
            let _ = verify.await;
        })
        .detach();
        cx.run_until_parked();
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
        let path = PathBuf::from("/test-project/book.tb");
        let mut turns: Vec<_> = (0..100).map(saved_turn).collect();
        turns[89].links.push(NotebookLink {
            notebook: Some(path.clone()),
            session: "test".into(),
            cell: Some("cell".into()),
            revision: Some(3),
            edit: None,
            run: Some("exact-run".into()),
            interactive_chart: None,
        });
        let (window, target) = window_with_turns(px(850.), turns, cx);
        cx.run_until_parked();
        let anchor = ListOffset {
            item_ix: 88,
            offset_in_item: px(5.),
        };
        window
            .update(cx, |n, w, cx| {
                let mut state = crate::notebook::tests::state(1, "x = 1");
                state.path = Some(path.clone());
                n.receive(state, w, cx);
                n.agents.bound_path = Some(path);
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
                    experiment: None,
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
                    notebook: Some(path),
                    session: "test".into(),
                    cell: Some("cell".into()),
                    revision: Some(3),
                    edit: None,
                    run: Some("run".into()),
                    interactive_chart: None,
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
                    notebook: n.path.clone(),
                    session: "test".into(),
                    cell: Some("cell".into()),
                    revision: Some(3),
                    edit: None,
                    run: None,
                    interactive_chart: None,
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

    #[cfg(feature = "agent-benchmark")]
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
        let live = live_turn(&turn.id, "Live prompt");
        let saved = std::slice::from_ref(&turn);
        let rows = Turns::new(saved, Some(&live), false);
        assert_eq!(rows.len(), 1);
        assert!(matches!(rows.get(0), Some(Turn::Live(_))));
        turn.status = TurnStatus::Complete;
        let rows = Turns::new(std::slice::from_ref(&turn), Some(&live), false);
        assert_eq!(rows.len(), 1);
        assert!(matches!(rows.get(0), Some(Turn::Saved(_))));
    }

    #[gpui_kit::test]
    fn rejoined_stream_with_shorter_or_mutated_text_replaces_without_panicking(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let window = cx.add_window(|_, cx| Notebook::unconnected(None, cx));
        window
            .update(cx, |_, _, cx| {
                let first = live_turn("turn-1", "Prompt");
                let rejoined = live_turn("turn-1", "Prompt");
                assert_ne!(first.live_revision(), rejoined.live_revision());

                let view = cx.new(|cx| TextViewState::markdown("", cx));
                let parsed = cx.observe(&view, |_, _, _| {});
                let reply = StreamingReply {
                    turn: "turn-1".into(),
                    row: 0,
                    revision: Some(first.live_revision()),
                    source: "hello 🌍 world".into(),
                    view,
                    fade: Rc::default(),
                    _parsed: parsed,
                };

                // Shorter non-empty replay at colliding revision falls back to Replace instead of slicing past end.
                assert!(matches!(
                    reply.text_change(Some(first.live_revision()), "hello"),
                    TextChange::Replace(ref s) if s == "hello"
                ));
                // Multi-byte UTF-8 boundary difference falls back to Replace cleanly.
                assert!(matches!(
                    reply.text_change(Some(first.live_revision()), "hello 🚀 world!"),
                    TextChange::Replace(ref s) if s == "hello 🚀 world!"
                ));
                // Equal-length mutated text falls back to Replace instead of emitting empty Append.
                assert!(matches!(
                    reply.text_change(Some(first.live_revision()), "HELLO 🌍 world"),
                    TextChange::Replace(ref s) if s == "HELLO 🌍 world"
                ));
                // Valid prefix extension at matching revision appends only the suffix.
                assert!(matches!(
                    reply.text_change(Some(first.live_revision()), "hello 🌍 world!"),
                    TextChange::Append(ref s) if s == "!"
                ));
                // Distinct stream identity on rejoin forces Replace even when prefix matches.
                assert!(matches!(
                    reply.text_change(Some(rejoined.live_revision()), "hello 🌍 world!"),
                    TextChange::Replace(ref s) if s == "hello 🌍 world!"
                ));
            })
            .unwrap();
    }

    #[test]
    fn split_reply_segments_handles_python_sql_tilde_nested_and_unclosed_fences() {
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
        let blocks: Vec<CodeBlock> = split_reply_segments(reply)
            .into_iter()
            .filter_map(|segment| match segment {
                ReplySegment::Code { block, .. } => Some(block),
                ReplySegment::Markdown(_) => None,
            })
            .collect();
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
        // Keep both action strips visible with the mode controls in the composer.
        cx.simulate_window_resize(window.into(), size(px(950.), px(760.)));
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
