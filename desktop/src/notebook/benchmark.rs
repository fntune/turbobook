//! Opt-in rendering benchmark for the generated scroll fixture.
//! The user starts the stream. This observes the run and scrolls the same GPUI
//! list as a wheel gesture. It never creates cells or submits code.
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::*;

impl Notebook {
    pub(crate) fn start_scroll_benchmark(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.controls.benchmark_started
            || !self
                .state
                .as_ref()
                .and_then(|s| s.active.as_ref())
                .and_then(|id| self.runs.get(id))
                .is_some_and(|r| r.run.cell.as_deref() == Some("keyboard-1"))
        {
            return;
        }
        self.controls.benchmark_started = true;
        let start = Instant::now();
        self.scroll_sample(start, start, 0, window, cx);
    }

    fn scroll_sample(
        &self,
        start: Instant,
        last: Instant,
        frames: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.weak_entity();
        window.on_next_frame(move |window, cx| {
            let _ = weak.update(cx, |this, cx| {
                let now = Instant::now();
                if frames == 0 || now.duration_since(start) >= Duration::from_secs(25) {
                    eprintln!(
                        "scroll-test time={:.6} elapsed={:.4} frames={frames} row={}",
                        SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .expect("system time")
                            .as_secs_f64(),
                        now.duration_since(start).as_secs_f64(),
                        this.scroll.logical_scroll_top().item_ix
                    );
                    if frames != 0 {
                        return;
                    }
                }
                this.scroll
                    .scroll_by(px(3200. * now.duration_since(last).as_secs_f32()));
                this.scroll_sample(start, now, frames + 1, window, cx);
                // A wheel event invalidates the enclosing list view only.
                let content = this.content_view.as_ref().expect("rendered notebook");
                content.update(cx, |_, cx| cx.notify());
            });
        });
    }
}

#[cfg(feature = "agent-benchmark")]
struct ScrollTrial {
    start: Instant,
    position: f32,
    next_sample_ms: u128,
    // The subscription lives exactly as long as the foreground scroll.
    focus: Option<Subscription>,
    measuring: bool,
}

#[cfg(feature = "agent-benchmark")]
impl Notebook {
    pub(super) fn observe_stream(window: &Window, cx: &Context<Self>) {
        let mode = match std::env::var("TURBOBOOK_AGENT_BENCHMARK") {
            Ok(mode) => mode,
            Err(std::env::VarError::NotPresent) => return,
            Err(error) => panic!("Invalid TURBOBOOK_AGENT_BENCHMARK: {error}"),
        };
        match mode.as_str() {
            "still" | "scroll" => {
                Self::measure_stream(&mode, window, cx);
                if mode == "scroll" {
                    let weak = cx.weak_entity();
                    window.on_next_frame(move |window, cx| {
                        let _ = weak.update(cx, |book, cx| book.begin_trial(None, window, cx));
                    });
                }
            }
            "foreground-scroll" => {
                let weak = cx.weak_entity();
                window.on_next_frame(move |window, cx| {
                    window.activate_window();
                    cx.activate(true);
                    // Activation is asynchronous. Let AppKit deliver the key-window event.
                    window.on_next_frame(move |window, cx| {
                        let _ = weak.update(cx, |book, cx| {
                            let focus = cx.observe_window_activation(window, |_, window, _| {
                                eprintln!(
                                    "tb-focus {:.9} {}",
                                    objc2_quartz_core::CACurrentMediaTime(),
                                    window.is_window_active()
                                );
                            });
                            book.begin_trial(Some(focus), window, cx);
                        });
                    });
                });
            }
            _ => panic!("TURBOBOOK_AGENT_BENCHMARK requires still, scroll or foreground-scroll"),
        }
    }

    fn measure_stream(mode: &str, window: &Window, cx: &Context<Self>) {
        eprintln!(
            "tb-stream {:.9} {} {mode} {} {:?} {:?}",
            objc2_quartz_core::CACurrentMediaTime(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time")
                .as_nanos(),
            window.is_window_active(),
            cx.power_mode(),
            cx.thermal_state(),
        );
    }

    fn begin_trial(&mut self, focus: Option<Subscription>, window: &Window, cx: &Context<Self>) {
        if self.controls.benchmark_started {
            return;
        }
        self.controls.benchmark_started = true;
        self.agent_sample(
            ScrollTrial {
                start: Instant::now(),
                position: 0.,
                next_sample_ms: 0,
                measuring: focus.is_none(),
                focus,
            },
            window,
            cx,
        );
    }

    fn agent_sample(&self, mut trial: ScrollTrial, window: &Window, cx: &Context<Self>) {
        let weak = cx.weak_entity();
        window.on_next_frame(move |window, cx| {
            let _ = weak.update(cx, |book, cx| {
                let duration = trial.start.elapsed();
                let elapsed = duration.as_secs_f32();
                // Measure five complete round trips inside six. This places motion
                // on both sides of the interval, even with a slow initial layout.
                if !trial.measuring && elapsed >= 1. {
                    Self::measure_stream("scroll", window, cx);
                    eprintln!("tb-foreground");
                    trial.measuring = true;
                }
                let top = book.scroll.logical_scroll_top();
                let now = objc2_quartz_core::CACurrentMediaTime();
                eprintln!(
                    "tb-step {:.9} {} {} {} {:?} {:?}",
                    now,
                    top.item_ix,
                    f32::from(top.offset_in_item),
                    window.is_window_active(),
                    cx.power_mode(),
                    cx.thermal_state(),
                );
                if elapsed >= if trial.focus.is_some() { 12. } else { 10. } {
                    book.controls.benchmark_started = false;
                    return;
                }
                // Sample the previous layout of the top cell at most ten times per second.
                // Use the same position as tb-step, before moving the list again.
                if duration.as_millis() >= trial.next_sample_ms {
                    trial.next_sample_ms = duration.as_millis() + 100;
                    if let Some(field) = book
                        .rows
                        .get(top.item_ix)
                        .and_then(|id| book.fields.get(id))
                    {
                        let editor = field.input.read(cx);
                        if let Some(shaped) = editor.laid_out_visual_rows() {
                            eprintln!(
                                "tb-editor {now:.9} {} {shaped} {}",
                                top.item_ix,
                                visual_line_count(editor),
                            );
                        }
                    }
                }
                // Travel 1,200 points and back each two seconds, independent of FPS.
                let position = 1200. * (1. - (elapsed % 2. - 1.).abs());
                book.scroll.scroll_by(px(position - trial.position));
                trial.position = position;
                book.agent_sample(trial, window, cx);
                let content = book.content_view.as_ref().expect("rendered notebook");
                content.update(cx, |_, cx| cx.notify());
            });
        });
    }
}
