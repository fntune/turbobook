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
use turbobook::protocol::{OutputOwner, Request};

use crate::{appearance::Colors, notebook::Notebook, ui_primitives::output_button};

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
const MAX_UNVERIFIED_OUTPUT_AUTO_RETRIES: u8 = 2;

#[derive(Clone, Debug, PartialEq)]
struct PendingWidgetUpdate {
    value: Value,
    seq: u64,
    attempts: u8,
    kernel_generation: Option<u64>,
}

#[derive(Default)]
enum WidgetSyncState {
    #[default]
    Synced,
    Debouncing {
        update: PendingWidgetUpdate,
        _task: Task<()>,
    },
    Queued {
        update: PendingWidgetUpdate,
    },
    InFlight {
        update: PendingWidgetUpdate,
        obsolete: bool,
        next_queued: Option<PendingWidgetUpdate>,
        debounce_task: Option<Task<()>>,
    },
    RetryScheduled {
        update: PendingWidgetUpdate,
        _task: Task<()>,
    },
    Exhausted {
        update: PendingWidgetUpdate,
        error: String,
    },
}

#[derive(Default)]
struct WidgetEntry {
    value: Option<Value>,
    bound_generation: Option<Option<u64>>,
    sync: WidgetSyncState,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OwnerVerifyState {
    PendingHydration,
    Failed { retry_attempts: u8 },
}

enum CachedWidgetControl {
    Input {
        entity: gpui_kit::Entity<InputState>,
        last_spec_value: String,
        kernel_generation: Option<u64>,
        _subscription: Subscription,
    },
    Slider {
        entity: gpui_kit::Entity<SliderState>,
        min: f64,
        max: f64,
        step: f64,
        is_int: bool,
        last_spec_value: f64,
        kernel_generation: Option<u64>,
        _subscription: Subscription,
    },
}

impl CachedWidgetControl {
    fn slider_config_matches(
        &self,
        min: f64,
        max: f64,
        step: f64,
        is_int: bool,
        kernel_generation: Option<u64>,
    ) -> bool {
        match self {
            Self::Slider {
                min: s_min,
                max: s_max,
                step: s_step,
                is_int: s_is_int,
                kernel_generation: s_gen,
                ..
            } => {
                s_min.to_bits() == min.to_bits()
                    && s_max.to_bits() == max.to_bits()
                    && s_step.to_bits() == step.to_bits()
                    && *s_is_int == is_int
                    && *s_gen == kernel_generation
            }
            Self::Input { .. } => false,
        }
    }
}

struct WidgetDispatchReply {
    widget_id: String,
    update: PendingWidgetUpdate,
    dispatch_epoch: u64,
    action: turbobook::feedback::Action,
    result: anyhow::Result<turbobook::protocol::Reply>,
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

#[derive(Default)]
pub(crate) struct WidgetHost {
    entries: HashMap<String, WidgetEntry>,
    controls: HashMap<String, CachedWidgetControl>,
    widget_owners: HashMap<String, HashSet<OutputOwner>>,
    owner_verification: HashMap<OutputOwner, OwnerVerifyState>,
    syncing: HashSet<String>,
    next_update_seq: u64,
    resume_epoch: u64,
    needs_reconnect_flush: bool,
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

    pub(crate) fn value(&self, widget_id: &str) -> Option<&Value> {
        self.entries
            .get(widget_id)
            .and_then(|entry| entry.value.as_ref())
    }

    pub(crate) fn set_value(&mut self, widget_id: &str, value: Value) {
        self.entries.entry(widget_id.to_owned()).or_default().value = Some(value);
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.controls.clear();
        self.widget_owners.clear();
        self.owner_verification.clear();
        self.syncing.clear();
        self.needs_reconnect_flush = false;
        #[cfg(test)]
        self.test_deferred_replies.clear();
    }

    pub(crate) fn bind_widget_generation(
        &mut self,
        widget_id: &str,
        kernel_generation: Option<u64>,
    ) {
        self.entries
            .entry(widget_id.to_owned())
            .or_default()
            .bound_generation = Some(kernel_generation);
    }

    #[cfg(test)]
    pub(crate) fn widget_generation(&self, widget_id: &str) -> Option<Option<u64>> {
        self.entries
            .get(widget_id)
            .and_then(|entry| entry.bound_generation)
    }

    pub(crate) fn has_live_widgets(&self) -> bool {
        !self.entries.is_empty() || !self.controls.is_empty() || !self.widget_owners.is_empty()
    }

    pub(crate) fn has_reconnect_work(&self) -> bool {
        self.needs_reconnect_flush
            || !self.owner_verification.is_empty()
            || self
                .entries
                .values()
                .any(|entry| !matches!(entry.sync, WidgetSyncState::Synced))
    }

    pub(crate) fn needs_reconnect_flush(&self) -> bool {
        self.needs_reconnect_flush
    }

    pub(crate) fn mark_reconnect_pending(&mut self) {
        self.needs_reconnect_flush = true;
    }

    pub(crate) fn clear_reconnect_pending(&mut self) {
        self.needs_reconnect_flush = false;
    }

    pub(crate) fn record_widget_owner(&mut self, widget_id: String, owner: OutputOwner) {
        self.widget_owners
            .entry(widget_id)
            .or_default()
            .insert(owner);
    }

