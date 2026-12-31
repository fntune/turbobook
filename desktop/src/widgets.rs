use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

#[cfg(test)]
use gpui_kit::App;
use gpui_kit::{
    AnyElement, AppContext as _, Context, ElementId, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, Window,
    component::{
        ActiveTheme as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        input::{Input, InputEvent, InputState},
        menu::{DropdownMenu as _, PopupMenuItem},
        slider::{Slider, SliderEvent, SliderState},
        text::TextView,
    },
    div,
    prelude::FluentBuilder as _,
    px, relative,
};
use serde_json::Value;
use turbobook::protocol::Request;

use crate::{appearance::Colors, notebook::Notebook, view::output_button};

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum WidgetSpec {
    Input {
        widget_id: String,
        label: String,
        value: String,
    },
    Select {
        widget_id: String,
        label: String,
        value: Value,
        options: Vec<Value>,
    },
    Slider {
        widget_id: String,
        label: String,
        value: f64,
        min: f64,
        max: f64,
        step: f64,
        is_int: bool,
    },
    Checkbox {
        widget_id: String,
        label: String,
        value: bool,
    },
    Progress {
        label: String,
        current: f64,
        total: f64,
        percent: f64,
    },
    Markdown {
        text: String,
    },
}

impl WidgetSpec {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        let obj = serde_json::from_str::<Value>(raw).ok()?;
        let kind = obj.get("kind")?.as_str()?;
        let label = obj
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        match kind {
            "input" => {
                let widget_id = obj.get("widget_id")?.as_str()?.to_owned();
                if widget_id.is_empty() {
                    return None;
                }
                let value = match obj.get("value") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Null) | None => String::new(),
                    Some(other) => other.to_string(),
                };
                Some(Self::Input {
                    widget_id,
                    label,
                    value,
                })
            }
            "select" => {
                let widget_id = obj.get("widget_id")?.as_str()?.to_owned();
                if widget_id.is_empty() {
                    return None;
                }
                let options = obj
                    .get("options")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let value = obj
                    .get("value")
                    .cloned()
                    .or_else(|| options.first().cloned())
                    .unwrap_or(Value::Null);
                Some(Self::Select {
                    widget_id,
                    label,
                    value,
                    options,
                })
            }
            "slider" => {
                let widget_id = obj.get("widget_id")?.as_str()?.to_owned();
                if widget_id.is_empty() {
                    return None;
                }
                let min_v = obj.get("min");
                let max_v = obj.get("max");
                let step_v = obj.get("step");
                let val_v = obj.get("value");
                let min = min_v.and_then(Value::as_f64).unwrap_or(0.0);
                let max = max_v.and_then(Value::as_f64).unwrap_or(100.0);
                let step = step_v
                    .and_then(Value::as_f64)
                    .filter(|s| s.is_finite() && *s > 0.0)
                    .unwrap_or(1.0);
                let value = val_v.and_then(Value::as_f64).unwrap_or(min);
                let is_int = [min_v, max_v, step_v, val_v]
                    .into_iter()
                    .flatten()
                    .all(|v| v.is_i64() || v.is_u64());
                Some(Self::Slider {
                    widget_id,
                    label,
                    value,
                    min,
                    max: if max >= min { max } else { min },
                    step,
                    is_int,
                })
            }
            "checkbox" => {
                let widget_id = obj.get("widget_id")?.as_str()?.to_owned();
                if widget_id.is_empty() {
                    return None;
                }
                let value = obj.get("value").and_then(Value::as_bool).unwrap_or(false);
                Some(Self::Checkbox {
                    widget_id,
                    label,
                    value,
                })
            }
            "progress" => {
                let current = obj.get("current").and_then(Value::as_f64).unwrap_or(0.0);
                let total = obj.get("total").and_then(Value::as_f64).unwrap_or(0.0);
                let percent = obj
                    .get("percent")
                    .and_then(Value::as_f64)
                    .unwrap_or_else(|| {
                        if total > 0.0 {
                            (current / total).clamp(0.0, 1.0) * 100.0
                        } else {
                            0.0
                        }
                    });
                Some(Self::Progress {
                    label,
                    current,
                    total,
                    percent: percent.clamp(0.0, 100.0),
                })
            }
            "markdown" => {
                let text = obj
                    .get("text")
                    .or_else(|| obj.get("value"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                Some(Self::Markdown { text })
            }
            _ => None,
        }
    }

    pub(crate) fn widget_id(&self) -> Option<&str> {
        match self {
            Self::Input { widget_id, .. }
            | Self::Select { widget_id, .. }
            | Self::Slider { widget_id, .. }
            | Self::Checkbox { widget_id, .. } => Some(widget_id.as_str()),
            Self::Progress { .. } | Self::Markdown { .. } => None,
        }
    }

    pub(crate) fn plain_summary(&self) -> String {
        match self {
            Self::Input { label, value, .. } => format!("{label}: {value}"),
            Self::Select { label, value, .. } => {
                format!("{label}: {}", display_json_option(value))
            }
            Self::Slider {
                label,
                value,
                is_int,
                ..
            } => format!("{label}: {}", format_slider_number(*value, *is_int)),
            Self::Checkbox { label, value, .. } => format!("{label}: {value}"),
            Self::Progress {
                label,
                current,
                total,
                percent,
            } => {
                if label.is_empty() {
                    format!("{current}/{total} ({percent:.0}%)")
                } else {
                    format!("{label}: {current}/{total} ({percent:.0}%)")
                }
            }
            Self::Markdown { text } => text.clone(),
        }
    }
}

pub(crate) fn display_json_option(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_owned(),
        other => other.to_string(),
    }
}

pub(crate) fn format_slider_number(value: f64, is_int: bool) -> String {
    if is_int {
        format!("{}", value.round() as i64)
    } else if (value - value.round()).abs() < 1e-6 {
        format!("{:.1}", value)
    } else {
        format!("{:.3}", value)
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned()
    }
}

pub(crate) fn slider_json_value(value: f64, is_int: bool) -> Value {
    if is_int {
        Value::from(value.round() as i64)
    } else {
        serde_json::Number::from_f64(value)
            .map(Value::Number)
            .unwrap_or(Value::from(0))
    }
}

pub(crate) fn widget_update_request(
    widget_id: impl Into<String>,
    value: Value,
    client_id: Option<String>,
    sequence: Option<u64>,
    kernel_generation: Option<u64>,
) -> Request {
    Request::WidgetUpdate {
        widget_id: widget_id.into(),
        value,
        client_id,
        sequence,
        kernel_generation,
    }
}

const WIDGET_UPDATE_DEBOUNCE: Duration = Duration::from_millis(80);
/// Maximum total transmissions per widget update: 1 initial attempt + 2 backoff retries.
const WIDGET_RETRY_MAX_ATTEMPTS: u8 = 3;
const WIDGET_RETRY_BASE_DELAY: Duration = Duration::from_millis(250);

#[derive(Clone, Debug, PartialEq)]
struct PendingWidgetUpdate {
    value: Value,
    seq: u64,
    attempts: u8,
    kernel_generation: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
struct InFlightWidgetUpdate {
    update: PendingWidgetUpdate,
    obsolete: bool,
}

#[cfg(test)]
type DeferredWidgetReply = (
    String,
    PendingWidgetUpdate,
    u64,
    anyhow::Result<turbobook::protocol::Reply>,
);

fn is_widget_transport_error(error: &anyhow::Error) -> bool {
    if let Some(refusal) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<turbobook::protocol::SessionRefusal>())
    {
        return refusal.cause == Some(turbobook::protocol::ErrorCause::Disconnected);
    }
    true
}

struct CachedInputWidget {
    entity: gpui_kit::Entity<InputState>,
    last_spec_value: String,
    kernel_generation: Option<u64>,
}

struct CachedSliderWidget {
    entity: gpui_kit::Entity<SliderState>,
    min: f64,
    max: f64,
    step: f64,
    is_int: bool,
    last_spec_value: f64,
    kernel_generation: Option<u64>,
}

