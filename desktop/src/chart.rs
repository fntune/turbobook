//! Native presentation of aligned, uniformly sampled line series.
use std::{cell::Cell, ops::Range, rc::Rc, sync::Arc};

use gpui_kit::{
    App, AppContext as _, Context, Hsla, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, Render, RenderOnce, SharedString, StatefulInteractiveElement as _,
    Styled as _, WeakEntity, Window,
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        chart::AreaChart,
        plot::{
            AxisLabelPlacement, axis_gutter,
            label::TEXT_SIZE,
            scale::{Scale, ScalePoint},
        },
        separator::Separator,
    },
    div,
    prelude::FluentBuilder as _,
    px, relative, rgb,
};
use serde::Deserialize;

use crate::{
    appearance::Colors,
    notebook::Notebook,
    output::{Png, compact_number},
};

pub(crate) use turbobook::protocol::CHART_MIME as MIME;

#[derive(Deserialize)]
pub(crate) struct Chart {
    version: u8,
    title: String,
    xlabel: String,
    ylabel: String,
    x: Vec<f64>,
    series: Vec<Series>,
    marker: Option<Marker>,
}

#[derive(Deserialize)]
struct Series {
    name: String,
    values: Vec<f64>,
}

#[derive(Deserialize)]
struct Marker {
    index: usize,
    label: String,
    #[serde(flatten)]
    kind: MarkerKind,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum MarkerKind {
    Point { series: usize },
    Vertical { style: LineStyle },
}

#[derive(Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum LineStyle {
    Solid,
    Dashed,
}

impl Chart {
    pub(crate) fn parse(payload: &str) -> Option<Self> {
        if payload.len() > 512 * 1024 {
            return None;
        }
        let chart: Self = serde_json::from_str(payload).ok()?;
        let n = chart.x.len();
        let label = |s: &str| s.len() <= 128 && !s.chars().any(char::is_control);
        let number = |v: &f64| v.is_finite() && v.abs() <= 1e30;
        if chart.version != 1
            || !(2..=4096).contains(&n)
            || !(1..=8).contains(&chart.series.len())
            || n * chart.series.len() > 16384
            || !label(&chart.title)
            || !label(&chart.xlabel)
            || !label(&chart.ylabel)
            || !chart.x.iter().all(number)
            || chart.series.iter().any(|s| {
                !label(&s.name)
                    || s.name.trim().is_empty()
                    || s.values.len() != n
                    || !s.values.iter().all(number)
            }) || chart.marker.as_ref().is_some_and(|m| {
            m.index >= n
                || !label(&m.label)
                || matches!(m.kind, MarkerKind::Point { series } if series >= chart.series.len())
        }) {
            return None;
        }
        let step = chart.x[1] - chart.x[0];
        if step <= 0.
            || chart
                .x
                .windows(2)
                .any(|p| ((p[1] - p[0]) - step).abs() > step * 1e-8)
        {
            return None;
        }
        Some(chart)
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        self.x.len() * std::mem::size_of::<f64>()
            + self
                .series
                .iter()
                .map(|s| s.name.len() + s.values.len() * std::mem::size_of::<f64>())
                .sum::<usize>()
    }

    fn axis(&self) -> &str {
        if self.xlabel.is_empty() {
            "X"
        } else {
            &self.xlabel
        }
    }
}

#[derive(Clone, Copy)]
enum Action {
    Toggle(usize),
    ZoomIn,
    ZoomOut,
    Earlier,
    Later,
    Reset,
    Select(usize, bool),
}

#[derive(Clone, PartialEq)]
struct Selection {
    visible: Vec<bool>,
    range: Range<usize>,
    first: usize,
    second: usize,
}

impl Selection {
    fn new(chart: &Chart) -> Self {
        let end = chart.x.len();
        let first = chart.marker.as_ref().map_or(0, |m| m.index);
        Self {
            visible: vec![true; chart.series.len()],
            range: 0..end,
            first,
            second: if first == end - 1 { 0 } else { end - 1 },
        }
    }

    fn plot_offset(&self, index: usize) -> Option<f32> {
        self.range
            .contains(&index)
            .then(|| (index - self.range.start) as f32 / (self.range.len() - 1) as f32)
    }