    pub(crate) fn has_widget_owner(&self, widget_id: &str) -> bool {
        self.widget_owners.contains_key(widget_id)
    }

    pub(crate) fn has_any_owners_matching_owner(&self, owner: &OutputOwner) -> bool {
        self.widget_owners
            .values()
            .any(|owners| owners.contains(owner))
    }

    pub(crate) fn owners_for_cell(&self, cell_id: &str) -> Vec<OutputOwner> {
        self.widget_owners
            .values()
            .flatten()
            .chain(self.owner_verification.keys())
            .filter(|owner| matches!(owner, OutputOwner::Cell { id, .. } if id == cell_id))
            .cloned()
            .collect()
    }

    pub(crate) fn failed_owners_for_widget(&self, widget_id: &str) -> Vec<OutputOwner> {
        let Some(owners) = self.widget_owners.get(widget_id) else {
            return Vec::new();
        };
        owners
            .iter()
            .filter(|owner| {
                matches!(
                    self.owner_verification.get(*owner),
                    Some(OwnerVerifyState::Failed { .. })
                )
            })
            .cloned()
            .collect()
    }

    pub(crate) fn unresolved_owners_for_widget(&self, widget_id: &str) -> Vec<OutputOwner> {
        let Some(owners) = self.widget_owners.get(widget_id) else {
            return Vec::new();
        };
        owners
            .iter()
            .filter(|owner| self.owner_verification.contains_key(*owner))
            .cloned()
            .collect()
    }

    pub(crate) fn is_widget_awaiting_verification(&self, widget_id: &str) -> bool {
        if self.owner_verification.is_empty() {
            return false;
        }
        self.widget_owners.get(widget_id).is_some_and(|owners| {
            owners
                .iter()
                .any(|o| self.owner_verification.contains_key(o))
        })
    }

    pub(crate) fn unverified_widget_ids(&self) -> HashSet<String> {
        if self.owner_verification.is_empty() {
            return HashSet::new();
        }
        self.widget_owners
            .iter()
            .filter(|(_, owners)| {
                owners
                    .iter()
                    .any(|o| self.owner_verification.contains_key(o))
            })
            .map(|(widget_id, _)| widget_id.clone())
            .collect()
    }

    pub(crate) fn has_any_unverified_owners(&self) -> bool {
        !self.owner_verification.is_empty()
    }

    pub(crate) fn has_failed_owners(&self) -> bool {
        self.owner_verification
            .values()
            .any(|state| matches!(state, OwnerVerifyState::Failed { .. }))
    }

    pub(crate) fn is_owner_verifying(&self, owner: &OutputOwner) -> bool {
        self.owner_verification.contains_key(owner)
    }

    pub(crate) fn is_owner_failed(&self, owner: &OutputOwner) -> bool {
        matches!(
            self.owner_verification.get(owner),
            Some(OwnerVerifyState::Failed { .. })
        )
    }

    pub(crate) fn failed_owners(&self) -> Vec<OutputOwner> {
        self.owner_verification
            .iter()
            .filter(|&(_, state)| matches!(state, OwnerVerifyState::Failed { .. }))
            .map(|(owner, _)| owner.clone())
            .collect()
    }

    pub(crate) fn owners_needing_verification(&self) -> Vec<OutputOwner> {
        self.owner_verification.keys().cloned().collect()
    }

    #[cfg(test)]
    pub(crate) fn mark_owner_pending_hydration(&mut self, owner: OutputOwner) {
        self.owner_verification
            .insert(owner, OwnerVerifyState::PendingHydration);
    }

    pub(crate) fn mark_owner_failed(&mut self, owner: OutputOwner) {
        self.owner_verification
            .entry(owner)
            .and_modify(|state| {
                if matches!(state, OwnerVerifyState::PendingHydration) {
                    *state = OwnerVerifyState::Failed { retry_attempts: 0 };
                }
            })
            .or_insert(OwnerVerifyState::Failed { retry_attempts: 0 });
    }

    pub(crate) fn clear_owner_verification(&mut self, owner: &OutputOwner) -> bool {
        self.owner_verification.remove(owner).is_some()
    }

    pub(crate) fn reset_owner_retry_attempts(&mut self, owner: &OutputOwner) {
        if let Some(OwnerVerifyState::Failed { retry_attempts }) =
            self.owner_verification.get_mut(owner)
        {
            *retry_attempts = 0;
        }
    }

    pub(crate) fn next_unverified_output_retry_attempt(
        &mut self,
        owner: &OutputOwner,
    ) -> Option<u8> {
        let Some(OwnerVerifyState::Failed { retry_attempts }) =
            self.owner_verification.get_mut(owner)
        else {
            return None;
        };
        if *retry_attempts >= MAX_UNVERIFIED_OUTPUT_AUTO_RETRIES {
            return None;
        }
        *retry_attempts += 1;
        Some(*retry_attempts)
    }

    pub(crate) fn migrate_cell_owner_for_reconnect(
        &mut self,
        old_owner: &OutputOwner,
        new_owner: OutputOwner,
    ) {
        for owners in self.widget_owners.values_mut() {
            if owners.remove(old_owner) {
                owners.insert(new_owner.clone());
            }
        }
        self.owner_verification.remove(old_owner);
        self.owner_verification
            .insert(new_owner, OwnerVerifyState::PendingHydration);
    }

