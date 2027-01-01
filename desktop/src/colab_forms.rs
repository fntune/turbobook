//! Sharp 0px native GPUI renderer for Google Colab `#@title` and `#@param` form cells.

use std::{cell::RefCell, collections::HashMap};

use gpui_kit::{
    AnyElement, AppContext as _, Context, ElementId, Entity, FontWeight, InteractiveElement as _,
    IntoElement as _, MouseButton, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window,
    component::{
        ActiveTheme as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::{Input, InputEvent, InputState},
        menu::{DropdownMenu as _, PopupMenuItem},
    },
    div,
    prelude::FluentBuilder as _,
    px,
};
use turbobook::colab_forms::{
    ColabForm, ColabParam, ColabParamKind, FormDisplayMode, parse_colab_form, rewrite_colab_param,
};

use crate::{appearance::Colors, notebook::Notebook};

struct CachedColabForm {
    cell_view: Option<String>,
    source: String,
    form: Option<ColabForm>,
}

struct CachedParamInput {
    state: Entity<InputState>,
    kind: ColabParamKind,
    run_auto: bool,
    last_value: String,
    _subscription: Subscription,
}

#[derive(Default)]
pub(crate) struct ColabFormUiState {
    pub mode_overrides: HashMap<String, FormDisplayMode>,
    inputs: HashMap<(String, String), CachedParamInput>,
    pub(crate) errors: HashMap<(String, String), String>,
    form_cache: RefCell<HashMap<String, CachedColabForm>>,
}

impl ColabFormUiState {
    pub(crate) fn effective_mode(&self, cell_id: &str, form: &ColabForm) -> FormDisplayMode {
        self.mode_overrides
            .get(cell_id)
            .copied()
            .unwrap_or(form.display_mode)
    }

    pub(crate) fn set_mode(&mut self, cell_id: String, mode: FormDisplayMode) {
        self.mode_overrides.insert(cell_id, mode);
    }

    pub(crate) fn clear_cell(&mut self, cell_id: &str) {
        self.mode_overrides.remove(cell_id);
        self.inputs.retain(|(cid, _), _| cid != cell_id);
        self.errors.retain(|(cid, _), _| cid != cell_id);
        self.form_cache.borrow_mut().remove(cell_id);
    }

    pub(crate) fn clear_all(&mut self) {
        self.mode_overrides.clear();
        self.inputs.clear();
        self.errors.clear();
        self.form_cache.borrow_mut().clear();
    }
}

fn param_uses_text_input(kind: &ColabParamKind) -> bool {
    matches!(
        kind,
        ColabParamKind::String { .. }
            | ColabParamKind::Integer
            | ColabParamKind::Number
            | ColabParamKind::Date
            | ColabParamKind::Raw
            | ColabParamKind::Dropdown {
                allow_input: true,
                ..
            }
    )
}

pub(crate) fn step_slider_value(
    current: &str,
    min: f64,
    max: f64,
    step: f64,
    delta_steps: i32,
) -> String {
    let base = current.trim().parse::<f64>().unwrap_or(min);
    let safe_step = if step > 0.0 { step } else { 1.0 };
    let next = (base + f64::from(delta_steps) * safe_step).clamp(min, max);
    if (safe_step.fract()).abs() < 1e-9 && (min.fract()).abs() < 1e-9 {
        format!("{}", next.round() as i64)
    } else {
        let rounded = (next * 1_000_000.0).round() / 1_000_000.0;
        format!("{rounded}")
    }
}