    fn reference_line(&self, chart: &Chart) -> Option<(f32, LineStyle)> {
        let marker = chart.marker.as_ref()?;
        match marker.kind {
            MarkerKind::Vertical { style } => Some((self.plot_offset(marker.index)?, style)),
            MarkerKind::Point { .. } => None,
        }
    }

    fn marker_label<'a>(&self, chart: &'a Chart) -> Option<(usize, &'a str)> {
        let marker = chart.marker.as_ref()?;
        if marker.label.is_empty()
            || matches!(marker.kind, MarkerKind::Point { series } if !self.visible[series])
        {
            return None;
        }
        Some((marker.index, &marker.label))
    }

    fn domain(&self, chart: &Chart) -> (f64, f64) {
        let mut low = f64::INFINITY;
        let mut high = f64::NEG_INFINITY;
        for (s, visible) in chart.series.iter().zip(&self.visible) {
            if *visible {
                for y in &s.values[self.range.clone()] {
                    low = low.min(*y);
                    high = high.max(*y);
                }
            }
        }
        if low == high {
            let pad = if low == 0. { 1. } else { low.abs() * 0.05 };
            (low - pad, high + pad)
        } else {
            let pad = (high - low) * 0.06;
            let min = if low >= 0. {
                (low - pad).max(0.)
            } else {
                low - pad
            };
            (min, high + pad)
        }
    }

    fn key(&self, key: &str, compare: bool) -> Option<Action> {
        let point = if compare { self.second } else { self.first };
        let start = self.range.start;
        let end = self.range.end - 1;
        let next = match key {
            "left" => point.saturating_sub(1).clamp(start, end),
            "right" => (point + 1).clamp(start, end),
            "home" => start,
            "end" => end,
            _ => return None,
        };
        Some(Action::Select(next, compare))
    }

    fn apply(&mut self, action: Action, chart: &Chart) {
        let n = chart.x.len();
        let len = self.range.len();
        match action {
            Action::Toggle(i) => {
                if !self.visible[i] || self.visible.iter().filter(|v| **v).count() > 1 {
                    self.visible[i] = !self.visible[i];
                }
            }
            Action::ZoomIn | Action::ZoomOut => {
                let count = if matches!(action, Action::ZoomIn) {
                    len.div_ceil(2).max(2)
                } else {
                    (len * 2).min(n)
                };
                let center = if self.range.contains(&self.first) {
                    self.first
                } else {
                    self.range.start + len / 2
                };
                let start = center.saturating_sub(count / 2).min(n - count);
                self.range = start..start + count;
            }
            Action::Earlier | Action::Later => {
                let step = len.div_ceil(2);
                let start = if matches!(action, Action::Earlier) {
                    self.range.start.saturating_sub(step)
                } else {
                    (self.range.start + step).min(n - len)
                };
                self.range = start..start + len;
            }
            Action::Reset => *self = Self::new(chart),
            Action::Select(index, true) => self.second = index,
            Action::Select(index, false) => self.first = index,
        }
    }
}

#[derive(IntoElement)]
pub(crate) struct ChartOutput {
    pub chart: Arc<Chart>,
    pub original: Option<Png>,
    pub notebook: WeakEntity<Notebook>,
}

impl RenderOnce for ChartOutput {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        window.use_state(cx, move |window, cx: &mut Context<ChartView>| {
            let focus = cx.focus_handle();
            let selection = Selection::new(&self.chart);
            ChartView {
                _focus_listeners: [
                    cx.on_focus_in(&focus, window, |_, _, cx| cx.notify()),
                    cx.on_focus_out(&focus, window, |_, _, _, cx| cx.notify()),
                ],
                focus,
                domain: selection.domain(&self.chart),
                selection,
                opening: false,
                output: self,
            }
        })
    }
}

struct ChartView {
    focus: gpui_kit::FocusHandle,
    _focus_listeners: [gpui_kit::Subscription; 2],
    domain: (f64, f64),
    opening: bool,
    selection: Selection,
    output: ChartOutput,
}

// AreaChart copies its point scale for each series. Keep numeric coordinates in
// that scale and format only the ticks it actually labels.
#[derive(Clone, Copy, PartialEq)]
struct Tick(f64);

impl From<Tick> for SharedString {
    fn from(value: Tick) -> Self {
        compact_number(value.0).into()
    }
}