impl CachedSliderWidget {
    fn config_matches(
        &self,
        min: f64,
        max: f64,
        step: f64,
        is_int: bool,
        kernel_generation: Option<u64>,
    ) -> bool {
        self.min.to_bits() == min.to_bits()
            && self.max.to_bits() == max.to_bits()
            && self.step.to_bits() == step.to_bits()
            && self.is_int == is_int
            && self.kernel_generation == kernel_generation
    }
}

#[derive(Default)]
pub(crate) struct WidgetHost {
    pub values: HashMap<String, Value>,
    widget_generations: HashMap<String, Option<u64>>,
    inputs: HashMap<String, CachedInputWidget>,
    sliders: HashMap<String, CachedSliderWidget>,
    subscriptions: HashMap<String, Subscription>,
    syncing: HashSet<String>,
    next_update_seq: u64,
    resume_epoch: u64,
    needs_reconnect_flush: bool,
    pending_updates: HashMap<String, PendingWidgetUpdate>,
    in_flight_updates: HashMap<String, InFlightWidgetUpdate>,
    debounce_tasks: HashMap<String, Task<()>>,
    retry_tasks: HashMap<String, Task<()>>,
    failed_updates: HashMap<String, (PendingWidgetUpdate, String)>,
    #[cfg(test)]
    pub(crate) test_connected_sink: Option<Vec<(String, Value)>>,
    #[cfg(test)]
    pub(crate) test_dispatched_requests: Vec<(String, Value, String, u64)>,
    #[cfg(test)]
    pub(crate) test_dispatched_kernel_generations: Vec<Option<u64>>,
    #[cfg(test)]
    pub(crate) test_next_dispatch_errors: std::collections::VecDeque<anyhow::Error>,
    #[cfg(test)]
    pub(crate) test_defer_dispatch_errors: bool,
    #[cfg(test)]
    pub(crate) test_defer_dispatch_ok: bool,
    #[cfg(test)]
    test_deferred_replies: std::collections::VecDeque<DeferredWidgetReply>,
}

impl WidgetHost {
    fn next_seq(&mut self) -> u64 {
        self.next_update_seq = self.next_update_seq.wrapping_add(1).max(1);
        self.next_update_seq
    }

    pub(crate) fn clear(&mut self) {
        self.values.clear();
        self.widget_generations.clear();
        self.inputs.clear();
        self.sliders.clear();
        self.subscriptions.clear();
        self.syncing.clear();
        self.needs_reconnect_flush = false;
        self.pending_updates.clear();
        self.in_flight_updates.clear();
        self.debounce_tasks.clear();
        self.retry_tasks.clear();
        self.failed_updates.clear();
        #[cfg(test)]
        self.test_deferred_replies.clear();
    }

    pub(crate) fn bind_widget_generation(
        &mut self,
        widget_id: &str,
        kernel_generation: Option<u64>,
    ) {
        self.widget_generations
            .insert(widget_id.to_owned(), kernel_generation);
    }

    #[cfg(test)]
    pub(crate) fn widget_generation(&self, widget_id: &str) -> Option<Option<u64>> {
        self.widget_generations.get(widget_id).copied()
    }

    pub(crate) fn has_live_widgets(&self) -> bool {
        !self.values.is_empty()
            || !self.widget_generations.is_empty()
            || !self.inputs.is_empty()
            || !self.sliders.is_empty()
    }

    pub(crate) fn has_reconnect_work(&self) -> bool {
        self.needs_reconnect_flush
            || !self.pending_updates.is_empty()
            || !self.failed_updates.is_empty()
            || !self.in_flight_updates.is_empty()
    }

    pub(crate) fn mark_reconnect_pending(&mut self) {
        self.needs_reconnect_flush = true;
    }

    pub(crate) fn take_needs_reconnect_flush(&mut self) -> bool {
        std::mem::take(&mut self.needs_reconnect_flush)
    }

    fn take_ready_pending_updates_excluding(
        &mut self,
        excluded: &HashSet<String>,
    ) -> Vec<(String, PendingWidgetUpdate)> {
        let mut ready_ids: Vec<String> = self
            .pending_updates
            .keys()
            .filter(|id| {
                !excluded.contains(id.as_str())
                    && !self.debounce_tasks.contains_key(*id)
                    && !self.in_flight_updates.contains_key(*id)
            })
            .cloned()
            .collect();
        ready_ids.sort();
        let mut ready = Vec::with_capacity(ready_ids.len());
        for id in ready_ids {
            if let Some(update) = self.pending_updates.remove(&id) {
                ready.push((id, update));
            }
        }
        ready
    }

    fn take_in_flight_if_matching(
        &mut self,
        widget_id: &str,
        seq: u64,
    ) -> Option<InFlightWidgetUpdate> {
        let matches = self
            .in_flight_updates
            .get(widget_id)
            .is_some_and(|cur| cur.update.seq == seq);
        if matches {
            self.in_flight_updates.remove(widget_id)
        } else {
            None
        }
    }

    fn mark_server_spec_reset(&mut self, widget_id: &str) {
        self.debounce_tasks.remove(widget_id);
        self.retry_tasks.remove(widget_id);
        self.pending_updates.remove(widget_id);
        self.failed_updates.remove(widget_id);
        if let Some(in_flight) = self.in_flight_updates.get_mut(widget_id) {
            in_flight.obsolete = true;
        }
    }

    /// Move any in-flight widget updates whose RPC callbacks will be discarded by a
    /// session generation bump back into `pending_updates` (unless superseded by a
    /// newer queued update) so reconnecting to the same session flushes them.
    pub(crate) fn requeue_in_flight_on_disconnect(&mut self) {
        self.needs_reconnect_flush = true;
        self.retry_tasks.clear();
        let in_flight: Vec<(String, InFlightWidgetUpdate)> =
            self.in_flight_updates.drain().collect();
        for (id, entry) in in_flight {
            if entry.obsolete {
                continue;
            }
            let mut update = entry.update;
            update.attempts = 0;
            let superseded = self
                .pending_updates
                .get(&id)
                .is_some_and(|cur| cur.seq > update.seq);
            if !superseded {
                self.pending_updates.insert(id, update);
            }
        }
    }

    pub(crate) fn prune_id(&mut self, widget_id: &str) {
        self.values.remove(widget_id);
        self.widget_generations.remove(widget_id);
        self.inputs.remove(widget_id);
        self.sliders.remove(widget_id);
        self.subscriptions.remove(widget_id);
        self.subscriptions.remove(&format!("slider:{widget_id}"));
        self.syncing.remove(widget_id);
        self.pending_updates.remove(widget_id);
        self.in_flight_updates.remove(widget_id);
        self.debounce_tasks.remove(widget_id);
        self.retry_tasks.remove(widget_id);
        self.failed_updates.remove(widget_id);
    }

    /// Reconcile widget state against the set of widget IDs still present in the
    /// same session: preserve live values, cached GPUI controls, and pending 80 ms
    /// debounced updates for widgets in `keep`, and remove only obsolete widgets.
    pub(crate) fn retain_ids(&mut self, keep: &HashSet<String>) {
        let mut obsolete: HashSet<String> = HashSet::new();
        for id in self
            .values
            .keys()
            .chain(self.widget_generations.keys())
            .chain(self.inputs.keys())
            .chain(self.sliders.keys())
            .chain(self.pending_updates.keys())
            .chain(self.in_flight_updates.keys())
            .chain(self.debounce_tasks.keys())
            .chain(self.retry_tasks.keys())
            .chain(self.failed_updates.keys())
        {
            if !keep.contains(id.as_str()) {
                obsolete.insert(id.clone());
            }
        }
        for id in obsolete {
            self.prune_id(&id);
        }
    }

    /// Release evictable GPUI render caches for an offscreen widget while preserving
    /// its live value and any pending debounced IPC update.
    pub(crate) fn evict_render_cache(&mut self, widget_id: &str) {
        self.inputs.remove(widget_id);
        self.sliders.remove(widget_id);
        self.subscriptions.remove(widget_id);
        self.subscriptions.remove(&format!("slider:{widget_id}"));
        self.syncing.remove(widget_id);
    }

    #[cfg(test)]
    pub(crate) fn tracked_widget_count(&self) -> usize {
        self.values.len() + self.inputs.len() + self.sliders.len()
    }

    #[cfg(test)]
    pub(crate) fn render_cache_count(&self) -> usize {
        self.inputs.len() + self.sliders.len()
    }

