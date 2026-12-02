use gpui_kit::{
    App, AppContext as _, Context, Entity, FollowMode, InteractiveElement as _, IntoElement,
    ListAlignment, ListSizingBehavior, ListState, ParentElement as _, Render, Role, ScrollEvent,
    SharedString, StatefulInteractiveElement as _, Styled as _, StyledText, WeakEntity, Window,
    base::{ElementExt as _, Scrollbar, SelectableText, TextSelectionScopeId},
    component::ActiveTheme as _,
    div, list, px,
};

use crate::{
    appearance::Colors,
    output::{StreamChannel, parse_ansi},
};

const LINE_HEIGHT: f32 = 20.;
const VISIBLE_LINES: usize = 12;
const MAX_HEIGHT: f32 = VISIBLE_LINES as f32 * LINE_HEIGHT;

#[derive(Clone, Copy)]
pub(crate) enum Pane {
    Cell,
    Activity,
}

pub(crate) struct Transcript {
    channel: StreamChannel,
    lines: Vec<SharedString>,
    partial: String,
    live: bool,
    panes: [Option<Entity<TranscriptPane>>; 2],
}

impl Transcript {
    #[cfg(test)]
    pub(crate) fn new(live: bool) -> Self {
        Self::with_channel(StreamChannel::Stdout, live)
    }

    pub(crate) fn with_channel(channel: StreamChannel, live: bool) -> Self {
        Self {
            channel,
            lines: Vec::new(),
            partial: String::new(),
            live,
            panes: [None, None],
        }
    }

    pub(crate) fn channel(&self) -> StreamChannel {
        self.channel
    }

    pub(crate) fn pane(source: &Entity<Self>, pane: Pane, cx: &mut App) -> Entity<TranscriptPane> {
        source.update(cx, |this, cx| {
            let count = this.count();
            this.panes[pane as usize]
                .get_or_insert_with(|| {
                    // GPUI uses the overdraw distance to size an inferred viewport on its first layout.
                    let scroll = ListState::new(count, ListAlignment::Top, px(MAX_HEIGHT));
                    if this.live {
                        scroll.set_follow_mode(FollowMode::Tail);
                    }
                    let source = cx.weak_entity();
                    cx.new(|_| TranscriptPane {
                        source,
                        scroll,
                        selection: TextSelectionScopeId::new(),
                    })
                })
                .clone()
        })
    }

    fn count(&self) -> usize {
        self.lines.len() + usize::from(!self.partial.is_empty())
    }

    fn append(&mut self, mut text: &str) {
        while let Some((line, rest)) = text.split_once('\n') {
            self.partial.push_str(line);
            self.lines.push(std::mem::take(&mut self.partial).into());
            text = rest;
        }
        self.partial.push_str(text);
    }

    pub(crate) fn extend(&mut self, chunks: impl Iterator<Item = SharedString>, cx: &mut App) {
        let stable = self.lines.len();
        let before = self.count();
        for chunk in chunks {
            self.append(&chunk);
        }
        let after = self.count();
        for pane in self.panes.iter().flatten() {
            pane.update(cx, |pane, cx| {
                if stable < before {
                    pane.scroll.remeasure_items(stable..before);
                }
                if before < after {
                    pane.scroll.splice(before..before, after - before);
                }
                cx.notify();
            });
        }
    }

    fn line(&self, index: usize) -> SharedString {
        self.lines
            .get(index)
            .cloned()
            .unwrap_or_else(|| self.partial.clone().into())
    }
}

pub(crate) struct TranscriptPane {
    source: WeakEntity<Transcript>,
    scroll: ListState,
    selection: TextSelectionScopeId,
}

impl TranscriptPane {
    fn line(
        &self,
        index: usize,
        channel: StreamChannel,
        text: SharedString,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let colors = Colors::from(cx);
        let text_color = match channel {
            StreamChannel::Stdout => cx.theme().foreground,
            StreamChannel::Stderr => colors.danger,
        };
        let (aria, content) = if text.contains('\x1b') {
            let (plain, highlights) = parse_ansi(&text, text_color, cx.theme().is_dark());
            (
                plain.clone(),
                StyledText::new(plain)
                    .with_highlights(highlights)
                    .into_any_element(),
            )
        } else {
            (
                text.clone(),
                SelectableText::new("transcript-line", text)
                    .document_order(index as u64)
                    .into_any_element(),
            )
        };
        div()
            .id(index)
            .role(Role::Label)
            .aria_label(aria)
            .on_scroll(cx.listener(Self::scroll_line))
            .min_h(px(LINE_HEIGHT))
            .line_height(px(LINE_HEIGHT))
            .font_family(cx.theme().mono_font_family.clone())
            .text_sm()
            .text_color(text_color)
            .child(content)
    }

    fn scroll_line(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let offset = -self.scroll.scroll_px_offset_for_scrollbar().y;
        let limit = self.scroll.max_offset_for_scrollbar().y;
        let target = (offset - event.delta.pixel_delta(px(LINE_HEIGHT)).y).clamp(px(0.), limit);
        if target != offset {
            self.scroll.scroll_by(target - offset);
            cx.stop_propagation();
            cx.notify();
        }
    }
}