fn ink(i: usize, colors: Colors) -> Hsla {
    let palette = if colors.dark {
        [
            0x71b9ff, 0xffb067, 0x60dbc3, 0xc0a0ff, 0xf482a8, 0xb1d274, 0x68d2ed, 0xe7cf79,
        ]
    } else {
        [
            0x136dca, 0xb74e0a, 0x008571, 0x7851b6, 0xbc356d, 0x578122, 0x007f9d, 0x93700c,
        ]
    };
    rgb(palette[i]).into()
}

impl ChartView {
    fn change(&mut self, action: Action, cx: &mut Context<Self>) {
        let previous = self.selection.clone();
        self.selection.apply(action, &self.output.chart);
        if previous.visible != self.selection.visible || previous.range != self.selection.range {
            self.domain = self.selection.domain(&self.output.chart);
        }
        if previous != self.selection {
            cx.notify();
        }
    }

    fn open_original(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.opening {
            return;
        }
        let Some(original) = self.output.original.clone() else {
            return;
        };
        self.opening = true;
        cx.notify();
        let decode = cx.background_spawn(async move { original.decode() });
        cx.spawn_in(window, async move |view, cx| {
            let plot = decode.await;
            let _ = view.update_in(cx, |this, window, cx| {
                this.opening = false;
                cx.notify();
                let _ = this.output.notebook.update(cx, |n, cx| {
                    if let Some(plot) = plot {
                        n.open_plot_lightbox(plot, window, cx);
                    } else {
                        n.message = Some(
                            "Cannot open the original PNG. Run the plotting cell again.".into(),
                        );
                        cx.notify();
                    }
                });
            });
        })
        .detach();
    }

    fn plot(&self, colors: Colors) -> AreaChart<usize, Tick, f64> {
        let chart = self.output.chart.clone();
        let range = self.selection.range.clone();
        let axis = chart.clone();
        let title = chart.clone();
        let marker_index = self.selection.marker_label(&chart).map(|(index, _)| index);
        let mut plot = AreaChart::new(range.clone())
            .id("native-lines")
            .appear(false)
            .x(move |i| Tick(axis.x[*i]))
            .x_tick_count(range.len().min(5))
            .y_axis(true)
            .y_axis_label_placement(AxisLabelPlacement::Inside)
            .y_tick_format(|v| {
                if v.abs() >= 10000. || (v != 0. && v.abs() < 0.001) {
                    format!("{v:.1e}")
                } else {
                    format!("{v:.3}")
                }
            })
            .y_padding(0., 0.)
            .tooltip_title(move |i| {
                let heading = format!("{} {}", title.axis(), compact_number(title.x[*i]));
                if marker_index == Some(*i)
                    && let Some(marker) = &title.marker
                {
                    format!("{heading} · {}", marker.label).into()
                } else {
                    heading.into()
                }
            })
            .tooltip_value(|_, _, v| compact_number(v).into());
        for (i, s) in chart.series.iter().enumerate() {
            if !self.selection.visible[i] {
                continue;
            }
            let data = chart.clone();
            let color = ink(i, colors);
            plot = plot
                .y(move |j| data.series[i].values[*j])
                .name(s.name.clone())
                .stroke(color)
                .fill(color.opacity(0.045))
                .linear();
        }
        plot.y_domain(self.domain.0, self.domain.1)
    }
}