impl Notebook {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_colab_param_change(
        &mut self,
        cell_id: &str,
        param_name: &str,
        new_value: &str,
        kind: &ColabParamKind,
        run_auto: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = (cell_id.to_owned(), param_name.to_owned());
        let current_source = self
            .fields
            .get(cell_id)
            .map(|field| field.input.read(cx).value().to_string())
            .or_else(|| self.cell(cell_id).map(|cell| cell.source.clone()))
            .unwrap_or_default();
        let Some(updated) = rewrite_colab_param(&current_source, param_name, new_value, kind)
        else {
            let expected = match kind {
                ColabParamKind::Integer => "a whole integer",
                ColabParamKind::Number | ColabParamKind::Slider { .. } => "a finite number",
                ColabParamKind::Dropdown { .. } => "a finite number or valid option",
                _ => "a valid value",
            };
            let error = format!(
                "Invalid value for `{param_name}`: expected {expected}. Restored previous value."
            );
            let restored = self
                .colab_form_for_cell(cell_id, cx)
                .and_then(|form| {
                    form.params
                        .into_iter()
                        .find(|p| p.name == param_name)
                        .map(|p| p.value)
                })
                .or_else(|| {
                    self.colab_forms
                        .inputs
                        .get(&key)
                        .map(|cached| cached.last_value.clone())
                });
            if let Some(restored) = restored
                && let Some(cached) = self.colab_forms.inputs.get_mut(&key)
            {
                cached.last_value = restored.clone();
                cached.state.update(cx, |input, cx| {
                    if input.value().as_ref() != restored {
                        input.set_value(restored, window, cx);
                    }
                });
            }
            self.colab_forms.errors.insert(key, error.clone());
            self.message = Some(error);
            self.remeasure(cell_id);
            cx.notify();
            return;
        };
        let had_error = self.colab_forms.errors.remove(&key).is_some();
        if updated == current_source {
            if let Some(live_val) = self.colab_form_for_cell(cell_id, cx).and_then(|form| {
                form.params
                    .into_iter()
                    .find(|p| p.name == param_name)
                    .map(|p| p.value)
            }) && let Some(cached) = self.colab_forms.inputs.get_mut(&key)
            {
                cached.last_value = live_val.clone();
                cached.state.update(cx, |input, cx| {
                    if input.value().as_ref() != live_val {
                        input.set_value(live_val, window, cx);
                    }
                });
            }
            if had_error {
                self.remeasure(cell_id);
                cx.notify();
            }
            return;
        }
        self.apply_cell_text_replacement_with_run(
            cell_id,
            updated,
            run_auto && self.connected(),
            window,
            cx,
        );
    }

    pub(crate) fn colab_form_for_cell(
        &self,
        cell_id: &str,
        cx: &Context<Self>,
    ) -> Option<ColabForm> {
        let cell = self.cell(cell_id)?;
        if cell.kind != turbobook::protocol::CellKind::Code {
            return None;
        }
        let field = self.fields.get(cell_id);
        {
            let cache = self.colab_forms.form_cache.borrow();
            if let Some(cached) = cache.get(cell_id)
                && cached.cell_view == cell.cell_view
            {
                let same_source = match field {
                    Some(f) => f.input.read(cx).text() == cached.source.as_str(),
                    None => cell.source == cached.source,
                };
                if same_source {
                    return cached.form.clone();
                }
            }
        }
        let source = field
            .map(|f| f.input.read(cx).value().to_string())
            .unwrap_or_else(|| cell.source.clone());
        let parsed = if source.contains("#@") {
            parse_colab_form(&source, cell.cell_view.as_deref())
        } else {
            None
        };
        self.colab_forms.form_cache.borrow_mut().insert(
            cell_id.to_owned(),
            CachedColabForm {
                cell_view: cell.cell_view.clone(),
                source,
                form: parsed.clone(),
            },
        );
        parsed
    }