    pub(crate) fn prune_owner_references(&mut self, owner: &OutputOwner) {
        let mut pruned_widgets = Vec::new();
        self.widget_owners.retain(|widget_id, owners| {
            owners.remove(owner);
            if owners.is_empty() {
                pruned_widgets.push(widget_id.clone());
                false
            } else {
                true
            }
        });
        for widget_id in pruned_widgets {
            self.prune_id(&widget_id);
        }
    }

    pub(crate) fn reconcile_loaded_owner_widgets(
        &mut self,
        owner: &OutputOwner,
        recorded_set: &HashSet<&str>,
    ) {
        let mut pruned_widgets = Vec::new();
        self.widget_owners.retain(|widget_id, owners| {
            if !recorded_set.contains(widget_id.as_str()) {
                owners.remove(owner);
            }
            if owners.is_empty() {
                pruned_widgets.push(widget_id.clone());
                false
            } else {
                true
            }
        });
        for widget_id in pruned_widgets {
            self.prune_id(&widget_id);
        }
    }

    /// Reconcile surviving widgets and owner verification across a same-session Projection.
    /// Updates stored cell owners, prunes obsolete widgets, migrates verification state,
    /// and returns owners whose generation or output count changed.
    pub(crate) fn reconcile_owners_for_projection(
        &mut self,
        live_cell_owners: &HashMap<&str, (OutputOwner, usize)>,
        live_run_owners: &HashMap<&OutputOwner, usize>,
        previous_cell_output_counts: &HashMap<OutputOwner, usize>,
        previous_run_output_counts: &HashMap<OutputOwner, usize>,
    ) -> HashSet<OutputOwner> {
        let mut changed_owners = HashSet::new();
        self.widget_owners.retain(|_, owners| {
            let mut updated = HashSet::with_capacity(owners.len());
            for owner in owners.iter() {
                match owner {
                    OutputOwner::Cell { id, .. } => {
                        if let Some((current_owner, current_count)) =
                            live_cell_owners.get(id.as_str())
                        {
                            let count_changed = previous_cell_output_counts
                                .get(current_owner)
                                .is_some_and(|prev| prev != current_count);
                            if current_owner != owner || count_changed {
                                changed_owners.insert(current_owner.clone());
                            }
                            updated.insert(current_owner.clone());
                        }
                    }
                    OutputOwner::Run { .. } => {
                        if let Some(current_count) = live_run_owners.get(owner) {
                            let count_changed = previous_run_output_counts
                                .get(owner)
                                .is_some_and(|prev| prev != current_count);
                            if count_changed {
                                changed_owners.insert(owner.clone());
                            }
                            updated.insert(owner.clone());
                        }
                    }
                }
            }
            *owners = updated;
            !owners.is_empty()
        });
        let keep_widgets: HashSet<String> = self.widget_owners.keys().cloned().collect();
        self.retain_ids(&keep_widgets);

        let prev_verify = std::mem::take(&mut self.owner_verification);
        for (owner, state) in prev_verify {
            match &owner {
                OutputOwner::Cell { id, .. } => {
                    if let Some((current_owner, _)) = live_cell_owners.get(id.as_str()) {
                        let migrated_state = if *current_owner == owner {
                            state
                        } else {
                            match state {
                                OwnerVerifyState::PendingHydration => {
                                    OwnerVerifyState::PendingHydration
                                }
                                OwnerVerifyState::Failed { .. } => {
                                    OwnerVerifyState::Failed { retry_attempts: 0 }
                                }
                            }
                        };
                        self.owner_verification
                            .insert(current_owner.clone(), migrated_state);
                    }
                }
                OutputOwner::Run { .. } => {
                    if live_run_owners.contains_key(&owner) {
                        self.owner_verification.insert(owner, state);
                    }
                }
            }
        }
        for owner in &changed_owners {
            self.owner_verification
                .insert(owner.clone(), OwnerVerifyState::PendingHydration);
        }
        changed_owners
    }

    fn has_pending_or_failed(&self, widget_id: &str) -> bool {
        self.entries.get(widget_id).is_some_and(|entry| {
            !matches!(
                entry.sync,
                WidgetSyncState::Synced
                    | WidgetSyncState::InFlight {
                        next_queued: None,
                        ..
                    }
            )
        })
    }

    fn has_in_flight_update_inner(&self, widget_id: &str) -> bool {
        self.entries
            .get(widget_id)
            .is_some_and(|entry| matches!(entry.sync, WidgetSyncState::InFlight { .. }))
    }

    fn queue_or_supersede(&mut self, widget_id: &str, update: PendingWidgetUpdate) {
        let entry = self.entries.entry(widget_id.to_owned()).or_default();
        match &mut entry.sync {
            WidgetSyncState::InFlight {
                next_queued,
                debounce_task,
                ..
            } => {
                let supersede = next_queued.as_ref().is_none_or(|cur| update.seq >= cur.seq);
                if supersede {
                    *next_queued = Some(update);
                    *debounce_task = None;
                }
            }
            WidgetSyncState::Debouncing { update: cur, .. }
            | WidgetSyncState::Queued { update: cur }
            | WidgetSyncState::RetryScheduled { update: cur, .. } => {
                if update.seq >= cur.seq {
                    entry.sync = WidgetSyncState::Queued { update };
                }
            }
            WidgetSyncState::Synced | WidgetSyncState::Exhausted { .. } => {
                entry.sync = WidgetSyncState::Queued { update };
            }
        }
    }