impl Render for ChartView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = Colors::from(cx);
        let mono = cx.theme().mono_font_family.clone();
        let chart = &self.output.chart;
        let state = &self.selection;
        let range = state.range.clone();
        let focused = self.focus.contains_focused(window, cx);
        let mut toolbar = div()
            .flex()
            .items_center()
            .flex_none()
            .when(!focused, |el| {
                el.opacity(0.).group_hover("chart-tools", |s| s.opacity(1.))
            });
        for (key, icon, tip, action, enabled) in [
            (
                "earlier",
                IconName::ChevronLeft,
                "Pan left",
                Action::Earlier,
                range.start > 0,
            ),
            (
                "later",
                IconName::ChevronRight,
                "Pan right",
                Action::Later,
                range.end < chart.x.len(),
            ),
            (
                "zoom-out",
                IconName::Minus,
                "Zoom out",
                Action::ZoomOut,
                range.len() < chart.x.len(),
            ),
            (
                "zoom-in",
                IconName::Plus,
                "Zoom in around the selected point",
                Action::ZoomIn,
                range.len() > 2,
            ),
            (
                "reset",
                IconName::RotateCw,
                "Reset chart",
                Action::Reset,
                true,
            ),
        ] {
            toolbar = toolbar.child(
                Button::new(key)
                    .ghost()
                    .xsmall()
                    .icon(icon)
                    .accessibility_label(tip)
                    .tooltip(tip)
                    .disabled(!enabled)
                    .on_click(cx.listener(move |view, _, _, cx| view.change(action, cx))),
            );
        }
        let has_original = self.output.original.is_some();
        let toolbar = div()
            .flex()
            .items_center()
            .flex_none()
            .child(toolbar)
            .child(
                Button::new("original")
                    .ghost()
                    .xsmall()
                    .icon(IconName::ExternalLink)
                    .accessibility_label(if has_original {
                        "Open original PNG"
                    } else {
                        "Original PNG unavailable"
                    })
                    .tooltip(if has_original {
                        "Open original PNG"
                    } else {
                        "Original PNG unavailable"
                    })
                    .disabled(self.opening || !has_original)
                    .on_click(cx.listener(|view, _, window, cx| view.open_original(window, cx))),
            );
        let heading = if !chart.title.is_empty() {
            chart.title.clone()
        } else if !chart.ylabel.is_empty() {
            chart.ylabel.clone()
        } else {
            chart.axis().to_string()
        };
        let extent = format!(
            "{} {}–{}",
            chart.axis(),
            compact_number(chart.x[range.start]),
            compact_number(chart.x[range.end - 1])
        );
        let summary = format!("{heading} · {extent}");
        let header = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(colors.foreground)
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .child(heading)
                    .id("chart-title")
                    .tooltip({
                        let summary = summary.clone();
                        move |w, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(summary.clone()).build(w, cx)
                        }
                    }),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(colors.muted)
                    .text_xs()
                    .child(extent),
            )
            .child(toolbar);
        // Use the same GPUI point scale for selection as the chart uses for hover.
        // Inside labels keep the entire element width in the horizontal domain.
        let bounds = Rc::new(Cell::new(None));
        let measured = bounds.clone();
        let indices = range.clone();
        let mut plot = div()
            .w_full()
            .h(px(182.))
            .relative()
            .on_children_prepainted(move |items, _, _| measured.set(items.first().copied()))
            .id("chart-surface")
            .cursor_crosshair()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |view, event: &gpui_kit::MouseDownEvent, window, cx| {
                    view.focus.focus(window, cx);
                    if let Some(rect) = bounds.get() {
                        let x = (event.position.x - rect.origin.x).as_f32();
                        let axis = ScalePoint::new(indices.clone(), [0., rect.size.width.as_f32()]);
                        let index = indices.start + axis.nearest_index(x);
                        view.change(Action::Select(index, event.modifiers.shift), cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .child(self.plot(colors));
        let guide = |offset| {
            div()
                .absolute()
                .bottom(px(24.))
                .left(relative(offset))
                .w_px()
        };
        let reference = state.reference_line(chart);
        if let Some((offset, style)) = reference {
            plot = plot.child(
                guide(offset)
                    .top_0()
                    .bottom(px(axis_gutter(px(TEXT_SIZE))))
                    .child(
                        Separator::vertical()
                            .color(colors.muted)
                            .when(style == LineStyle::Dashed, |line| line.dashed()),
                    ),
            );
        }
        if let Some(offset) = state.plot_offset(state.first)
            && Some(offset) != reference.map(|(offset, _)| offset)
        {
            plot = plot.child(guide(offset).top(px(6.)).bg(colors.ink(0.25)));
        }
        let numeric = |text: SharedString| {
            div()
                .w(px(74.))
                .flex_none()
                .truncate()
                .text_right()
                .font_family(mono.clone())
                .text_size(px(11.))
                .child(text)
        };
        let note = state
            .marker_label(chart)
            .filter(|(index, _)| *index == state.first)
            .map_or(chart.axis(), |(_, label)| label);
        let mut legend = div().flex().flex_col().gap_0p5().child(
            div()
                .flex()
                .items_center()
                .text_xs()
                .text_color(colors.muted)
                .child(div().flex_1().min_w_0().truncate().child(note.to_owned()))
                .child(numeric(Tick(chart.x[state.first]).into()))
                .child(numeric(Tick(chart.x[state.second]).into())),
        );
        for (i, series) in chart.series.iter().enumerate() {
            let visible = state.visible[i];
            let color = ink(i, colors);
            let label = format!(
                "{} {} series",
                if visible { "Hide" } else { "Show" },
                series.name
            );
            legend = legend.child(
                div()
                    .id(("series", i))
                    .tooltip({
                        let chart = chart.clone();
                        let (first, second) = (state.first, state.second);
                        move |w, cx| {
                            let series = &chart.series[i];
                            gpui_kit::component::tooltip::Tooltip::new(format!(
                                "{}   {}   {}",
                                series.name, series.values[first], series.values[second]
                            ))
                            .build(w, cx)
                        }
                    })
                    .flex()
                    .items_center()
                    .py_0p5()
                    .rounded(px(5.))
                    .cursor_pointer()
                    .role(gpui_kit::Role::Button)
                    .aria_label(label)
                    .focusable()
                    .tab_stop(true)
                    .border_1()
                    .border_color(gpui_kit::transparent_black())
                    .focus_visible(|el| el.border_color(colors.accent))
                    .when(!visible, |s| s.text_color(colors.muted))
                    .hover(|s| s.bg(colors.plate_fill(false)))
                    .on_click(cx.listener(move |view, _, _, cx| view.change(Action::Toggle(i), cx)))
                    .child(
                        div()
                            .size(px(8.))
                            .rounded_full()
                            .mr_2()
                            .border_1()
                            .border_color(color)
                            .when(visible, |s| s.bg(color)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_xs()
                            .child(series.name.clone()),
                    )
                    .child(numeric(compact_number(series.values[state.first]).into()))
                    .child(numeric(compact_number(series.values[state.second]).into())),
            );
        }
        div()
            .id("interactive-chart")
            .group("chart-tools")
            .aria_label(summary)
            .track_focus(&self.focus)
            .tab_stop(true)
            .border_1()
            .border_color(gpui_kit::transparent_black())
            .focus_visible(|el| el.border_color(colors.accent))
            .on_key_down(
                cx.listener(|view, event: &gpui_kit::KeyDownEvent, window, cx| {
                    let key = &event.keystroke;
                    let m = key.modifiers;
                    if view.focus.is_focused(window)
                        && !(m.alt || m.control || m.platform || m.function)
                        && let Some(action) = view.selection.key(&key.key, m.shift)
                    {
                        view.change(action, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .flex()
            .flex_col()
            .min_w_0()
            .w_full()
            .gap_2()
            .p_3()
            .text_color(colors.foreground)
            .text_sm()
            .rounded(px(10.))
            .bg(colors.card_fill(false))
            .child(header)
            .child(div().px_2().child(plot))
            .child(legend)
            .child(div().text_size(px(11.)).text_color(colors.muted).child(
                if focused && window.last_input_was_keyboard() {
                    "← → Select    ⇧← ⇧→ Compare"
                } else {
                    "Click to select  ·  Shift-click to compare"
                },
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::PresentedOutput;
    use serde_json::{Value, json};
    use turbobook::protocol::Output;

    fn fixture() -> Value {
        json!({
            "version":1, "title":"Loss", "xlabel":"Epoch", "ylabel":"Loss",
            "x":[1,2,3,4,5,6],
            "series":[
                {"name":"Train", "values":[5,4,3,2,1,0]},
                {"name":"Validation", "values":[5,4,3,2,1,2]}
            ],
            "marker":{"index":4,"series":1,"label":"Minimum"}
        })
    }

    fn vertical_fixture() -> Value {
        let mut chart = fixture();
        chart["marker"] = json!({"index":4,"style":"dashed","label":"Minimum"});
        chart
    }

    #[test]
    fn comparing_zooming_and_hiding_a_curve_affect_one_view_only() {
        let chart = Chart::parse(&fixture().to_string()).unwrap();
        let live = Selection::new(&chart);
        let mut explore = Selection::new(&chart);
        assert_eq!((live.first, live.second), (4, 5));
        explore.apply(Action::ZoomIn, &chart);
        assert_eq!(explore.range, 3..6);
        explore.apply(Action::Earlier, &chart);
        assert_eq!(explore.range, 1..4);
        explore.apply(Action::Select(2, false), &chart);
        explore.apply(Action::Select(3, true), &chart);
        assert_eq!((explore.first, explore.second), (2, 3));
        explore.apply(Action::Later, &chart);
        assert_eq!(explore.range, 3..6);
        explore.apply(Action::ZoomOut, &chart);
        assert_eq!(explore.range, 0..6);
        explore.apply(Action::Toggle(0), &chart);
        explore.apply(Action::Toggle(1), &chart);
        assert_eq!(explore.visible, [false, true]);
        assert_eq!(live.visible, [true, true]);
        assert_eq!((live.first, live.second), (4, 5));
        explore.apply(Action::Reset, &chart);
        assert!(explore == live);
    }

    #[test]
    fn arrow_keys_compare_inside_the_current_range_and_reveal_the_original_after_reset() {
        let chart = Chart::parse(&fixture().to_string()).unwrap();
        let mut selection = Selection::new(&chart);
        let original = selection.domain(&chart);
        selection.apply(Action::ZoomIn, &chart);
        assert_eq!(selection.range, 3..6);
        assert_ne!(original, selection.domain(&chart));
        for (key, compare) in [("home", false), ("left", false), ("left", true)] {
            selection.apply(selection.key(key, compare).unwrap(), &chart);
        }
        assert_eq!((selection.first, selection.second), (3, 4));
        assert!(selection.key("x", false).is_none());
        selection.apply(Action::Reset, &chart);
        assert_eq!(selection.domain(&chart), original);
    }

    #[test]
    fn checkpoint_line_stays_at_its_sample_after_comparison_and_series_changes() {
        let chart = Chart::parse(&vertical_fixture().to_string()).unwrap();
        let mut selection = Selection::new(&chart);
        assert_eq!((selection.first, selection.second), (4, 5));
        assert_eq!(selection.marker_label(&chart), Some((4, "Minimum")));
        assert!(matches!(
            selection.reference_line(&chart),
            Some((0.8, LineStyle::Dashed))
        ));
        selection.apply(Action::ZoomIn, &chart);
        selection.apply(Action::Select(5, false), &chart);
        selection.apply(Action::Select(3, true), &chart);
        selection.apply(Action::Toggle(1), &chart);
        assert_eq!((selection.first, selection.second), (5, 3));
        assert!(matches!(
            selection.reference_line(&chart),
            Some((0.5, LineStyle::Dashed))
        ));
        selection.apply(Action::Earlier, &chart);
        assert!(selection.reference_line(&chart).is_none());
        selection.apply(Action::Reset, &chart);
        assert_eq!((selection.first, selection.second), (4, 5));
    }

    #[test]
    fn malformed_charts_retain_the_original_png() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use std::io::Cursor;
        let mut png = Cursor::new(Vec::new());
        image::RgbaImage::new(1, 1)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let original = png.into_inner();
        let present = |chart: Value| {
            PresentedOutput::prepare(Output {
                data: [
                    ("image/png".into(), STANDARD.encode(&original)),
                    (MIME.into(), chart.to_string()),
                ]
                .into(),
                ..Output::default()
            })
        };
        assert!(matches!(present(fixture()), PresentedOutput::Chart(..)));
        assert!(matches!(
            present(vertical_fixture()),
            PresentedOutput::Chart(..)
        ));
        for (path, replacement) in [
            ("/version", json!(2)),
            ("/series/0/values", json!([])),
            ("/marker/index", json!(6)),
            ("/marker/series", json!(2)),
            ("/x/2", json!(2.1)),
            ("/x/0", json!(1e100)),
            ("/title", json!("a".repeat(129))),
            ("/series/0/name", json!("Hidden\nlabel")),
        ] {
            let mut bad = fixture();
            *bad.pointer_mut(path).unwrap() = replacement;
            let PresentedOutput::Plot(plot) = present(bad) else {
                panic!("accepted invalid field {path}")
            };
            assert_eq!(*plot.png_bytes, original);
        }
        for marker in [
            json!({"index":6,"style":"dashed","label":"Minimum"}),
            json!({"index":4,"style":"unknown","label":"Minimum"}),
            json!({"index":4,"style":"dashed","series":1,"label":"Minimum"}),
        ] {
            let mut bad = vertical_fixture();
            bad["marker"] = marker;
            let PresentedOutput::Plot(plot) = present(bad) else {
                panic!("accepted invalid reference marker")
            };
            assert_eq!(*plot.png_bytes, original);
        }
    }
}