    #[cfg(test)]
    pub(crate) fn has_pending_update(&self, widget_id: &str) -> bool {
        self.pending_updates.contains_key(widget_id)
    }

    #[cfg(test)]
    pub(crate) fn has_in_flight_update(&self, widget_id: &str) -> bool {
        self.in_flight_updates.contains_key(widget_id)
    }

    #[cfg(test)]
    pub(crate) fn in_flight_value(&self, widget_id: &str) -> Option<&Value> {
        self.in_flight_updates
            .get(widget_id)
            .map(|entry| &entry.update.value)
    }

    #[cfg(test)]
    pub(crate) fn has_debounce_task(&self, widget_id: &str) -> bool {
        self.debounce_tasks.contains_key(widget_id)
    }

    #[cfg(test)]
    pub(crate) fn has_retry_task(&self, widget_id: &str) -> bool {
        self.retry_tasks.contains_key(widget_id)
    }

    #[cfg(test)]
    pub(crate) fn failed_error(&self, widget_id: &str) -> Option<&str> {
        self.failed_updates
            .get(widget_id)
            .map(|(_, err)| err.as_str())
    }

    #[cfg(test)]
    pub(crate) fn pending_attempts(&self, widget_id: &str) -> Option<u8> {
        self.pending_updates.get(widget_id).map(|u| u.attempts)
    }

    #[cfg(test)]
    pub(crate) fn failed_attempts(&self, widget_id: &str) -> Option<u8> {
        self.failed_updates.get(widget_id).map(|(u, _)| u.attempts)
    }

    #[cfg(test)]
    pub(crate) fn deferred_reply_count(&self) -> usize {
        self.test_deferred_replies.len()
    }

    #[cfg(test)]
    pub(crate) fn cached_input_value(&self, widget_id: &str, cx: &App) -> Option<String> {
        self.inputs
            .get(widget_id)
            .map(|cached| cached.entity.read(cx).value().to_string())
    }

    #[cfg(test)]
    pub(crate) fn pending_value(&self, widget_id: &str) -> Option<&Value> {
        self.pending_updates.get(widget_id).map(|u| &u.value)
    }

    #[cfg(test)]
    pub(crate) fn pending_updates_for_test_insert(
        &mut self,
        widget_id: String,
        value: Value,
        cx: &App,
    ) {
        let seq = self.next_seq();
        let kernel_generation = self.widget_generations.get(&widget_id).copied().flatten();
        self.pending_updates.insert(
            widget_id.clone(),
            PendingWidgetUpdate {
                value,
                seq,
                attempts: 0,
                kernel_generation,
            },
        );
        let timer = cx.background_executor().timer(WIDGET_UPDATE_DEBOUNCE);
        let task = cx.background_spawn(async move {
            timer.await;
        });
        self.debounce_tasks.insert(widget_id, task);
    }
}

impl Notebook {
    fn widget_transport_connected(&self) -> bool {
        #[cfg(test)]
        {
            self.connected() || self.widgets.test_connected_sink.is_some()
        }
        #[cfg(not(test))]
        {
            self.connected()
        }
    }

    fn dispatch_widget_update(
        &mut self,
        widget_id: String,
        mut update: PendingWidgetUpdate,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if update.kernel_generation != self.kernel_generation {
            return;
        }
        // Strict invariant: NEVER dispatch widget updates while resumed replay is active
        // or the widget's output owner is still unverified (pending or failed hydration).
        if self.is_resumed_widget_replay_pending()
            || self.is_widget_awaiting_reconnect_verification(&widget_id)
        {
            self.widgets.retry_tasks.remove(&widget_id);
            let supersede = self
                .widgets
                .pending_updates
                .get(&widget_id)
                .is_none_or(|cur| update.seq >= cur.seq);
            if supersede {
                update.attempts = 0;
                self.widgets.pending_updates.insert(widget_id, update);
            }
            self.pending_reconnect_widget_flush = true;
            return;
        }
        // Strict invariant: at most one WidgetUpdate RPC in flight per widget_id.
        if self.widgets.in_flight_updates.contains_key(&widget_id) {
            let supersede = self
                .widgets
                .pending_updates
                .get(&widget_id)
                .is_none_or(|cur| update.seq >= cur.seq);
            if supersede {
                self.widgets.pending_updates.insert(widget_id, update);
            }
            return;
        }
        // Count the initial transmission as attempt 1 so max attempts is exactly
        // WIDGET_RETRY_MAX_ATTEMPTS total transmissions (1 initial + 2 backoff retries).
        update.attempts = update.attempts.saturating_add(1);
        let client_id = self.widget_client_id.clone();
        let kernel_generation = update.kernel_generation;
        #[cfg(test)]
        {
            self.widgets.test_dispatched_requests.push((
                widget_id.clone(),
                update.value.clone(),
                client_id.clone(),
                update.seq,
            ));
            self.widgets
                .test_dispatched_kernel_generations
                .push(kernel_generation);
        }
        let dispatch_epoch = self.widgets.resume_epoch;
        self.widgets.retry_tasks.remove(&widget_id);
        self.widgets.in_flight_updates.insert(
            widget_id.clone(),
            InFlightWidgetUpdate {
                update: update.clone(),
                obsolete: false,
            },
        );
        #[cfg(test)]
        if self.widgets.test_connected_sink.is_some() {
            if let Some(error) = self.widgets.test_next_dispatch_errors.pop_front() {
                if self.widgets.test_defer_dispatch_errors {
                    self.widgets.test_deferred_replies.push_back((
                        widget_id,
                        update,
                        dispatch_epoch,
                        Err(error),
                    ));
                } else {
                    let action = turbobook::feedback::Action::for_request(&widget_update_request(
                        widget_id.clone(),
                        update.value.clone(),
                        Some(client_id),
                        Some(update.seq),
                        kernel_generation,
                    ));
                    self.finish_widget_update_with_action(
                        widget_id,
                        update,
                        dispatch_epoch,
                        action,
                        Err(error),
                        window,
                        cx,
                    );
                }
                cx.notify();
                return;
            }
            if self.widgets.test_defer_dispatch_ok {
                self.widgets.test_deferred_replies.push_back((
                    widget_id,
                    update,
                    dispatch_epoch,
                    Ok(turbobook::protocol::Reply::Ok),
                ));
                cx.notify();
                return;
            }
            if let Some(sink) = &mut self.widgets.test_connected_sink {
                sink.push((widget_id.clone(), update.value.clone()));
            }
            let action = turbobook::feedback::Action::for_request(&widget_update_request(
                widget_id.clone(),
                update.value.clone(),
                Some(client_id),
                Some(update.seq),
                kernel_generation,
            ));
            self.finish_widget_update_with_action(
                widget_id,
                update,
                dispatch_epoch,
                action,
                Ok(turbobook::protocol::Reply::Ok),
                window,
                cx,
            );
            cx.notify();
            return;
        }
        let req = widget_update_request(
            widget_id.clone(),
            update.value.clone(),
            Some(client_id),
            Some(update.seq),
            kernel_generation,
        );
        let action = turbobook::feedback::Action::for_request(&req);
        self.request_remote(
            move |client| crate::connection::request(&client, req),
            move |this, result, window, cx| {
                this.finish_widget_update_with_action(
                    widget_id,
                    update,
                    dispatch_epoch,
                    action,
                    result,
                    window,
                    cx,
                );
                cx.notify();
            },
            window,
            cx,
        );
    }

    #[cfg(test)]
    pub(crate) fn deliver_deferred_widget_errors(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.deliver_all_deferred_widget_replies(window, cx);
    }

    #[cfg(test)]
    pub(crate) fn deliver_next_deferred_widget_reply(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((widget_id, update, dispatch_epoch, result)) =
            self.widgets.test_deferred_replies.pop_front()
        else {
            return false;
        };
        if result.is_ok()
            && let Some(sink) = &mut self.widgets.test_connected_sink
        {
            sink.push((widget_id.clone(), update.value.clone()));
        }
        let action = turbobook::feedback::Action::for_request(&widget_update_request(
            widget_id.clone(),
            update.value.clone(),
            Some(self.widget_client_id.clone()),
            Some(update.seq),
            update.kernel_generation,
        ));
        self.finish_widget_update_with_action(
            widget_id,
            update,
            dispatch_epoch,
            action,
            result,
            window,
            cx,
        );
        true
    }