    fn on_debounce_fired(&mut self, widget_id: &str) {
        let Some(entry) = self.entries.get_mut(widget_id) else {
            return;
        };
        match std::mem::take(&mut entry.sync) {
            WidgetSyncState::Debouncing { update, .. } => {
                entry.sync = WidgetSyncState::Queued { update };
            }
            WidgetSyncState::InFlight {
                update,
                obsolete,
                next_queued,
                ..
            } => {
                entry.sync = WidgetSyncState::InFlight {
                    update,
                    obsolete,
                    next_queued,
                    debounce_task: None,
                };
            }
            other => {
                entry.sync = other;
            }
        }
    }

    fn on_retry_fired(&mut self, widget_id: &str) {
        let Some(entry) = self.entries.get_mut(widget_id) else {
            return;
        };
        if let WidgetSyncState::RetryScheduled { update, .. } = std::mem::take(&mut entry.sync) {
            entry.sync = WidgetSyncState::Queued { update };
        }
    }

    fn take_ready_updates_excluding(
        &mut self,
        excluded: &HashSet<String>,
    ) -> Vec<(String, PendingWidgetUpdate)> {
        let mut ready_ids: Vec<String> = self
            .entries
            .iter()
            .filter(|(id, entry)| {
                !excluded.contains(id.as_str())
                    && matches!(
                        entry.sync,
                        WidgetSyncState::Queued { .. }
                            | WidgetSyncState::RetryScheduled { .. }
                            | WidgetSyncState::Exhausted { .. }
                    )
            })
            .map(|(id, _)| id.clone())
            .collect();
        ready_ids.sort();
        let mut ready = Vec::with_capacity(ready_ids.len());
        for id in ready_ids {
            if let Some(entry) = self.entries.get_mut(&id) {
                match std::mem::take(&mut entry.sync) {
                    WidgetSyncState::Queued { update }
                    | WidgetSyncState::RetryScheduled { update, .. }
                    | WidgetSyncState::Exhausted { update, .. } => {
                        ready.push((id, update));
                    }
                    other => entry.sync = other,
                }
            }
        }
        ready
    }

    fn take_in_flight_if_matching(&mut self, widget_id: &str, seq: u64) -> Option<(bool, bool)> {
        let entry = self.entries.get_mut(widget_id)?;
        let matches = matches!(
            &entry.sync,
            WidgetSyncState::InFlight { update, .. } if update.seq == seq
        );
        if !matches {
            return None;
        }
        let WidgetSyncState::InFlight {
            update,
            obsolete,
            next_queued,
            debounce_task,
        } = std::mem::take(&mut entry.sync)
        else {
            unreachable!();
        };
        let superseded = next_queued
            .as_ref()
            .is_some_and(|next| next.seq > update.seq);
        entry.sync = match (next_queued, debounce_task) {
            (Some(next), Some(task)) => WidgetSyncState::Debouncing {
                update: next,
                _task: task,
            },
            (Some(next), None) => WidgetSyncState::Queued { update: next },
            (None, _) => WidgetSyncState::Synced,
        };
        Some((obsolete, superseded))
    }

    fn mark_server_spec_reset(&mut self, widget_id: &str) {
        let Some(entry) = self.entries.get_mut(widget_id) else {
            return;
        };
        match &mut entry.sync {
            WidgetSyncState::InFlight {
                obsolete,
                next_queued,
                debounce_task,
                ..
            } => {
                *obsolete = true;
                *next_queued = None;
                *debounce_task = None;
            }
            _ => {
                entry.sync = WidgetSyncState::Synced;
            }
        }
    }

    /// Move any in-flight widget updates whose RPC callbacks will be discarded by a
    /// session generation bump back into `Queued` (unless superseded by a newer queued
    /// update) and reset auto-retry counters on failed unverified owners.
    pub(crate) fn requeue_in_flight_on_disconnect(&mut self) {
        self.needs_reconnect_flush = true;
        for state in self.owner_verification.values_mut() {
            if let OwnerVerifyState::Failed { retry_attempts } = state {
                *retry_attempts = 0;
            }
        }
        for entry in self.entries.values_mut() {
            match std::mem::take(&mut entry.sync) {
                WidgetSyncState::InFlight {
                    mut update,
                    obsolete,
                    next_queued,
                    debounce_task,
                } => {
                    entry.sync = match (obsolete, next_queued, debounce_task) {
                        (_, Some(next), Some(task)) if obsolete || next.seq > update.seq => {
                            WidgetSyncState::Debouncing {
                                update: next,
                                _task: task,
                            }
                        }
                        (_, Some(next), None) if obsolete || next.seq > update.seq => {
                            WidgetSyncState::Queued { update: next }
                        }
                        (false, _, _) => {
                            update.attempts = 0;
                            WidgetSyncState::Queued { update }
                        }
                        (true, _, _) => WidgetSyncState::Synced,
                    };
                }
                WidgetSyncState::RetryScheduled { update, .. } => {
                    entry.sync = WidgetSyncState::Queued { update };
                }
                other => {
                    entry.sync = other;
                }
            }
        }
    }

