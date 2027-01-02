//! Keep the provider's current step visible even when the user scrolls up.
use super::*;
use crate::{
    agent_runtime::ProviderPhase,
    agent_ui::{HostedTurnState, LiveTurn, ObserverConnection, ReconnectPolicy},
};
use gpui_kit::{RenderOnce, Role, TestSupportExt as _};
use std::time::{Duration, SystemTime};
use turbobook::guided::Mode;

fn caption(turn: &LiveTurn, pending_review: bool) -> String {
    if let HostedTurnState::Running {
        connection,
        permissions,
        cancel_requested,
        ..
    } = &turn.state
    {
        if *cancel_requested {
            return "Stopping agent…".into();
        }
        match connection {
            ObserverConnection::Reconnecting { .. } => return "Reconnecting to agent…".into(),
            ObserverConnection::Disconnected { recovery, .. } => {
                return match recovery {
                    ReconnectPolicy::ManualRequired => {
                        "Connection lost — reconnect to check status".into()
                    }
                    ReconnectPolicy::AutoRetry { .. } => {
                        "Connection lost — still running on host".into()
                    }
                };
            }
            ObserverConnection::Connected { .. } => {}
        }
        if !permissions.is_empty() {
            return "Permission needed".into();
        }
    }
    let phase = turn.provider.and_then(|progress| progress.phase);
    if pending_review {
        // Explore proposals leave the user free to review after the summary.
        return if phase == Some(ProviderPhase::Summarizing) {
            "Writing reply · Review available".into()
        } else {
            "Waiting for your approval".into()
        };
    }
    match phase {
        Some(ProviderPhase::Preparing { step }) => {
            let mode = match turn.context.policy.map(|p| p.mode) {
                Some(Mode::Explore) => "Explore",
                Some(Mode::Live) => "Live",
                _ => "Agent",
            };
            format!("{mode} · Preparing step {step}")
        }
        Some(ProviderPhase::Summarizing) => "Writing reply…".into(),
        None => turn.activity.last().map_or_else(
            || "Waiting for the agent…".into(),
            |last| controls::activity_caption(last).into(),
        ),
    }
}

#[derive(IntoElement)]
pub(super) struct Progress {
    key: SharedString,
    caption: String,
    started: SystemTime,
}

pub(super) fn bar(turn: &LiveTurn, pending_review: bool) -> Option<Progress> {
    Some(Progress {
        started: turn.provider?.started,
        key: turn.id.clone().into(),
        caption: caption(turn, pending_review),
    })
}

impl RenderOnce for Progress {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            key,
            started,
            caption,
        } = self;
        let clock = window.use_keyed_state((ElementId::from("agent-elapsed"), key), cx, |_, _| {
            Elapsed {
                started,
                scheduled: false,
            }
        });
        row()
            .flex_nowrap()
            .min_w_0()
            .w_full()
            .text_size(agent_text_size(12., cx))
            .text_color(Colors::from(cx).accent)
            .child(
                div()
                    .id("agent-progress")
                    .role(Role::Label)
                    .aria_label(caption.clone())
                    .test_support()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(caption),
            )
            .child(clock)
    }
}

// Only this view redraws once per second. A hidden or finished turn owns no timer.
struct Elapsed {
    started: SystemTime,
    scheduled: bool,
}

fn elapsed_label(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    }
}

impl Render for Elapsed {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let elapsed = self.started.elapsed().unwrap_or_default();
        if !self.scheduled {
            self.scheduled = true;
            let remaining =
                Duration::from_secs(1) - Duration::from_nanos(elapsed.subsec_nanos().into());
            let tick = cx.background_executor().timer(remaining);
            cx.spawn(async move |view, cx| {
                tick.await;
                let _ = view.update(cx, |view, cx| {
                    view.scheduled = false;
                    cx.notify();
                });
            })
            .detach();
        }
        let label = elapsed_label(elapsed.as_secs());
        div()
            .id("agent-elapsed-label")
            .role(Role::Label)
            .aria_label(label.clone())
            .test_support()
            .flex_none()
            .text_color(Colors::from(cx).muted)
            .child(label)
    }
}