    #[cfg(test)]
    pub(crate) fn deliver_all_deferred_widget_replies(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = self.widgets.test_deferred_replies.len();
        for _ in 0..count {
            if !self.deliver_next_deferred_widget_reply(window, cx) {
                break;
            }
        }
    }

    fn drain_ready_pending_widget_update(
        &mut self,
        widget_id: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.widget_transport_connected()
            || self.widgets.in_flight_updates.contains_key(widget_id)
            || self.widgets.debounce_tasks.contains_key(widget_id)
        {
            return;
        }
        if self.is_resumed_widget_replay_pending()
            || self.is_widget_awaiting_reconnect_verification(widget_id)
        {
            self.widgets.retry_tasks.remove(widget_id);
            if let Some(pending) = self.widgets.pending_updates.get_mut(widget_id) {
                pending.attempts = 0;
            }
            self.pending_reconnect_widget_flush = true;
            return;
        }
        if let Some(next) = self.widgets.pending_updates.remove(widget_id) {
            self.dispatch_widget_update(widget_id.to_owned(), next, window, cx);
        }
    }

    fn schedule_widget_retry(
        &mut self,
        widget_id: String,
        delay: Duration,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let id = widget_id.clone();
        let timer = cx.background_executor().timer(delay);
        let task = cx.spawn_in(window, async move |weak, cx| {
            timer.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                this.widgets.retry_tasks.remove(&id);
                this.drain_ready_pending_widget_update(&id, window, cx);
            });
        });
        self.widgets.retry_tasks.insert(widget_id, task);
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_widget_update_with_action(
        &mut self,
        widget_id: String,
        mut update: PendingWidgetUpdate,
        dispatch_epoch: u64,
        action: turbobook::feedback::Action,
        result: anyhow::Result<turbobook::protocol::Reply>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(in_flight) = self
            .widgets
            .take_in_flight_if_matching(&widget_id, update.seq)
        else {
            return;
        };
        let superseded_by_pending = self
            .widgets
            .pending_updates
            .get(&widget_id)
            .is_some_and(|pending| pending.seq > update.seq);
        match result {
            Ok(_) => {
                if self
                    .widgets
                    .failed_updates
                    .get(&widget_id)
                    .is_some_and(|(failed, _)| failed.seq <= update.seq)
                {
                    self.widgets.failed_updates.remove(&widget_id);
                }
                self.widgets.retry_tasks.remove(&widget_id);
                if superseded_by_pending {
                    self.drain_ready_pending_widget_update(&widget_id, window, cx);
                }
            }
            Err(error) => {
                if in_flight.obsolete || superseded_by_pending {
                    if superseded_by_pending {
                        self.drain_ready_pending_widget_update(&widget_id, window, cx);
                    }
                    return;
                }
                if is_widget_transport_error(&error) {
                    if self.is_resumed_widget_replay_pending()
                        || self.is_widget_awaiting_reconnect_verification(&widget_id)
                    {
                        // Reconnect replay or output re-hydration is still verifying whether this
                        // widget still exists; hold the update until verification finishes.
                        update.attempts = 0;
                        self.widgets.retry_tasks.remove(&widget_id);
                        self.widgets.pending_updates.insert(widget_id, update);
                        self.pending_reconnect_widget_flush = true;
                    } else if self.widgets.resume_epoch > dispatch_epoch
                        && self.widget_transport_connected()
                        && !self.widgets.debounce_tasks.contains_key(&widget_id)
                    {
                        // Session already resumed while the failing RPC was in flight;
                        // retry immediately on the resumed connection with fresh budget.
                        update.attempts = 0;
                        self.dispatch_widget_update(widget_id, update, window, cx);
                    } else if !self.widget_transport_connected() {
                        // Session disconnected; keep queued for reconnect/resume without spinning.
                        update.attempts = 0;
                        self.widgets.needs_reconnect_flush = true;
                        self.widgets.retry_tasks.remove(&widget_id);
                        self.widgets.pending_updates.insert(widget_id, update);
                    } else if update.attempts < WIDGET_RETRY_MAX_ATTEMPTS {
                        // Isolated transport failure on a connected session: schedule bounded
                        // exponential backoff retry (cancelled if superseded or widget pruned).
                        // `update.attempts` already counts the failed transmission (1 initial +
                        // up to 2 backoff retries = 3 total transmissions).
                        let delay = WIDGET_RETRY_BASE_DELAY
                            .saturating_mul(1u32 << update.attempts.saturating_sub(1).min(4));
                        self.widgets
                            .pending_updates
                            .insert(widget_id.clone(), update);
                        self.schedule_widget_retry(widget_id, delay, window, cx);
                    } else {
                        // Bounded retries exhausted: surface an explicit retryable error instead
                        // of staying silently queued forever.
                        self.widgets.retry_tasks.remove(&widget_id);
                        let detail = crate::connection::explain(action, &error);
                        self.message = Some(format!(
                            "Widget update failed after {WIDGET_RETRY_MAX_ATTEMPTS} attempts: {detail}"
                        ));
                        self.widgets
                            .failed_updates
                            .insert(widget_id, (update, detail));
                    }
                } else {
                    self.widgets.retry_tasks.remove(&widget_id);
                    self.message = Some(crate::connection::explain(action, &error));
                }
            }
        }
    }

    pub(crate) fn retry_failed_widget_update(
        &mut self,
        widget_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((mut update, _)) = self.widgets.failed_updates.remove(widget_id) else {
            return;
        };
        if update.kernel_generation != self.kernel_generation {
            cx.notify();
            return;
        }
        update.attempts = 0;
        self.widgets.retry_tasks.remove(widget_id);
        self.message = None;
        if self.widget_transport_connected()
            && !self.widgets.in_flight_updates.contains_key(widget_id)
            && !self.widgets.debounce_tasks.contains_key(widget_id)
        {
            self.widgets.pending_updates.remove(widget_id);
            self.dispatch_widget_update(widget_id.to_owned(), update, window, cx);
        } else {
            self.widgets
                .pending_updates
                .insert(widget_id.to_owned(), update);
            cx.notify();
        }
    }

    #[cfg(test)]
    pub(crate) fn flush_pending_widget_updates(&mut self, window: &Window, cx: &mut Context<Self>) {
        let none = HashSet::new();
        self.flush_verified_widget_updates(&none, window, cx);
    }

    pub(crate) fn flush_verified_widget_updates(
        &mut self,
        unverified_widgets: &HashSet<String>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if unverified_widgets.is_empty() {
            self.widgets.needs_reconnect_flush = false;
        }
        self.widgets.resume_epoch = self.widgets.resume_epoch.wrapping_add(1);
        if !self.widget_transport_connected() {
            return;
        }
        let verified_failed_ids: Vec<String> = self
            .widgets
            .failed_updates
            .keys()
            .filter(|id| !unverified_widgets.contains(id.as_str()))
            .cloned()
            .collect();
        let mut failed = Vec::with_capacity(verified_failed_ids.len());
        for id in verified_failed_ids {
            if let Some((mut update, _)) = self.widgets.failed_updates.remove(&id) {
                update.attempts = 0;
                failed.push((id, update));
            }
        }
        for (id, update) in failed {
            if update.kernel_generation != self.kernel_generation {
                continue;
            }
            let superseded = self
                .widgets
                .pending_updates
                .get(&id)
                .is_some_and(|cur| cur.seq > update.seq)
                || self
                    .widgets
                    .in_flight_updates
                    .get(&id)
                    .is_some_and(|cur| cur.update.seq > update.seq);
            if !superseded {
                self.widgets.pending_updates.insert(id, update);
            }
        }
        for (widget_id, mut update) in self
            .widgets
            .take_ready_pending_updates_excluding(unverified_widgets)
        {
            self.widgets.retry_tasks.remove(&widget_id);
            if update.kernel_generation != self.kernel_generation {
                continue;
            }
            update.attempts = 0;
            self.dispatch_widget_update(widget_id, update, window, cx);
        }
    }

    #[cfg(test)]
    fn effective_widget_generation(&self, widget_id: &str) -> Option<u64> {
        self.widgets
            .widget_generation(widget_id)
            .unwrap_or(self.kernel_generation)
    }

    #[cfg(test)]
    pub(crate) fn schedule_widget_update(
        &mut self,
        widget_id: String,
        value: Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let producing_generation = self.effective_widget_generation(&widget_id);
        self.schedule_widget_update_for_generation(
            widget_id,
            value,
            producing_generation,
            window,
            cx,
        );
    }

    pub(crate) fn schedule_widget_update_for_generation(
        &mut self,
        widget_id: String,
        value: Value,
        producing_generation: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if producing_generation != self.kernel_generation {
            return;
        }
        self.widgets
            .bind_widget_generation(&widget_id, producing_generation);
        let seq = self.widgets.next_seq();
        self.widgets.retry_tasks.remove(&widget_id);
        self.widgets.failed_updates.remove(&widget_id);
        self.widgets.values.insert(widget_id.clone(), value.clone());
        self.widgets.pending_updates.insert(
            widget_id.clone(),
            PendingWidgetUpdate {
                value,
                seq,
                attempts: 0,
                kernel_generation: producing_generation,
            },
        );
        if !self.widget_transport_connected() {
            self.widgets.needs_reconnect_flush = true;
            self.widgets.debounce_tasks.remove(&widget_id);
            cx.notify();
            return;
        }
        let id = widget_id.clone();
        let timer = cx.background_executor().timer(WIDGET_UPDATE_DEBOUNCE);
        let task = cx.spawn_in(window, async move |weak, cx| {
            timer.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                this.widgets.debounce_tasks.remove(&id);
                // If the session disconnected or an earlier update is still in flight for this
                // widget, keep the pending value so reconnect or completion of the in-flight RPC
                // dispatches it strictly in order.
                this.drain_ready_pending_widget_update(&id, window, cx);
            });
        });
        self.widgets.debounce_tasks.insert(widget_id, task);
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn send_widget_update(
        &mut self,
        widget_id: String,
        value: Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let producing_generation = self.effective_widget_generation(&widget_id);
        self.send_widget_update_for_generation(widget_id, value, producing_generation, window, cx);
    }

    pub(crate) fn send_widget_update_for_generation(
        &mut self,
        widget_id: String,
        value: Value,
        producing_generation: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if producing_generation != self.kernel_generation {
            return;
        }
        self.widgets
            .bind_widget_generation(&widget_id, producing_generation);
        let seq = self.widgets.next_seq();
        let update = PendingWidgetUpdate {
            value: value.clone(),
            seq,
            attempts: 0,
            kernel_generation: producing_generation,
        };
        self.widgets.debounce_tasks.remove(&widget_id);
        self.widgets.retry_tasks.remove(&widget_id);
        self.widgets.failed_updates.remove(&widget_id);
        self.widgets.values.insert(widget_id.clone(), value);
        if self.widget_transport_connected()
            && !self.widgets.in_flight_updates.contains_key(&widget_id)
        {
            self.widgets.pending_updates.remove(&widget_id);
            self.dispatch_widget_update(widget_id, update, window, cx);
        } else {
            if !self.widget_transport_connected() {
                self.widgets.needs_reconnect_flush = true;
            }
            self.widgets.pending_updates.insert(widget_id, update);
            cx.notify();
        }
    }

    fn wrap_widget_with_error(
        &self,
        widget_id: &str,
        element: AnyElement,
        colors: Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let verification_error = self.widget_verification_error(widget_id);
        let failed_update = self
            .widgets
            .failed_updates
            .get(widget_id)
            .map(|(_, detail)| detail.clone());
        if verification_error.is_none() && failed_update.is_none() {
            return element;
        }
        let mut container = div().flex().flex_col().gap(px(4.)).child(element);
        if let Some(detail) = verification_error {
            let retry_id = widget_id.to_owned();
            let message = format!("Widget verification failed: {detail}");
            container = container.child(
                div()
                    .id((
                        ElementId::from("widget-verify-error"),
                        SharedString::from(widget_id.to_owned()),
                    ))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .px_3()
                    .py(px(4.))
                    .border_1()
                    .border_color(colors.warning.opacity(0.45))
                    .bg(colors.warning.opacity(0.08))
                    .child(
                        div()
                            .id((
                                ElementId::from("widget-verify-error-text"),
                                SharedString::from(widget_id.to_owned()),
                            ))
                            .role(gpui_kit::Role::Label)
                            .aria_label(message.clone())
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(colors.warning)
                            .child(message),
                    )
                    .child(
                        Button::new((
                            ElementId::from("widget-verify-retry"),
                            SharedString::from(widget_id.to_owned()),
                        ))
                        .xsmall()
                        .ghost()
                        .label("Retry")
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.retry_unverified_widget_owners(&retry_id, window, cx);
                            },
                        )),
                    ),
            );
        }
        if let Some(detail) = failed_update {
            let retry_id = widget_id.to_owned();
            let message = format!("Update failed: {detail}");
            container = container.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .px_3()
                    .py(px(4.))
                    .border_1()
                    .border_color(colors.danger.opacity(0.45))
                    .bg(colors.danger.opacity(0.08))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(colors.danger)
                            .child(message),
                    )
                    .child(
                        Button::new((
                            ElementId::from("widget-retry"),
                            SharedString::from(widget_id.to_owned()),
                        ))
                        .xsmall()
                        .ghost()
                        .label("Retry")
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.retry_failed_widget_update(&retry_id, window, cx);
                            },
                        )),
                    ),
            );
        }
        container.into_any_element()
    }

    pub(crate) fn render_static_widget_output(
        spec: &WidgetSpec,
        colors: Colors,
        cx: &gpui_kit::App,
    ) -> AnyElement {
        match spec {
            WidgetSpec::Markdown { text } => div()
                .px_3()
                .py_2()
                .border_1()
                .border_color(colors.hairline())
                .child(TextView::markdown("widget-markdown-static", text.clone()))
                .into_any_element(),
            other => div()
                .px_3()
                .py_2()
                .border_1()
                .border_color(colors.hairline())
                .bg(colors.card_fill(false))
                .font_family(cx.theme().mono_font_family.clone())
                .text_xs()
                .text_color(colors.muted)
                .child(other.plain_summary())
                .into_any_element(),
        }
    }

    #[cfg(test)]
    pub(crate) fn render_widget_output(
        &mut self,
        spec: &WidgetSpec,
        colors: Colors,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.render_widget_output_for_generation(spec, self.kernel_generation, colors, window, cx)
    }

    pub(crate) fn render_widget_output_for_generation(
        &mut self,
        spec: &WidgetSpec,
        producing_generation: Option<u64>,
        colors: Colors,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if spec.widget_id().is_some() && producing_generation != self.kernel_generation {
            return Self::render_static_widget_output(spec, colors, cx);
        }
        match spec {
            WidgetSpec::Input {
                widget_id,
                label,
                value,
            } => {
                self.widgets
                    .bind_widget_generation(widget_id, producing_generation);
                let recreate_input = self
                    .widgets
                    .inputs
                    .get(widget_id)
                    .is_some_and(|cached| cached.kernel_generation != producing_generation);
                if recreate_input {
                    self.widgets.inputs.remove(widget_id);
                    self.widgets.subscriptions.remove(widget_id);
                }
                let input_entity = if let Some(existing) = self.widgets.inputs.get_mut(widget_id) {
                    let entity = existing.entity.clone();
                    if existing.last_spec_value != *value {
                        existing.last_spec_value.clone_from(value);
                        self.widgets.mark_server_spec_reset(widget_id);
                        self.widgets
                            .values
                            .insert(widget_id.clone(), Value::String(value.clone()));
                        self.widgets.syncing.insert(widget_id.clone());
                        let next_val = value.clone();
                        entity.update(cx, |state, cx| {
                            if state.value().as_ref() != next_val {
                                state.set_value(next_val, window, cx);
                            }
                        });
                        self.widgets.syncing.remove(widget_id);
                    }
                    entity
                } else {
                    let current_val = self
                        .widgets
                        .values
                        .get(widget_id)
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| value.clone());
                    let entity =
                        cx.new(|cx| InputState::new(window, cx).default_value(current_val));
                    let id_for_sub = widget_id.clone();
                    let gen_for_sub = producing_generation;
                    let sub = cx.subscribe_in(
                        &entity,
                        window,
                        move |this, state, event: &InputEvent, window, cx| {
                            if this.widgets.syncing.contains(&id_for_sub) {
                                return;
                            }
                            match event {
                                InputEvent::Change => {
                                    let next = state.read(cx).value().to_string();
                                    if this.widgets.values.get(&id_for_sub).and_then(Value::as_str)
                                        != Some(next.as_str())
                                    {
                                        this.schedule_widget_update_for_generation(
                                            id_for_sub.clone(),
                                            Value::String(next),
                                            gen_for_sub,
                                            window,
                                            cx,
                                        );
                                    }
                                }
                                InputEvent::PressEnter { .. } => {
                                    let next = state.read(cx).value().to_string();
                                    let has_pending = this
                                        .widgets
                                        .pending_updates
                                        .contains_key(&id_for_sub)
                                        || this.widgets.failed_updates.contains_key(&id_for_sub);
                                    if has_pending
                                        || this
                                            .widgets
                                            .values
                                            .get(&id_for_sub)
                                            .and_then(Value::as_str)
                                            != Some(next.as_str())
                                    {
                                        this.send_widget_update_for_generation(
                                            id_for_sub.clone(),
                                            Value::String(next),
                                            gen_for_sub,
                                            window,
                                            cx,
                                        );
                                    }
                                }
                                _ => {}
                            }
                        },
                    );
                    self.widgets.inputs.insert(
                        widget_id.clone(),
                        CachedInputWidget {
                            entity: entity.clone(),
                            last_spec_value: value.clone(),
                            kernel_generation: producing_generation,
                        },
                    );
                    self.widgets.subscriptions.insert(widget_id.clone(), sub);
                    entity
                };
                let element = div()
                    .id((
                        ElementId::from("widget-input"),
                        SharedString::from(widget_id.clone()),
                    ))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px_3()
                    .py_2()
                    .border_1()
                    .border_color(colors.stroke())
                    .bg(colors.card_fill(false))
                    .when(!label.is_empty(), |el| {
                        el.child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(colors.foreground)
                                .flex_shrink_0()
                                .child(label.clone()),
                        )
                    })
                    .child(
                        div().flex_1().min_w(px(120.)).max_w(px(320.)).child(
                            Input::new(&input_entity)
                                .small()
                                .bg(colors.surface)
                                .aria_label(label.clone()),
                        ),
                    )
                    .into_any_element();
                self.wrap_widget_with_error(widget_id, element, colors, cx)
            }
            WidgetSpec::Select {
                widget_id,
                label,
                value,
                options,
            } => {
                self.widgets
                    .bind_widget_generation(widget_id, producing_generation);
                let current_val = self
                    .widgets
                    .values
                    .get(widget_id)
                    .cloned()
                    .unwrap_or_else(|| value.clone());
                let current_label = display_json_option(&current_val);
                let weak = cx.weak_entity();
                let opts = options.clone();
                let id_for_menu = widget_id.clone();
                let gen_for_menu = producing_generation;
                let element =
                    div()
                        .id((
                            ElementId::from("widget-select"),
                            SharedString::from(widget_id.clone()),
                        ))
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .px_3()
                        .py_2()
                        .border_1()
                        .border_color(colors.stroke())
                        .bg(colors.card_fill(false))
                        .when(!label.is_empty(), |el| {
                            el.child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(colors.foreground)
                                    .flex_shrink_0()
                                    .child(label.clone()),
                            )
                        })
                        .child(
                            Button::new((
                                ElementId::from("widget-select-btn"),
                                SharedString::from(widget_id.clone()),
                            ))
                            .small()
                            .ghost()
                            .h(px(24.))
                            .px_2()
                            .bg(colors.plate_fill(false))
                            .border_1()
                            .border_color(colors.stroke())
                            .dropdown_caret(true)
                            .accessibility_label(if label.is_empty() {
                                format!("Select value: {current_label}")
                            } else {
                                format!("{label}: {current_label}")
                            })
                            .label(current_label)
                            .dropdown_menu_with_anchor(
                                gpui_kit::Anchor::TopLeft,
                                move |menu, _, _| {
                                    opts.iter().fold(menu, |menu, opt| {
                                        let text = display_json_option(opt);
                                        let checked = *opt == current_val;
                                        let opt_val = opt.clone();
                                        let id_click = id_for_menu.clone();
                                        let wk = weak.clone();
                                        menu.item(
                                            PopupMenuItem::new(if checked {
                                                format!("✓ {text}")
                                            } else {
                                                text
                                            })
                                            .on_click(move |_, window, cx| {
                                                let _ = wk.update(cx, |this, cx| {
                                                    this.send_widget_update_for_generation(
                                                        id_click.clone(),
                                                        opt_val.clone(),
                                                        gen_for_menu,
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            }),
                                        )
                                    })
                                },
                            ),
                        )
                        .into_any_element();
                self.wrap_widget_with_error(widget_id, element, colors, cx)
            }
            WidgetSpec::Slider {
                widget_id,
                label,
                value,
                min,
                max,
                step,
                is_int,
            } => {
                self.widgets
                    .bind_widget_generation(widget_id, producing_generation);
                let recreate_slider = self.widgets.sliders.get(widget_id).is_some_and(|cached| {
                    !cached.config_matches(*min, *max, *step, *is_int, producing_generation)
                });
                if recreate_slider {
                    let old_spec = self
                        .widgets
                        .sliders
                        .remove(widget_id)
                        .map(|c| c.last_spec_value);
                    self.widgets
                        .subscriptions
                        .remove(&format!("slider:{widget_id}"));
                    self.widgets.mark_server_spec_reset(widget_id);
                    if old_spec.is_some_and(|prev| (prev - *value).abs() > 1e-12) {
                        self.widgets
                            .values
                            .insert(widget_id.clone(), slider_json_value(*value, *is_int));
                    } else if let Some(existing_val) =
                        self.widgets.values.get(widget_id).and_then(Value::as_f64)
                    {
                        let clamped = existing_val.clamp(*min, *max);
                        self.widgets
                            .values
                            .insert(widget_id.clone(), slider_json_value(clamped, *is_int));
                    }
                }
                let slider_entity = if let Some(existing) = self.widgets.sliders.get_mut(widget_id)
                {
                    let entity = existing.entity.clone();
                    if (existing.last_spec_value - *value).abs() > 1e-12 {
                        existing.last_spec_value = *value;
                        let clamped = value.clamp(*min, *max);
                        self.widgets.mark_server_spec_reset(widget_id);
                        self.widgets
                            .values
                            .insert(widget_id.clone(), slider_json_value(clamped, *is_int));
                        self.widgets.syncing.insert(widget_id.clone());
                        entity.update(cx, |s, cx| s.set_value(clamped as f32, window, cx));
                        self.widgets.syncing.remove(widget_id);
                    }
                    entity
                } else {
                    let current_init = self
                        .widgets
                        .values
                        .get(widget_id)
                        .and_then(Value::as_f64)
                        .unwrap_or(*value)
                        .clamp(*min, *max);
                    let min_f = *min as f32;
                    let max_f = *max as f32;
                    let step_f = *step as f32;
                    let val_f = current_init as f32;
                    let entity = cx.new(|_| {
                        SliderState::new()
                            .min(min_f)
                            .max(max_f)
                            .step(step_f)
                            .default_value(val_f)
                    });
                    let id_for_sub = widget_id.clone();
                    let slider_is_int = *is_int;
                    let gen_for_sub = producing_generation;
                    let sub = cx.subscribe_in(
                        &entity,
                        window,
                        move |this, _, event: &SliderEvent, window, cx| {
                            if this.widgets.syncing.contains(&id_for_sub) {
                                return;
                            }
                            match event {
                                SliderEvent::Change(val) => {
                                    let next = f64::from(val.end());
                                    let json_val = slider_json_value(next, slider_is_int);
                                    let unchanged = this
                                        .widgets
                                        .values
                                        .get(&id_for_sub)
                                        .and_then(Value::as_f64)
                                        .is_some_and(|prev| (prev - next).abs() < 1e-4);
                                    if !unchanged
                                        && this.widgets.values.get(&id_for_sub) != Some(&json_val)
                                    {
                                        this.schedule_widget_update_for_generation(
                                            id_for_sub.clone(),
                                            json_val,
                                            gen_for_sub,
                                            window,
                                            cx,
                                        );
                                    }
                                }
                                SliderEvent::Release(val) => {
                                    let next = f64::from(val.end());
                                    let json_val = slider_json_value(next, slider_is_int);
                                    let has_pending = this
                                        .widgets
                                        .pending_updates
                                        .contains_key(&id_for_sub)
                                        || this.widgets.failed_updates.contains_key(&id_for_sub);
                                    let unchanged = this
                                        .widgets
                                        .values
                                        .get(&id_for_sub)
                                        .and_then(Value::as_f64)
                                        .is_some_and(|prev| (prev - next).abs() < 1e-4);
                                    if has_pending
                                        || (!unchanged
                                            && this.widgets.values.get(&id_for_sub)
                                                != Some(&json_val))
                                    {
                                        this.send_widget_update_for_generation(
                                            id_for_sub.clone(),
                                            json_val,
                                            gen_for_sub,
                                            window,
                                            cx,
                                        );
                                    }
                                }
                            }
                        },
                    );
                    self.widgets.sliders.insert(
                        widget_id.clone(),
                        CachedSliderWidget {
                            entity: entity.clone(),
                            min: *min,
                            max: *max,
                            step: *step,
                            is_int: *is_int,
                            last_spec_value: *value,
                            kernel_generation: producing_generation,
                        },
                    );
                    self.widgets
                        .subscriptions
                        .insert(format!("slider:{widget_id}"), sub);
                    entity
                };
                let current = self
                    .widgets
                    .values
                    .get(widget_id)
                    .and_then(Value::as_f64)
                    .unwrap_or(*value)
                    .clamp(*min, *max);
                let dec_id = widget_id.clone();
                let inc_id = widget_id.clone();
                let dec_slider = slider_entity.clone();
                let inc_slider = slider_entity.clone();
                let step_val = *step;
                let min_val = *min;
                let max_val = *max;
                let is_int_flag = *is_int;
                let element = div()
                    .id((
                        ElementId::from("widget-slider"),
                        SharedString::from(widget_id.clone()),
                    ))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .px_3()
                    .py_2()
                    .border_1()
                    .border_color(colors.stroke())
                    .bg(colors.card_fill(false))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(colors.foreground)
                                    .child(label.clone()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .child(
                                        output_button(
                                            (
                                                ElementId::from("widget-slider-dec"),
                                                SharedString::from(widget_id.clone()),
                                            ),
                                            if label.is_empty() {
                                                "Decrease value".to_owned()
                                            } else {
                                                format!("Decrease {label}")
                                            },
                                            colors,
                                        )
                                        .size(px(18.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .border_1()
                                        .border_color(colors.stroke())
                                        .text_xs()
                                        .text_color(colors.muted)
                                        .hover(|s| {
                                            s.bg(colors.ink(0.08)).text_color(colors.foreground)
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            let next = (current - step_val).clamp(min_val, max_val);
                                            this.send_widget_update_for_generation(
                                                dec_id.clone(),
                                                slider_json_value(next, is_int_flag),
                                                producing_generation,
                                                window,
                                                cx,
                                            );
                                            this.widgets.syncing.insert(dec_id.clone());
                                            dec_slider.update(cx, |s, cx| {
                                                s.set_value(next as f32, window, cx)
                                            });
                                            this.widgets.syncing.remove(&dec_id);
                                        }))
                                        .child("−"),
                                    )
                                    .child(
                                        div()
                                            .px(px(6.))
                                            .font_family(cx.theme().mono_font_family.clone())
                                            .text_xs()
                                            .text_color(colors.foreground)
                                            .child(format_slider_number(current, *is_int)),
                                    )
                                    .child(
                                        output_button(
                                            (
                                                ElementId::from("widget-slider-inc"),
                                                SharedString::from(widget_id.clone()),
                                            ),
                                            if label.is_empty() {
                                                "Increase value".to_owned()
                                            } else {
                                                format!("Increase {label}")
                                            },
                                            colors,
                                        )
                                        .size(px(18.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .border_1()
                                        .border_color(colors.stroke())
                                        .text_xs()
                                        .text_color(colors.muted)
                                        .hover(|s| {
                                            s.bg(colors.ink(0.08)).text_color(colors.foreground)
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            let next = (current + step_val).clamp(min_val, max_val);
                                            this.send_widget_update_for_generation(
                                                inc_id.clone(),
                                                slider_json_value(next, is_int_flag),
                                                producing_generation,
                                                window,
                                                cx,
                                            );
                                            this.widgets.syncing.insert(inc_id.clone());
                                            inc_slider.update(cx, |s, cx| {
                                                s.set_value(next as f32, window, cx)
                                            });
                                            this.widgets.syncing.remove(&inc_id);
                                        }))
                                        .child("+"),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .max_w(px(360.))
                            .child(Slider::new(&slider_entity).accessibility_label(label.clone())),
                    )
                    .into_any_element();
                self.wrap_widget_with_error(widget_id, element, colors, cx)
            }
            WidgetSpec::Checkbox {
                widget_id,
                label,
                value,
            } => {
                self.widgets
                    .bind_widget_generation(widget_id, producing_generation);
                let checked = self
                    .widgets
                    .values
                    .get(widget_id)
                    .and_then(Value::as_bool)
                    .unwrap_or(*value);
                let toggle_id = widget_id.clone();
                let element = Checkbox::new((
                    ElementId::from("widget-checkbox"),
                    SharedString::from(widget_id.clone()),
                ))
                .small()
                .w_full()
                .items_center()
                .px_3()
                .py_2()
                .border_1()
                .border_color(colors.stroke())
                .bg(colors.card_fill(false))
                .label(label.clone())
                .when(label.is_empty(), |checkbox| {
                    checkbox.accessibility_label("Checkbox")
                })
                .checked(checked)
                .on_change(cx.listener(move |this, &next, window, cx| {
                    this.send_widget_update_for_generation(
                        toggle_id.clone(),
                        Value::Bool(next),
                        producing_generation,
                        window,
                        cx,
                    );
                }))
                .into_any_element();
                self.wrap_widget_with_error(widget_id, element, colors, cx)
            }
            WidgetSpec::Progress {
                label,
                current,
                total,
                percent,
            } => {
                let ratio = (*percent as f32 / 100.0).clamp(0.0, 1.0);
                let readout = format!(
                    "{}/{} ({:.0}%)",
                    format_slider_number(*current, (*current - current.round()).abs() < 1e-6),
                    format_slider_number(*total, (*total - total.round()).abs() < 1e-6),
                    percent
                );
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .px_3()
                    .py_2()
                    .border_1()
                    .border_color(colors.stroke())
                    .bg(colors.card_fill(false))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(colors.foreground)
                                    .child(if label.is_empty() {
                                        "Progress".to_owned()
                                    } else {
                                        label.clone()
                                    }),
                            )
                            .child(
                                div()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_xs()
                                    .text_color(colors.muted)
                                    .child(readout),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(6.))
                            .bg(colors.ink(0.08))
                            .child(div().h_full().w(relative(ratio)).bg(colors.accent)),
                    )
                    .into_any_element()
            }
            WidgetSpec::Markdown { text } => div()
                .px_3()
                .py_2()
                .border_1()
                .border_color(colors.hairline())
                .child(TextView::markdown("widget-markdown", text.clone()))
                .into_any_element(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[gpui_kit::test]
    fn saved_checkbox_exposes_state_and_toggles_from_the_keyboard(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{Entity, Render, Role, base::Root, size, test::TestWindowExt as _};

        struct CheckboxHarness(Entity<Notebook>);

        impl Render for CheckboxHarness {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let spec = WidgetSpec::Checkbox {
                    widget_id: "saved-check".into(),
                    label: "Enable".into(),
                    value: true,
                };
                self.0.update(cx, |book, cx| {
                    book.render_widget_output(&spec, Colors::from(cx), window, cx)
                })
            }
        }

        cx.update(gpui_kit::init);
        let book = cx.update(|cx| cx.new(|cx| Notebook::unconnected(None, cx)));
        let window = cx.open_window(size(px(640.), px(480.)), |window, cx| {
            let view = cx.new(|_| CheckboxHarness(book.clone()));
            Root::new(view, window, cx)
        });
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            let id = (
                ElementId::from("widget-checkbox"),
                SharedString::from("saved-check"),
            );
            let checkbox = window.find(id.clone());
            assert_eq!(checkbox.role(), Some(Role::CheckBox));
            assert_eq!(checkbox.label(), Some("Enable"));
            assert_eq!(checkbox.checked(), Some(true));
            window.focus_next(cx);
            window.press("space", cx);
            assert_eq!(
                book.read(cx).widgets.values.get("saved-check"),
                Some(&json!(false))
            );
            assert_eq!(window.find(id).checked(), Some(false));
        })
        .unwrap();
    }

    #[test]
    fn parses_all_tb_widget_kinds_and_builds_update_payloads() {
        let input = WidgetSpec::parse(
            r#"{"widget_id":"w_1","kind":"input","label":"Name","value":"Alice"}"#,
        )
        .unwrap();
        assert_eq!(
            input,
            WidgetSpec::Input {
                widget_id: "w_1".into(),
                label: "Name".into(),
                value: "Alice".into(),
            }
        );
        assert_eq!(
            widget_update_request(
                "w_1",
                json!("Bob"),
                Some("client-1".into()),
                Some(1),
                Some(2),
            ),
            Request::WidgetUpdate {
                widget_id: "w_1".into(),
                value: json!("Bob"),
                client_id: Some("client-1".into()),
                sequence: Some(1),
                kernel_generation: Some(2),
            }
        );

        let select = WidgetSpec::parse(
            r#"{"widget_id":"w_2","kind":"select","label":"Mode","value":"fast","options":["fast","accurate"]}"#,
        )
        .unwrap();
        assert_eq!(
            select,
            WidgetSpec::Select {
                widget_id: "w_2".into(),
                label: "Mode".into(),
                value: json!("fast"),
                options: vec![json!("fast"), json!("accurate")],
            }
        );

        let slider_int = WidgetSpec::parse(
            r#"{"widget_id":"w_3","kind":"slider","label":"Epochs","value":10,"min":1,"max":100,"step":5}"#,
        )
        .unwrap();
        assert_eq!(
            slider_int,
            WidgetSpec::Slider {
                widget_id: "w_3".into(),
                label: "Epochs".into(),
                value: 10.0,
                min: 1.0,
                max: 100.0,
                step: 5.0,
                is_int: true,
            }
        );
        assert_eq!(slider_json_value(25.0, true), json!(25));
        assert_eq!(slider_json_value(0.25, false), json!(0.25));

        let checkbox = WidgetSpec::parse(
            r#"{"widget_id":"w_4","kind":"checkbox","label":"Verbose","value":true}"#,
        )
        .unwrap();
        assert_eq!(
            checkbox,
            WidgetSpec::Checkbox {
                widget_id: "w_4".into(),
                label: "Verbose".into(),
                value: true,
            }
        );

        let progress = WidgetSpec::parse(
            r#"{"kind":"progress","current":4,"total":10,"percent":40.0,"label":"Training"}"#,
        )
        .unwrap();
        assert_eq!(
            progress,
            WidgetSpec::Progress {
                label: "Training".into(),
                current: 4.0,
                total: 10.0,
                percent: 40.0,
            }
        );
        assert_eq!(progress.plain_summary(), "Training: 4/10 (40%)");

        let md = WidgetSpec::parse(r#"{"kind":"markdown","text":"**Done**"}"#).unwrap();
        assert_eq!(
            md,
            WidgetSpec::Markdown {
                text: "**Done**".into()
            }
        );

        assert!(WidgetSpec::parse(r#"{"kind":"unknown"}"#).is_none());
        assert!(WidgetSpec::parse(r#"{"kind":"input","widget_id":""}"#).is_none());
    }

    #[gpui_kit::test]
    fn widgets_render_and_dispatch_local_updates(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{base::Root, size};

        cx.update(gpui_kit::init);
        let specs = vec![
            WidgetSpec::Input {
                widget_id: "w_in".into(),
                label: "Query".into(),
                value: "hello".into(),
            },
            WidgetSpec::Select {
                widget_id: "w_sel".into(),
                label: "Model".into(),
                value: json!("fast"),
                options: vec![json!("fast"), json!("accurate")],
            },
            WidgetSpec::Slider {
                widget_id: "w_sl".into(),
                label: "Temp".into(),
                value: 5.0,
                min: 0.0,
                max: 10.0,
                step: 1.0,
                is_int: true,
            },
            WidgetSpec::Checkbox {
                widget_id: "w_cb".into(),
                label: "Enable".into(),
                value: false,
            },
            WidgetSpec::Progress {
                label: "Eval".into(),
                current: 3.0,
                total: 10.0,
                percent: 30.0,
            },
            WidgetSpec::Markdown {
                text: "**Ready**".into(),
            },
        ];

        let window = cx.open_window(size(px(900.), px(640.)), |window, cx| {
            let book = cx.new(|cx| {
                let mut book = Notebook::unconnected(None, cx);
                let mut snap = crate::notebook::tests::state(1, "_tb.checkbox('Enable')");
                snap.cells[0].result_revision = Some(1);
                book.receive(snap, window, cx);
                book.send_widget_update("w_cb".into(), json!(true), window, cx);
                book.send_widget_update("w_sl".into(), json!(7), window, cx);
                book
            });
            Root::new(book, window, cx)
        });
        cx.update_window(window.into(), |root, window, cx| {
            let root = root.downcast::<Root>().unwrap();
            let book = root.read(cx).view().clone().downcast::<Notebook>().unwrap();
            book.update(cx, |book, cx| {
                assert_eq!(book.widgets.values.get("w_cb"), Some(&json!(true)));
                assert_eq!(book.widgets.values.get("w_sl"), Some(&json!(7)));
                let colors = Colors::from(cx);
                for spec in &specs {
                    let _ = book.render_widget_output(spec, colors, window, cx);
                }
            });
            window.draw(cx).clear(cx);
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn exhausted_widget_renders_inline_error_and_retry_button(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{Entity, Render, base::Root, size, test::TestWindowExt as _};

        struct RetryHarness(Entity<Notebook>);

        impl Render for RetryHarness {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let spec = WidgetSpec::Checkbox {
                    widget_id: "w_retry_ui".into(),
                    label: "Feature".into(),
                    value: false,
                };
                self.0.update(cx, |book, cx| {
                    book.render_widget_output(&spec, Colors::from(cx), window, cx)
                })
            }
        }

        cx.update(gpui_kit::init);
        let book = cx.update(|cx| cx.new(|cx| Notebook::unconnected(None, cx)));
        let window = cx.open_window(size(px(640.), px(480.)), |window, cx| {
            let view = cx.new(|_| RetryHarness(book.clone()));
            Root::new(view, window, cx)
        });
        cx.update_window(window.into(), |_, window, cx| {
            book.update(cx, |book, cx| {
                book.widgets.test_connected_sink = Some(Vec::new());
                for _ in 0..3 {
                    book.widgets
                        .test_next_dispatch_errors
                        .push_back(anyhow::Error::new(std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "pipe closed",
                        )));
                }
                book.send_widget_update("w_retry_ui".into(), json!(true), window, cx);
            });
        })
        .unwrap();

        for step_ms in [260_u64, 520] {
            cx.background_executor
                .advance_clock(Duration::from_millis(step_ms));
            cx.run_until_parked();
        }

        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            let retry_id = (
                ElementId::from("widget-retry"),
                SharedString::from("w_retry_ui"),
            );
            assert_eq!(window.find(retry_id.clone()).label(), Some("Retry"));
            window.click(retry_id, cx);
            assert!(book.read(cx).widgets.failed_error("w_retry_ui").is_none());
            assert_eq!(
                book.read(cx).widgets.test_connected_sink.as_deref(),
                Some(&[("w_retry_ui".to_owned(), json!(true))][..])
            );
        })
        .unwrap();
    }
}