    fn ensure_colab_param_input(
        &mut self,
        cell_id: &str,
        param: &ColabParam,
        run_auto: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let key = (cell_id.to_owned(), param.name.clone());
        if let Some(existing) = self.colab_forms.inputs.get_mut(&key)
            && existing.kind == param.kind
            && existing.run_auto == run_auto
        {
            if existing.last_value != param.value {
                existing.last_value = param.value.clone();
                let val = param.value.clone();
                existing.state.update(cx, |input, cx| {
                    if input.value().as_ref() != val {
                        input.set_value(val, window, cx);
                    }
                });
            }
            return existing.state.clone();
        }

        let placeholder = match &param.kind {
            ColabParamKind::String {
                placeholder: Some(ph),
            } => ph.clone(),
            ColabParamKind::Date => "YYYY-MM-DD".into(),
            ColabParamKind::Integer => "0".into(),
            ColabParamKind::Number => "0.0".into(),
            ColabParamKind::Raw => "Python expression".into(),
            _ => String::new(),
        };
        let initial = param.value.clone();
        let state = cx.new(|cx| {
            let mut input = InputState::new(window, cx).default_value(initial.clone());
            if !placeholder.is_empty() {
                input = input.placeholder(placeholder);
            }
            input
        });
        let cid = cell_id.to_owned();
        let pname = param.name.clone();
        let subscription = cx.subscribe_in(
            &state,
            window,
            move |this, entity, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let is_current = this
                        .colab_forms
                        .inputs
                        .get(&(cid.clone(), pname.clone()))
                        .is_some_and(|cached| cached.state == *entity);
                    if !is_current {
                        return;
                    }
                    let Some(live_form) = this.colab_form_for_cell(&cid, cx) else {
                        return;
                    };
                    let Some(live_param) = live_form.params.iter().find(|p| p.name == pname) else {
                        return;
                    };
                    if !param_uses_text_input(&live_param.kind) {
                        return;
                    }
                    let next = entity.read(cx).value().to_string();
                    this.apply_colab_param_change(
                        &cid,
                        &pname,
                        &next,
                        &live_param.kind,
                        live_form.run_auto,
                        window,
                        cx,
                    );
                }
            },
        );
        self.colab_forms.inputs.insert(
            key,
            CachedParamInput {
                state: state.clone(),
                kind: param.kind.clone(),
                run_auto,
                last_value: initial,
                _subscription: subscription,
            },
        );
        state
    }

    pub(crate) fn render_colab_form_card(
        &mut self,
        cell_id: &str,
        form: &ColabForm,
        mode: FormDisplayMode,
        colors: Colors,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.colab_forms.inputs.retain(|(cid, pname), _| {
            if cid != cell_id {
                return true;
            }
            form.params
                .iter()
                .any(|p| p.name == *pname && param_uses_text_input(&p.kind))
        });
        self.colab_forms.errors.retain(|(cid, pname), _| {
            if cid != cell_id {
                return true;
            }
            form.params.iter().any(|p| p.name == *pname)
        });
        let mono = cx.theme().mono_font_family.clone();
        let title = form
            .title
            .clone()
            .unwrap_or_else(|| "Parameters".to_owned());

        let mut mode_bar = div()
            .flex()
            .items_center()
            .gap(px(1.))
            .p(px(1.))
            .border_1()
            .border_color(colors.stroke())
            .bg(colors.ink(0.03));
        for (target_mode, label) in [
            (FormDisplayMode::Form, "Form"),
            (FormDisplayMode::Code, "Code"),
            (FormDisplayMode::Both, "Both"),
        ] {
            let selected = mode == target_mode;
            let cid = cell_id.to_owned();
            mode_bar = mode_bar.child(
                div()
                    .id((
                        ElementId::from(format!("colab-form-mode-{label}")),
                        SharedString::from(cell_id.to_owned()),
                    ))
                    .h(px(18.))
                    .px(px(6.))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .font_family(mono.clone())
                    .text_size(px(10.))
                    .text_color(if selected {
                        colors.foreground
                    } else {
                        colors.muted
                    })
                    .when(selected, |d| d.bg(colors.plate_fill(true)))
                    .when(!selected, |d| d.hover(|s| s.bg(colors.ink(0.06))))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.colab_forms.set_mode(cid.clone(), target_mode);
                        this.remeasure(&cid);
                        cx.notify();
                    }))
                    .child(label),
            );
        }

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .px_3()
            .py(px(6.))
            .border_b_1()
            .border_color(colors.hairline())
            .bg(colors.ink(0.025))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(colors.foreground)
                            .truncate()
                            .child(title),
                    )
                    .when(form.run_auto, |r| {
                        r.child(
                            div()
                                .px(px(4.))
                                .py(px(1.))
                                .border_1()
                                .border_color(colors.accent.opacity(0.4))
                                .bg(colors.accent.opacity(0.10))
                                .font_family(mono.clone())
                                .text_size(px(9.))
                                .text_color(colors.accent)
                                .child("AUTO"),
                        )
                    }),
            )
            .child(mode_bar);

        let mut rows = div().flex().flex_col().gap(px(6.)).px_3().py(px(8.));
        for (idx, param) in form.params.iter().enumerate() {
            let control = self.render_colab_param_control(
                cell_id,
                idx,
                param,
                form.run_auto,
                colors,
                window,
                cx,
            );
            let validation_error = self
                .colab_forms
                .errors
                .get(&(cell_id.to_owned(), param.name.clone()))
                .cloned();
            rows = rows.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .min_w_0()
                            .child(
                                div()
                                    .w(px(136.))
                                    .flex_shrink_0()
                                    .truncate()
                                    .font_family(mono.clone())
                                    .text_size(px(11.))
                                    .text_color(colors.muted)
                                    .child(param.name.clone()),
                            )
                            .child(div().flex_1().min_w_0().child(control)),
                    )
                    .when_some(validation_error, |d, err| {
                        d.child(
                            div()
                                .pl(px(148.))
                                .text_size(px(10.))
                                .text_color(colors.danger)
                                .child(err),
                        )
                    }),
            );
        }

        let show_body = mode != FormDisplayMode::Code && !form.params.is_empty();
        div()
            .id((
                ElementId::from("colab-form-card"),
                SharedString::from(cell_id.to_owned()),
            ))
            .flex()
            .flex_col()
            .min_w_0()
            .w_full()
            .border_b_1()
            .border_color(colors.hairline())
            .bg(colors.ink(0.015))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(header)
            .when(show_body, |d| d.child(rows))
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_colab_param_control(
        &mut self,
        cell_id: &str,
        idx: usize,
        param: &ColabParam,
        run_auto: bool,
        colors: Colors,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mono = cx.theme().mono_font_family.clone();
        match &param.kind {
            ColabParamKind::Boolean => {
                let checked = matches!(
                    param.value.trim().to_ascii_lowercase().as_str(),
                    "true" | "1" | "yes"
                );
                let cid = cell_id.to_owned();
                let pname = param.name.clone();
                let next_val = if checked { "False" } else { "True" };
                div()
                    .id((
                        ElementId::from(format!("colab-bool-{idx}")),
                        SharedString::from(cell_id.to_owned()),
                    ))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.apply_colab_param_change(
                            &cid,
                            &pname,
                            next_val,
                            &ColabParamKind::Boolean,
                            run_auto,
                            window,
                            cx,
                        );
                    }))
                    .child(
                        div()
                            .size(px(15.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .border_1()
                            .border_color(if checked {
                                colors.accent
                            } else {
                                colors.stroke()
                            })
                            .bg(if checked {
                                colors.accent
                            } else {
                                colors.surface
                            })
                            .text_size(px(10.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(if checked {
                                gpui_kit::rgb(0xffffff).into()
                            } else {
                                colors.muted
                            })
                            .child(if checked { "✓" } else { "" }),
                    )
                    .child(
                        div()
                            .font_family(mono)
                            .text_size(px(11.))
                            .text_color(colors.foreground)
                            .child(if checked { "True" } else { "False" }),
                    )
                    .into_any_element()
            }
            ColabParamKind::Slider { min, max, step } => {
                let min = *min;
                let max = *max;
                let step = *step;
                let val_num = param.value.trim().parse::<f64>().unwrap_or(min);
                let ratio = if (max - min).abs() > 1e-12 {
                    ((val_num - min) / (max - min)).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };
                let dec_val = step_slider_value(&param.value, min, max, step, -1);
                let inc_val = step_slider_value(&param.value, min, max, step, 1);
                let cid_dec = cell_id.to_owned();
                let cid_inc = cell_id.to_owned();
                let pname_dec = param.name.clone();
                let pname_inc = param.name.clone();
                let kind_dec = param.kind.clone();
                let kind_inc = param.kind.clone();
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .id((
                                ElementId::from(format!("colab-slider-dec-{idx}")),
                                SharedString::from(cell_id.to_owned()),
                            ))
                            .size(px(22.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .border_1()
                            .border_color(colors.stroke())
                            .bg(colors.surface)
                            .hover(|s| s.bg(colors.ink(0.08)))
                            .font_family(mono.clone())
                            .text_size(px(12.))
                            .text_color(colors.foreground)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.apply_colab_param_change(
                                    &cid_dec, &pname_dec, &dec_val, &kind_dec, run_auto, window, cx,
                                );
                            }))
                            .child("−"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .h(px(6.))
                            .border_1()
                            .border_color(colors.stroke())
                            .bg(colors.ink(0.06))
                            .child(
                                div()
                                    .h_full()
                                    .w(gpui_kit::relative(ratio))
                                    .bg(colors.accent),
                            ),
                    )
                    .child(
                        div()
                            .id((
                                ElementId::from(format!("colab-slider-inc-{idx}")),
                                SharedString::from(cell_id.to_owned()),
                            ))
                            .size(px(22.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .border_1()
                            .border_color(colors.stroke())
                            .bg(colors.surface)
                            .hover(|s| s.bg(colors.ink(0.08)))
                            .font_family(mono.clone())
                            .text_size(px(12.))
                            .text_color(colors.foreground)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.apply_colab_param_change(
                                    &cid_inc, &pname_inc, &inc_val, &kind_inc, run_auto, window, cx,
                                );
                            }))
                            .child("+"),
                    )
                    .child(
                        div()
                            .min_w(px(46.))
                            .font_family(mono)
                            .text_size(px(11.))
                            .text_color(colors.foreground)
                            .child(param.value.clone()),
                    )
                    .into_any_element()
            }
            ColabParamKind::Dropdown {
                options,
                allow_input,
            } => {
                let current = param.value.clone();
                let options = options.clone();
                let allow_input = *allow_input;
                let weak = cx.weak_entity();
                let cid = cell_id.to_owned();
                let pname = param.name.clone();
                let pkind = param.kind.clone();
                let dropdown = Button::new((
                    ElementId::from(format!("colab-dropdown-{idx}")),
                    SharedString::from(cell_id.to_owned()),
                ))
                .small()
                .ghost()
                .h(px(24.))
                .px_2()
                .bg(colors.surface)
                .border_1()
                .border_color(colors.stroke())
                .dropdown_caret(true)
                .label(if current.is_empty() {
                    "Select…".to_owned()
                } else {
                    current.clone()
                })
                .dropdown_menu_with_anchor(
                    gpui_kit::Anchor::TopLeft,
                    move |mut menu, _, _| {
                        for opt in &options {
                            let is_sel = opt == &current;
                            let title = if is_sel {
                                format!("✓ {opt}")
                            } else {
                                opt.clone()
                            };
                            let wk = weak.clone();
                            let cid = cid.clone();
                            let pname = pname.clone();
                            let pkind = pkind.clone();
                            let val = opt.clone();
                            menu = menu.item(PopupMenuItem::new(title).on_click(
                                move |_, window, cx| {
                                    let _ = wk.update(cx, |this, cx| {
                                        this.apply_colab_param_change(
                                            &cid, &pname, &val, &pkind, run_auto, window, cx,
                                        );
                                    });
                                },
                            ));
                        }
                        menu
                    },
                );
                if allow_input {
                    let input_state =
                        self.ensure_colab_param_input(cell_id, param, run_auto, window, cx);
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(dropdown)
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(90.))
                                .child(Input::new(&input_state).small()),
                        )
                        .into_any_element()
                } else {
                    dropdown.into_any_element()
                }
            }
            ColabParamKind::String { .. }
            | ColabParamKind::Integer
            | ColabParamKind::Number
            | ColabParamKind::Date
            | ColabParamKind::Raw => {
                let input_state =
                    self.ensure_colab_param_input(cell_id, param, run_auto, window, cx);
                div()
                    .max_w(px(340.))
                    .child(Input::new(&input_state).small())
                    .into_any_element()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slider_stepping_clamps_and_formats_int_and_float() {
        assert_eq!(step_slider_value("32", 8.0, 128.0, 8.0, 1), "40");
        assert_eq!(step_slider_value("8", 8.0, 128.0, 8.0, -1), "8");
        assert_eq!(step_slider_value("128", 8.0, 128.0, 8.0, 1), "128");
        assert_eq!(step_slider_value("0.25", 0.0, 1.0, 0.25, 1), "0.5");
        assert_eq!(step_slider_value("bad", 10.0, 50.0, 5.0, 1), "15");
    }

    #[test]
    fn form_ui_state_tracks_display_mode_overrides() {
        let mut ui = ColabFormUiState::default();
        let form = parse_colab_form(
            "#@title Demo { display-mode: \"form\" }\nx = 1 #@param {type:\"integer\"}",
            None,
        )
        .unwrap();
        assert_eq!(ui.effective_mode("c1", &form), FormDisplayMode::Form);
        ui.set_mode("c1".into(), FormDisplayMode::Both);
        assert_eq!(ui.effective_mode("c1", &form), FormDisplayMode::Both);
        ui.clear_cell("c1");
        assert_eq!(ui.effective_mode("c1", &form), FormDisplayMode::Form);
    }

    #[gpui_kit::test]
    fn colab_form_cache_invalidates_on_local_draft_and_ignores_stale_param_inputs(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.receive(
                crate::notebook::tests::state(1, "x = 'hello' #@param {type:\"string\"}"),
                w,
                cx,
            );
            book.enter_now("cell", false, false, w, cx);
            book
        });
        cx.run_until_parked();
        window
            .update(cx, |book, w, cx| {
                // Positive cache hit for string param.
                let form1 = book.colab_form_for_cell("cell", cx).unwrap();
                assert!(matches!(
                    form1.params[0].kind,
                    ColabParamKind::String { .. }
                ));
                let old_input =
                    book.ensure_colab_param_input("cell", &form1.params[0], false, w, cx);

                // Mutate local draft (same server revision!) to integer + run:"auto".
                book.fields["cell"].input.update(cx, |input, cx| {
                    input.set_value(
                        "#@title Demo { run: \"auto\" }\nx = 10 #@param {type:\"integer\"}",
                        w,
                        cx,
                    );
                });
                let form2 = book.colab_form_for_cell("cell", cx).unwrap();
                assert!(form2.run_auto);
                assert_eq!(form2.params[0].kind, ColabParamKind::Integer);

                // Requesting the param input recreates it for the new kind + run_auto.
                let new_input =
                    book.ensure_colab_param_input("cell", &form2.params[0], true, w, cx);
                assert_ne!(old_input, new_input);

                // A late blur on the old input must NOT rewrite the cell with stale string quotes.
                old_input.update(cx, |input, cx| {
                    input.set_value("stale_str", w, cx);
                    cx.emit(InputEvent::Blur);
                });
                (new_input,)
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |book, w, cx| {
                assert!(
                    book.fields["cell"]
                        .input
                        .read(cx)
                        .value()
                        .contains("x = 10")
                );

                // Committing the live input writes an unquoted integer using the live kind.
                let new_input = book.colab_forms.inputs[&("cell".into(), "x".into())]
                    .state
                    .clone();
                new_input.update(cx, |input, cx| {
                    input.set_value("42", w, cx);
                    cx.emit(InputEvent::PressEnter {
                        secondary: false,
                        shift: false,
                    });
                });
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |book, _, cx| {
                assert!(
                    book.fields["cell"]
                        .input
                        .read(cx)
                        .value()
                        .contains("x = 42")
                );
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn invalid_numeric_colab_param_shows_validation_error_and_restores_previous_value(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(800.), px(500.)), |w, cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.receive(
                crate::notebook::tests::state(
                    1,
                    "epochs = 10 #@param {type:\"integer\"}\nlr = 0.01 #@param {type:\"number\"}",
                ),
                w,
                cx,
            );
            book.enter_now("cell", false, false, w, cx);
            book
        });
        cx.run_until_parked();
        window
            .update(cx, |book, w, cx| {
                let form = book.colab_form_for_cell("cell", cx).unwrap();
                let int_input =
                    book.ensure_colab_param_input("cell", &form.params[0], false, w, cx);
                let num_input =
                    book.ensure_colab_param_input("cell", &form.params[1], false, w, cx);

                // Commit invalid integer "abc".
                int_input.update(cx, |input, cx| {
                    input.set_value("abc", w, cx);
                    cx.emit(InputEvent::PressEnter {
                        secondary: false,
                        shift: false,
                    });
                });
                // Commit non-finite float "NaN".
                num_input.update(cx, |input, cx| {
                    input.set_value("NaN", w, cx);
                    cx.emit(InputEvent::Blur);
                });
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |book, w, cx| {
                let int_input = &book.colab_forms.inputs[&("cell".into(), "epochs".into())].state;
                let num_input = &book.colab_forms.inputs[&("cell".into(), "lr".into())].state;
                // Both inputs were restored to their last accepted values so displayed UI matches code.
                assert_eq!(int_input.read(cx).value(), "10");
                assert_eq!(num_input.read(cx).value(), "0.01");
                assert!(
                    book.colab_forms
                        .errors
                        .get(&("cell".into(), "epochs".into()))
                        .is_some_and(|e| e.contains("whole integer"))
                );
                assert!(
                    book.colab_forms
                        .errors
                        .get(&("cell".into(), "lr".into()))
                        .is_some_and(|e| e.contains("finite number"))
                );
                assert!(
                    book.message
                        .as_deref()
                        .is_some_and(|m| m.contains("Invalid"))
                );
                assert!(
                    book.fields["cell"]
                        .input
                        .read(cx)
                        .value()
                        .contains("epochs = 10")
                );

                // A subsequent valid commit clears the error and updates the code.
                int_input.clone().update(cx, |input, cx| {
                    input.set_value("25", w, cx);
                    cx.emit(InputEvent::PressEnter {
                        secondary: false,
                        shift: false,
                    });
                });
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |book, _, cx| {
                assert!(
                    !book
                        .colab_forms
                        .errors
                        .contains_key(&("cell".into(), "epochs".into()))
                );
                assert!(
                    book.fields["cell"]
                        .input
                        .read(cx)
                        .value()
                        .contains("epochs = 25")
                );
            })
            .unwrap();
    }
}
