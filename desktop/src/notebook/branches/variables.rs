//! Read variable metadata once per form. The input holds the full selection,
//! including names that a marked cell will create on its next run.
use super::*;
use crate::variables_panel::format_type_badge;
use gpui_kit::{component::Selectable as _, uniform_list};
use serde::Deserialize;
use turbobook::{guided::ExploreOp, protocol::VarInfo};

#[derive(Deserialize)]
pub(super) struct Catalog {
    variables: Vec<Variable>,
}

#[derive(Deserialize)]
struct Variable {
    #[serde(flatten)]
    info: VarInfo,
    checkpointable: Option<bool>,
}

pub(super) fn names(value: &str) -> impl Iterator<Item = &str> {
    value
        .split([',', ' ', '\n', '\t'])
        .filter(|s| !s.is_empty())
}

fn toggle(value: &str, name: &str) -> String {
    let mut selected: Vec<_> = names(value).collect();
    if selected.contains(&name) {
        selected.retain(|&s| s != name);
    } else {
        selected.push(name);
    }
    selected.join(", ")
}

impl Notebook {
    pub(in crate::notebook) fn inspect_checkpoint_variables(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Dialog {
            page: Page::Form(Form::Save | Form::Mark(_), input),
            variables,
            ..
        }) = self.branches.dialog.as_mut()
        else {
            return;
        };
        let input = input.clone();
        *variables = None;
        let Some(generation) = self
            .state
            .as_ref()
            .map(|state| state.vars_generation)
            .filter(|_| self.connected())
        else {
            return;
        };
        self.request_remote(
            |client| {
                request(
                    &client,
                    Request::Explore {
                        action: ExploreOp::InspectRuntime,
                    },
                )
            },
            move |this, reply, _, cx| {
                let Some(dialog) = &mut this.branches.dialog else {
                    return;
                };
                if !matches!(&dialog.page, Page::Form(_, current) if current == &input)
                    || this
                        .state
                        .as_ref()
                        .is_none_or(|state| state.vars_generation != generation)
                {
                    return;
                }
                dialog.variables = Some(match reply {
                    Ok(Reply::Exploration(data)) => serde_json::from_value(data)
                        .map_err(|error| format!("Could not read variable details. {error}")),
                    Ok(_) => Err("The runtime did not return variable details.".into()),
                    Err(error) => Err(format!("{error:#}")),
                });
                cx.notify();
            },
            window,
            cx,
        );
    }

    pub(super) fn variable_choices(
        &self,
        dialog: &Dialog,
        input: &Entity<InputState>,
        colors: Colors,
        cx: &Context<Self>,
    ) -> Div {
        let state = &self.branches.catalog;
        let mut body = div().flex().flex_col().gap_1();
        if let Some(branch) = state.branches.iter().find(|b| b.id == state.current) {
            let host = self
                .remote_connection()
                .map(|r| format!("SSH · {} · ", r.destination))
                .unwrap_or_default();
            body = body.child(format!(
                "{host}{} · {} used of {}",
                branch.compute,
                format_size_bytes(state.used_bytes),
                format_size_bytes(state.budget_bytes)
            ));
        }
        let vars = match &dialog.variables {
            None if !self.connected() => return body.child("Reconnect to list variables."),
            None => return body.child("Reading variable names…"),
            Some(Err(message)) => {
                return body.child(div().text_color(colors.warning).child(message.clone()));
            }
            Some(Ok(data)) if data.variables.is_empty() => {
                return body.child("No public variables yet.");
            }
            Some(Ok(data)) => &data.variables,
        };
        let input = input.clone();
        let weak = cx.weak_entity();
        let count = vars.len();
        body.child(
            "Sizes are estimates. The runtime checks the selected values when it saves them.",
        )
        .child(
            uniform_list("checkpoint-variables", count, move |range, _, cx| {
                let Some(book) = weak.upgrade() else {
                    return Vec::new();
                };
                let Some(Dialog {
                    variables: Some(Ok(data)),
                    ..
                }) = &book.read(cx).branches.dialog
                else {
                    return Vec::new();
                };
                let value = input.read(cx).value();
                let selected: HashSet<_> = names(&value).collect();
                range
                    .filter_map(|index| {
                        let variable = data.variables.get(index)?;
                        let info = &variable.info;
                        let name = info.name.clone();
                        let active = selected.contains(name.as_str());
                        let unsupported = variable.checkpointable == Some(false);
                        let size = info
                            .size_bytes
                            .map(format_size_bytes)
                            .unwrap_or_else(|| "Size unknown".into());
                        let input = input.clone();
                        Some(
                            row()
                                .h(px(30.))
                                .w_full()
                                .child(
                                    Button::new(("checkpoint-variable", index))
                                        .small()
                                        .label(if active { "Remove" } else { "Select" })
                                        .accessibility_label(format!(
                                            "{} {name}",
                                            if active { "Remove" } else { "Select" }
                                        ))
                                        .selected(active)
                                        .toggled(active)
                                        .disabled(unsupported && !active)
                                        .on_click(move |_, window, cx| {
                                            input.update(cx, |field, cx| {
                                                field.replace_all(
                                                    toggle(&field.value(), &name),
                                                    window,
                                                    cx,
                                                );
                                                field.focus_handle(cx).focus(window, cx);
                                            });
                                        }),
                                )
                                .child(div().min_w_0().flex_1().truncate().child(info.name.clone()))
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .truncate()
                                        .child(format_type_badge(info)),
                                )
                                .child(div().text_color(colors.muted).child(size))
                                .when(unsupported, |line| {
                                    line.child(
                                        div().text_color(colors.warning).child("Unsupported"),
                                    )
                                }),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .h(px(30. * count.min(6) as f32))
            .w_full(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{TestAppContext, base::test_support::snapshots};

    #[test]
    fn selecting_and_removing_preserves_future_names() {
        assert_eq!(toggle("future, loss", "score"), "future, loss, score");
        assert_eq!(toggle("future, score, score", "score"), "future");
    }

    #[gpui_kit::test]
    fn mark_form_lists_variables_and_disables_unsupported_values(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(gpui_kit::size(px(900.), px(700.)), |w, cx| {
            let mut book = Notebook::unconnected(None, cx);
            book.receive(super::super::super::tests::state(1, "score = 4"), w, cx);
            book.branch_form(Form::Mark("cell".into()), w, cx);
            let data = serde_json::from_value(serde_json::json!({"variables":[
                {"name":"score","type_name":"int","size_bytes":28,"checkpointable":true},
                {"name":"worker","type_name":"function","checkpointable":false}
            ]}))
            .unwrap();
            book.branches.dialog.as_mut().unwrap().variables = Some(Ok(data));
            book
        });
        cx.run_until_parked();
        window
            .update(cx, |_, window, _| {
                let controls = snapshots(window);
                let button = |name| {
                    controls
                        .iter()
                        .find(|entry| entry.label() == Some(name))
                        .unwrap()
                };
                assert_eq!(button("Select worker").disabled(), Some(true));
                assert_ne!(button("Select score").disabled(), Some(true));
            })
            .unwrap();
    }

    #[test]
    fn large_checkpointable_arrays_do_not_require_exploration_transfer() {
        let data: Catalog = serde_json::from_value(serde_json::json!({"variables":[
            {"name":"array","type_name":"ndarray","shape":"(6000000,)","size_bytes":48000000,"transferable":false,"checkpointable":true},
            {"name":"worker","type_name":"function","transferable":false,"checkpointable":false}
        ]})).unwrap();
        assert_eq!(data.variables[0].checkpointable, Some(true));
        assert_eq!(data.variables[0].info.size_bytes, Some(48000000));
        assert_eq!(data.variables[1].checkpointable, Some(false));
        assert!(
            serde_json::from_value::<Catalog>(
                serde_json::json!({"variables":[{"type_name":"int"}]})
            )
            .is_err()
        );
    }
}