    pub(crate) fn prune_id(&mut self, widget_id: &str) {
        self.entries.remove(widget_id);
        self.controls.remove(widget_id);
        self.syncing.remove(widget_id);
    }

    /// Reconcile widget state against the set of widget IDs still present in the
    /// same session: preserve live values, cached GPUI controls, and pending 80 ms
    /// debounced updates for widgets in `keep`, and remove only obsolete widgets.
    pub(crate) fn retain_ids(&mut self, keep: &HashSet<String>) {
        self.entries.retain(|id, _| keep.contains(id.as_str()));
        self.controls.retain(|id, _| keep.contains(id.as_str()));
        self.syncing.retain(|id| keep.contains(id.as_str()));
    }

    /// Release evictable GPUI render caches for an offscreen widget while preserving
    /// its live value and any pending debounced IPC update.
    pub(crate) fn evict_render_cache(&mut self, widget_id: &str) {
        self.controls.remove(widget_id);
        self.syncing.remove(widget_id);
    }

    #[cfg(test)]
    pub(crate) fn values_is_empty(&self) -> bool {
        self.entries.values().all(|entry| entry.value.is_none())
    }

    #[cfg(test)]
    pub(crate) fn has_any_widget_owners(&self) -> bool {
        !self.widget_owners.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn tracked_widget_count(&self) -> usize {
        self.entries
            .values()
            .filter(|entry| entry.value.is_some())
            .count()
            + self.controls.len()
    }

    #[cfg(test)]
    pub(crate) fn render_cache_count(&self) -> usize {
        self.controls.len()
    }

    #[cfg(test)]
    pub(crate) fn has_pending_update(&self, widget_id: &str) -> bool {
        self.entries.get(widget_id).is_some_and(|entry| {
            matches!(
                entry.sync,
                WidgetSyncState::Debouncing { .. }
                    | WidgetSyncState::Queued { .. }
                    | WidgetSyncState::RetryScheduled { .. }
                    | WidgetSyncState::InFlight {
                        next_queued: Some(_),
                        ..
                    }
            )
        })
    }

    #[cfg(test)]
    pub(crate) fn has_in_flight_update(&self, widget_id: &str) -> bool {
        self.has_in_flight_update_inner(widget_id)
    }

    #[cfg(test)]
    pub(crate) fn in_flight_value(&self, widget_id: &str) -> Option<&Value> {
        self.entries
            .get(widget_id)
            .and_then(|entry| match &entry.sync {
                WidgetSyncState::InFlight { update, .. } => Some(&update.value),
                _ => None,
            })
    }

    #[cfg(test)]
    pub(crate) fn has_debounce_task(&self, widget_id: &str) -> bool {
        self.entries.get(widget_id).is_some_and(|entry| {
            matches!(
                entry.sync,
                WidgetSyncState::Debouncing { .. }
                    | WidgetSyncState::InFlight {
                        debounce_task: Some(_),
                        ..
                    }
            )
        })
    }

    #[cfg(test)]
    pub(crate) fn has_retry_task(&self, widget_id: &str) -> bool {
        self.entries
            .get(widget_id)
            .is_some_and(|entry| matches!(entry.sync, WidgetSyncState::RetryScheduled { .. }))
    }

    #[cfg(test)]
    pub(crate) fn failed_error(&self, widget_id: &str) -> Option<&str> {
        self.entries
            .get(widget_id)
            .and_then(|entry| match &entry.sync {
                WidgetSyncState::Exhausted { error, .. } => Some(error.as_str()),
                _ => None,
            })
    }

    #[cfg(test)]
    pub(crate) fn pending_attempts(&self, widget_id: &str) -> Option<u8> {
        self.entries
            .get(widget_id)
            .and_then(|entry| match &entry.sync {
                WidgetSyncState::Debouncing { update, .. }
                | WidgetSyncState::Queued { update }
                | WidgetSyncState::RetryScheduled { update, .. }
                | WidgetSyncState::InFlight {
                    next_queued: Some(update),
                    ..
                } => Some(update.attempts),
                _ => None,
            })
    }

    #[cfg(test)]
    pub(crate) fn failed_attempts(&self, widget_id: &str) -> Option<u8> {
        self.entries
            .get(widget_id)
            .and_then(|entry| match &entry.sync {
                WidgetSyncState::Exhausted { update, .. } => Some(update.attempts),
                _ => None,
            })
    }

    #[cfg(test)]
    pub(crate) fn deferred_reply_count(&self) -> usize {
        self.test_deferred_replies.len()
    }

    #[cfg(test)]
    pub(crate) fn cached_input_value(&self, widget_id: &str, cx: &App) -> Option<String> {
        self.controls
            .get(widget_id)
            .and_then(|control| match control {
                CachedWidgetControl::Input { entity, .. } => {
                    Some(entity.read(cx).value().to_string())
                }
                CachedWidgetControl::Slider { .. } => None,
            })
    }

    #[cfg(test)]
    pub(crate) fn pending_value(&self, widget_id: &str) -> Option<&Value> {
        self.entries
            .get(widget_id)
            .and_then(|entry| match &entry.sync {
                WidgetSyncState::Debouncing { update, .. }
                | WidgetSyncState::Queued { update }
                | WidgetSyncState::RetryScheduled { update, .. }
                | WidgetSyncState::InFlight {
                    next_queued: Some(update),
                    ..
                } => Some(&update.value),
                _ => None,
            })
    }

    #[cfg(test)]
    pub(crate) fn pending_updates_for_test_insert(
        &mut self,
        widget_id: String,
        value: Value,
        cx: &App,
    ) {
        let seq = self.next_seq();
        let kernel_generation = self.widget_generation(&widget_id).flatten();
        let timer = cx.background_executor().timer(WIDGET_UPDATE_DEBOUNCE);
        let task = cx.background_spawn(async move {
            timer.await;
        });
        let entry = self.entries.entry(widget_id).or_default();
        entry.sync = WidgetSyncState::Debouncing {
            update: PendingWidgetUpdate {
                value,
                seq,
                attempts: 0,
                kernel_generation,
            },
            _task: task,
        };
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
            update.attempts = 0;
            self.widgets.queue_or_supersede(&widget_id, update);
            self.widgets.mark_reconnect_pending();
            return;
        }
        // Strict invariant: at most one WidgetUpdate RPC in flight per widget_id.
        if self.widgets.has_in_flight_update_inner(&widget_id) {
            self.widgets.queue_or_supersede(&widget_id, update);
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
        let entry = self.widgets.entries.entry(widget_id.clone()).or_default();
        entry.sync = WidgetSyncState::InFlight {
            update: update.clone(),
            obsolete: false,
            next_queued: None,
            debounce_task: None,
        };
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
                    self.finish_widget_update(
                        WidgetDispatchReply {
                            widget_id,
                            update,
                            dispatch_epoch,
                            action,
                            result: Err(error),
                        },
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
            self.finish_widget_update(
                WidgetDispatchReply {
                    widget_id,
                    update,
                    dispatch_epoch,
                    action,
                    result: Ok(turbobook::protocol::Reply::Ok),
                },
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
                this.finish_widget_update(
                    WidgetDispatchReply {
                        widget_id,
                        update,
                        dispatch_epoch,
                        action,
                        result,
                    },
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
        self.finish_widget_update(
            WidgetDispatchReply {
                widget_id,
                update,
                dispatch_epoch,
                action,
                result,
            },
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
        if !self.widget_transport_connected() {
            return;
        }
        let is_queued = self
            .widgets
            .entries
            .get(widget_id)
            .is_some_and(|entry| matches!(entry.sync, WidgetSyncState::Queued { .. }));
        if !is_queued {
            return;
        }
        if self.is_resumed_widget_replay_pending()
            || self.is_widget_awaiting_reconnect_verification(widget_id)
        {
            if let Some(entry) = self.widgets.entries.get_mut(widget_id)
                && let WidgetSyncState::Queued { update } = &mut entry.sync
            {
                update.attempts = 0;
            }
            self.widgets.mark_reconnect_pending();
            return;
        }
        if let Some(entry) = self.widgets.entries.get_mut(widget_id)
            && let WidgetSyncState::Queued { update } = std::mem::take(&mut entry.sync)
        {
            self.dispatch_widget_update(widget_id.to_owned(), update, window, cx);
        }
    }

    fn schedule_widget_retry(
        &mut self,
        widget_id: String,
        update: PendingWidgetUpdate,
        delay: Duration,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let id = widget_id.clone();
        let timer = cx.background_executor().timer(delay);
        let task = cx.spawn_in(window, async move |weak, cx| {
            timer.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                this.widgets.on_retry_fired(&id);
                this.drain_ready_pending_widget_update(&id, window, cx);
            });
        });
        let entry = self.widgets.entries.entry(widget_id).or_default();
        entry.sync = WidgetSyncState::RetryScheduled {
            update,
            _task: task,
        };
    }

    fn finish_widget_update(
        &mut self,
        reply: WidgetDispatchReply,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let WidgetDispatchReply {
            widget_id,
            mut update,
            dispatch_epoch,
            action,
            result,
        } = reply;
        let Some((obsolete, superseded_by_pending)) = self
            .widgets
            .take_in_flight_if_matching(&widget_id, update.seq)
        else {
            return;
        };
        match result {
            Ok(_) => {
                if superseded_by_pending {
                    self.drain_ready_pending_widget_update(&widget_id, window, cx);
                }
            }
            Err(error) => {
                if obsolete || superseded_by_pending {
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
                        let entry = self.widgets.entries.entry(widget_id).or_default();
                        entry.sync = WidgetSyncState::Queued { update };
                        self.widgets.mark_reconnect_pending();
                    } else if self.widgets.resume_epoch > dispatch_epoch
                        && self.widget_transport_connected()
                    {
                        // Session already resumed while the failing RPC was in flight;
                        // retry immediately on the resumed connection with fresh budget.
                        update.attempts = 0;
                        self.dispatch_widget_update(widget_id, update, window, cx);
                    } else if !self.widget_transport_connected() {
                        // Session disconnected; keep queued for reconnect/resume without spinning.
                        update.attempts = 0;
                        self.widgets.mark_reconnect_pending();
                        let entry = self.widgets.entries.entry(widget_id).or_default();
                        entry.sync = WidgetSyncState::Queued { update };
                    } else if update.attempts < WIDGET_RETRY_MAX_ATTEMPTS {
                        // Isolated transport failure on a connected session: schedule bounded
                        // exponential backoff retry (cancelled if superseded or widget pruned).
                        let delay = WIDGET_RETRY_BASE_DELAY
                            .saturating_mul(1u32 << update.attempts.saturating_sub(1).min(4));
                        self.schedule_widget_retry(widget_id, update, delay, window, cx);
                    } else {
                        // Bounded retries exhausted: surface an explicit retryable error instead
                        // of staying silently queued forever.
                        let detail = crate::connection::explain(action, &error);
                        self.message = Some(format!(
                            "Widget update failed after {WIDGET_RETRY_MAX_ATTEMPTS} attempts: {detail}"
                        ));
                        let entry = self.widgets.entries.entry(widget_id).or_default();
                        entry.sync = WidgetSyncState::Exhausted {
                            update,
                            error: detail,
                        };
                    }
                } else {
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
        let Some(entry) = self.widgets.entries.get_mut(widget_id) else {
            return;
        };
        let mut update = match std::mem::take(&mut entry.sync) {
            WidgetSyncState::Exhausted { update, .. } => update,
            other => {
                entry.sync = other;
                return;
            }
        };
        if update.kernel_generation != self.kernel_generation {
            cx.notify();
            return;
        }
        update.attempts = 0;
        self.message = None;
        if self.widget_transport_connected() {
            self.dispatch_widget_update(widget_id.to_owned(), update, window, cx);
        } else {
            let entry = self
                .widgets
                .entries
                .entry(widget_id.to_owned())
                .or_default();
            entry.sync = WidgetSyncState::Queued { update };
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
        self.widgets.resume_epoch = self.widgets.resume_epoch.wrapping_add(1);
        if !self.widget_transport_connected() {
            return;
        }
        if unverified_widgets.is_empty() && !self.widgets.has_any_unverified_owners() {
            self.widgets.clear_reconnect_pending();
        }
        for (widget_id, mut update) in self
            .widgets
            .take_ready_updates_excluding(unverified_widgets)
        {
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
        self.widgets.set_value(&widget_id, value.clone());
        let pending = PendingWidgetUpdate {
            value,
            seq,
            attempts: 0,
            kernel_generation: producing_generation,
        };
        if !self.widget_transport_connected() {
            self.widgets.mark_reconnect_pending();
            self.widgets.queue_or_supersede(&widget_id, pending);
            cx.notify();
            return;
        }
        let id = widget_id.clone();
        let timer = cx.background_executor().timer(WIDGET_UPDATE_DEBOUNCE);
        let task = cx.spawn_in(window, async move |weak, cx| {
            timer.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                this.widgets.on_debounce_fired(&id);
                // If the session disconnected or an earlier update is still in flight for this
                // widget, keep the pending value so reconnect or completion of the in-flight RPC
                // dispatches it strictly in order.
                this.drain_ready_pending_widget_update(&id, window, cx);
            });
        });
        let entry = self.widgets.entries.entry(widget_id).or_default();
        match &mut entry.sync {
            WidgetSyncState::InFlight {
                next_queued,
                debounce_task,
                ..
            } => {
                *next_queued = Some(pending);
                *debounce_task = Some(task);
            }
            _ => {
                entry.sync = WidgetSyncState::Debouncing {
                    update: pending,
                    _task: task,
                };
            }
        }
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
        self.widgets.set_value(&widget_id, value);
        if self.widget_transport_connected() && !self.widgets.has_in_flight_update_inner(&widget_id)
        {
            if let Some(entry) = self.widgets.entries.get_mut(&widget_id) {
                entry.sync = WidgetSyncState::Synced;
            }
            self.dispatch_widget_update(widget_id, update, window, cx);
        } else {
            if !self.widget_transport_connected() {
                self.widgets.mark_reconnect_pending();
            }
            self.widgets.queue_or_supersede(&widget_id, update);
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
        let failed_update =
            self.widgets
                .entries
                .get(widget_id)
                .and_then(|entry| match &entry.sync {
                    WidgetSyncState::Exhausted { error, .. } => Some(error.clone()),
                    _ => None,
                });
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
                let recreate_input = self.widgets.controls.get(widget_id).is_some_and(|cached| {
                    !matches!(
                        cached,
                        CachedWidgetControl::Input { kernel_generation, .. }
                            if *kernel_generation == producing_generation
                    )
                });
                if recreate_input {
                    self.widgets.controls.remove(widget_id);
                }
                let input_entity = if let Some(CachedWidgetControl::Input {
                    entity,
                    last_spec_value,
                    ..
                }) = self.widgets.controls.get_mut(widget_id)
                {
                    let entity = entity.clone();
                    if last_spec_value != value {
                        last_spec_value.clone_from(value);
                        self.widgets.mark_server_spec_reset(widget_id);
                        self.widgets
                            .set_value(widget_id, Value::String(value.clone()));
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
                        .value(widget_id)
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
                                    if this.widgets.value(&id_for_sub).and_then(Value::as_str)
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
                                    let has_pending =
                                        this.widgets.has_pending_or_failed(&id_for_sub);
                                    if has_pending
                                        || this.widgets.value(&id_for_sub).and_then(Value::as_str)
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
                    self.widgets.controls.insert(
                        widget_id.clone(),
                        CachedWidgetControl::Input {
                            entity: entity.clone(),
                            last_spec_value: value.clone(),
                            kernel_generation: producing_generation,
                            _subscription: sub,
                        },
                    );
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
                    .value(widget_id)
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
                let recreate_slider = self.widgets.controls.get(widget_id).is_some_and(|cached| {
                    !cached.slider_config_matches(*min, *max, *step, *is_int, producing_generation)
                });
                if recreate_slider {
                    let old_spec = match self.widgets.controls.remove(widget_id) {
                        Some(CachedWidgetControl::Slider {
                            last_spec_value, ..
                        }) => Some(last_spec_value),
                        _ => None,
                    };
                    self.widgets.mark_server_spec_reset(widget_id);
                    if old_spec.is_some_and(|prev| (prev - *value).abs() > 1e-12) {
                        self.widgets
                            .set_value(widget_id, slider_json_value(*value, *is_int));
                    } else if let Some(existing_val) =
                        self.widgets.value(widget_id).and_then(Value::as_f64)
                    {
                        let clamped = existing_val.clamp(*min, *max);
                        self.widgets
                            .set_value(widget_id, slider_json_value(clamped, *is_int));
                    }
                }
                let slider_entity = if let Some(CachedWidgetControl::Slider {
                    entity,
                    last_spec_value,
                    ..
                }) = self.widgets.controls.get_mut(widget_id)
                {
                    let entity = entity.clone();
                    if (*last_spec_value - *value).abs() > 1e-12 {
                        *last_spec_value = *value;
                        let clamped = value.clamp(*min, *max);
                        self.widgets.mark_server_spec_reset(widget_id);
                        self.widgets
                            .set_value(widget_id, slider_json_value(clamped, *is_int));
                        self.widgets.syncing.insert(widget_id.clone());
                        entity.update(cx, |s, cx| s.set_value(clamped as f32, window, cx));
                        self.widgets.syncing.remove(widget_id);
                    }
                    entity
                } else {
                    let current_init = self
                        .widgets
                        .value(widget_id)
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
                                        .value(&id_for_sub)
                                        .and_then(Value::as_f64)
                                        .is_some_and(|prev| (prev - next).abs() < 1e-4);
                                    if !unchanged
                                        && this.widgets.value(&id_for_sub) != Some(&json_val)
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
                                    let has_pending =
                                        this.widgets.has_pending_or_failed(&id_for_sub);
                                    let unchanged = this
                                        .widgets
                                        .value(&id_for_sub)
                                        .and_then(Value::as_f64)
                                        .is_some_and(|prev| (prev - next).abs() < 1e-4);
                                    if has_pending
                                        || (!unchanged
                                            && this.widgets.value(&id_for_sub) != Some(&json_val))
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
                    self.widgets.controls.insert(
                        widget_id.clone(),
                        CachedWidgetControl::Slider {
                            entity: entity.clone(),
                            min: *min,
                            max: *max,
                            step: *step,
                            is_int: *is_int,
                            last_spec_value: *value,
                            kernel_generation: producing_generation,
                            _subscription: sub,
                        },
                    );
                    entity
                };
                let current = self
                    .widgets
                    .value(widget_id)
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
                    .value(widget_id)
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
                book.read(cx).widgets.value("saved-check"),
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
                assert_eq!(book.widgets.value("w_cb"), Some(&json!(true)));
                assert_eq!(book.widgets.value("w_sl"), Some(&json!(7)));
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

    #[test]
    fn owner_verification_tracks_retry_budget_and_resets_across_disconnect() {
        let mut host = WidgetHost::default();
        let owner = OutputOwner::Cell {
            id: "c1".into(),
            generation: 1,
        };
        host.record_widget_owner("w1".into(), owner.clone());
        host.mark_owner_pending_hydration(owner.clone());
        assert!(host.is_widget_awaiting_verification("w1"));
        assert!(!host.is_owner_failed(&owner));

        host.mark_owner_failed(owner.clone());
        assert!(host.is_owner_failed(&owner));
        assert_eq!(host.next_unverified_output_retry_attempt(&owner), Some(1));
        // Repeated mark_owner_failed preserves existing retry count!
        host.mark_owner_failed(owner.clone());
        assert_eq!(host.next_unverified_output_retry_attempt(&owner), Some(2));
        assert_eq!(host.next_unverified_output_retry_attempt(&owner), None);

        // Disconnect resets retry attempts while keeping failed owner blocked.
        host.requeue_in_flight_on_disconnect();
        assert!(host.is_owner_failed(&owner));
        assert_eq!(host.next_unverified_output_retry_attempt(&owner), Some(1));

        assert!(host.clear_owner_verification(&owner));
        assert!(!host.is_widget_awaiting_verification("w1"));
    }
}