impl Render for TranscriptPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let source = self.source.upgrade();
        let rows = list(self.scroll.clone(), move |index, _, cx| {
            let Some(source) = &source else {
                return div().into_any_element();
            };
            let transcript = source.read(cx);
            let channel = transcript.channel();
            let text = transcript.line(index);
            view.update(cx, |pane, cx| {
                pane.line(index, channel, text, cx).into_any_element()
            })
        })
        .with_sizing_behavior(ListSizingBehavior::Infer)
        .w_full()
        .max_h(px(MAX_HEIGHT));
        div()
            .relative()
            .w_full()
            .child(rows)
            .child(
                div().absolute().inset_0().child(
                    Scrollbar::vertical(&self.scroll)
                        .id("output-transcript-scrollbar")
                        .viewport_from_layout(),
                ),
            )
            .text_selection_scope(self.selection)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui_kit::test]
    fn first_draw_sizes_the_output_to_the_visible_lines(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{point, size};

        cx.update(gpui_kit::init);
        let cx = cx.add_empty_window();
        for live in [false, true] {
            for (lines, visible) in [(2, 2), (80, 12)] {
                let (_source, pane) = cx.update(|_, cx| {
                    let source = cx.new(|_| {
                        let mut transcript = Transcript::new(live);
                        transcript.append(&"line\n".repeat(lines));
                        transcript
                    });
                    let pane = Transcript::pane(&source, Pane::Cell, cx);
                    (source, pane)
                });
                cx.draw(point(px(0.), px(0.)), size(px(400.), px(300.)), |_, _| {
                    div().size_full().child(pane.clone()).into_any_element()
                });
                let height = cx.update(|_, cx| pane.read(cx).scroll.viewport_bounds().size.height);
                assert_eq!(
                    height,
                    px(visible as f32 * LINE_HEIGHT),
                    "live={live}, lines={lines}"
                );
            }
        }
    }

    #[gpui_kit::test]
    fn wheel_scrolls_the_output_until_it_reaches_a_boundary(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{AppContext as _, ScrollDelta, point, size};
        use std::{cell::Cell, rc::Rc};

        cx.update(gpui_kit::init);
        let cx = cx.add_empty_window();
        let (source, view) = cx.update(|_, cx| {
            let source = cx.new(|_| {
                let mut transcript = Transcript::new(false);
                transcript.append(&"line\n".repeat(80));
                transcript
            });
            let pane = Transcript::pane(&source, Pane::Cell, cx);
            (source, pane)
        });
        let parent_events = Rc::new(Cell::new(0));
        let draw = |cx: &mut gpui_kit::VisualTestContext| {
            let parent_events = parent_events.clone();
            cx.draw(point(px(0.), px(0.)), size(px(400.), px(300.)), |_, _| {
                div()
                    .w_full()
                    .h_full()
                    .on_scroll(move |_, _, _| parent_events.set(parent_events.get() + 1))
                    .child(view.clone())
                    .into_any_element()
            });
        };
        draw(cx);
        let wheel = |delta| ScrollEvent {
            position: point(px(10.), px(10.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(delta))),
            ..Default::default()
        };
        cx.simulate_event(wheel(20.));
        assert_eq!(parent_events.get(), 1);
        draw(cx);
        cx.simulate_event(wheel(-20.));
        assert_eq!(parent_events.get(), 1);
        assert!(cx.update(|_, cx| view.read(cx).scroll.logical_scroll_top().item_ix) > 0);
        let activity = cx.update(|_, cx| Transcript::pane(&source, Pane::Activity, cx));
        assert_eq!(
            cx.update(|_, cx| activity.read(cx).scroll.logical_scroll_top().item_ix),
            0
        );
    }

    #[gpui_kit::test]
    fn a_growing_partial_line_keeps_the_readers_offset(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            let source = cx.new(|_| Transcript::new(true));
            let pane = Transcript::pane(&source, Pane::Cell, cx);
            let other = Transcript::pane(&source, Pane::Activity, cx);
            let append = |text: &'static str, cx: &mut App| {
                source.update(cx, |log, cx| log.extend(std::iter::once(text.into()), cx));
            };
            append("first\nwrapped", cx);
            let position = gpui_kit::ListOffset {
                item_ix: 1,
                offset_in_item: px(40.),
            };
            pane.read(cx).scroll.scroll_to(position);
            append(" text\nnext", cx);
            assert_eq!(pane.read(cx).scroll.logical_scroll_top(), position);
            assert!(!pane.read(cx).scroll.is_following_tail());
            assert!(other.read(cx).scroll.is_following_tail());
            assert_eq!(other.read(cx).scroll.item_count(), 3);
        });
    }

    #[test]
    fn chunks_preserve_partial_lines_and_blank_lines() {
        let mut log = Transcript::new(true);
        for text in ["first", " row\n\nsec", "ond\n", "最後"] {
            log.append(text);
        }
        assert_eq!(
            log.lines,
            ["first row", "", "second"].map(SharedString::from)
        );
        assert_eq!(log.partial, "最後");
        assert_eq!(log.count(), 4);
    }

    #[gpui_kit::test]
    fn stderr_and_ansi_transcript_preserves_line_height(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{point, size};

        cx.update(gpui_kit::init);
        let cx = cx.add_empty_window();
        let (_source, pane) = cx.update(|_, cx| {
            let source = cx.new(|_| {
                let mut transcript = Transcript::with_channel(StreamChannel::Stderr, false);
                transcript.append("\x1b[31mwarning:\x1b[0m failed\nplain line\n");
                transcript
            });
            assert_eq!(source.read(cx).channel(), StreamChannel::Stderr);
            let pane = Transcript::pane(&source, Pane::Cell, cx);
            (source, pane)
        });
        cx.draw(point(px(0.), px(0.)), size(px(400.), px(300.)), |_, _| {
            div().size_full().child(pane.clone()).into_any_element()
        });
        let height = cx.update(|_, cx| pane.read(cx).scroll.viewport_bounds().size.height);
        assert_eq!(height, px(2. * LINE_HEIGHT));
    }
}
