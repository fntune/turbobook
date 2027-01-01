use super::*;

const FIX_TRACEBACK_MAX_LINES: usize = 12;
const FIX_TRACEBACK_MAX_CHARS: usize = 1000;

pub(super) struct Inline {
    pub(super) cell: String,
    pub(super) focus: FocusHandle,
    pub(super) prompt: Entity<TextareaState>,
    pub(super) source: String,
    pub(super) revision: Option<u64>,
    pub(super) selection: Option<String>,
    pub(super) pending: Option<String>,
    pub(super) pending_submission: Option<PendingSubmission>,
}

fn trim_traceback_tail(traceback: &str) -> String {
    let lines: Vec<&str> = traceback.lines().collect();
    let first = lines.iter().position(|line| !line.trim().is_empty());
    let last = lines.iter().rposition(|line| !line.trim().is_empty());
    let (Some(first), Some(last)) = (first, last) else {
        return String::new();
    };
    let slice = &lines[first..=last];
    let mut truncated = false;
    let tail_slice = if slice.len() > FIX_TRACEBACK_MAX_LINES {
        truncated = true;
        &slice[slice.len() - FIX_TRACEBACK_MAX_LINES..]
    } else {
        slice
    };
    let joined = tail_slice.join("\n");
    let char_count = joined.chars().count();
    let bounded = if char_count > FIX_TRACEBACK_MAX_CHARS {
        truncated = true;
        let skip = char_count - FIX_TRACEBACK_MAX_CHARS;
        let start = joined
            .char_indices()
            .nth(skip)
            .map_or(0, |(byte_idx, _)| byte_idx);
        let tail = &joined[start..];
        tail.find('\n')
            .filter(|&nl| nl + 1 < tail.len())
            .map_or(tail, |nl| &tail[nl + 1..])
            .to_owned()
    } else {
        joined
    };
    if truncated {
        format!("…\n{bounded}")
    } else {
        bounded
    }
}

pub(crate) fn build_fix_error_prompt(summary: &str, traceback: &str) -> String {
    let clean_summary = crate::output::strip_ansi(summary).trim().to_owned();
    let clean_traceback = crate::output::strip_ansi(traceback);
    let tail = trim_traceback_tail(&clean_traceback);
    let include_tail = !tail.is_empty() && tail != clean_summary;

    match (clean_summary.is_empty(), include_tail) {
        (false, true) => {
            format!("Fix the error in this cell: {clean_summary}\n\nTraceback:\n{tail}")
        }
        (false, false) => format!("Fix the error in this cell: {clean_summary}"),
        (true, true) => format!("Fix the error in this cell.\n\nTraceback:\n{tail}"),
        (true, false) => "Fix the error in this cell.".into(),
    }
}

impl Notebook {
    pub(crate) fn ask_active_agent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agents.inline.is_some() {
            self.close_inline(window, cx);
        } else {
            self.open_inline(&self.active.clone(), window, cx);
        }
    }

    pub(crate) fn fix_cell_error(
        &mut self,
        id: &str,
        summary: &str,
        traceback: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_inline(id, window, cx);
        let fix_prompt = build_fix_error_prompt(summary, traceback);
        if let Some(inline) = self.agents.inline.as_ref().filter(|i| i.cell == id) {
            let prompt_id = inline.prompt.entity_id();
            inline.prompt.update(cx, |input, cx| {
                input.set_value(fix_prompt, window, cx);
            });
            inline.prompt.read(cx).focus_handle(cx).focus(window, cx);
            self.bump_prompt_version(prompt_id);
            cx.notify();
        }
    }

    pub(crate) fn open_inline(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let id = id.to_owned();
        if self.active != id {
            if self
                .fields
                .get(&self.active)
                .is_some_and(|f| f.dirty(&self.active, cx))
            {
                self.message =
                    Some("Apply the current edits before asking about another cell.".into());
                cx.notify();
                return;
            }
            if self.inherited_cell(&id) {
                self.navigate_to_cell(self.row(&id), window, cx);
            } else {
                self.enter_now(&id, false, false, window, cx);
            }
        }
        self.bind_project(window, cx);
        self.ensure_field(&id, window, cx);
        if !crate::appearance::Shell::pane_pinned(window) && self.shell.pane_open {
            self.close_pane(window, cx);
        }
        if !self.agents.inline.as_ref().is_some_and(|i| i.cell == id) {
            let Some(field) = self.fields.get(&id) else {
                return;
            };
            let input = field.input.read(cx);
            let selection = input.selected_text().to_string();
            self.agents.inline = Some(Inline {
                cell: id.clone(),
                source: input.value().to_string(),
                focus: cx.focus_handle(),
                prompt: prompt("Ask about this cell…", window, cx),
                revision: field.revision,
                selection: (!selection.is_empty()).then_some(selection),
                pending: None,
                pending_submission: None,
            });
        }
        self.refresh_runtime_context(window, cx);
        self.agents
            .inline
            .as_ref()
            .unwrap()
            .prompt
            .read(cx)
            .focus_handle(cx)
            .focus(window, cx);
        cx.notify();
    }

    pub(super) fn close_inline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(inline) = &self.agents.inline {
            self.clear_output_preview(inline.prompt.entity_id());
        }
        self.agents.inline = None;
        self.focus_active_cell(window, cx);
        cx.notify();
    }

    pub(super) fn inline_context(&self, id: &str) -> Option<TurnContext> {
        let path = self.path.as_ref()?;
        let cell = self.cell(id)?;
        let session = self.state.as_ref()?.id.clone();
        let mut uri = url::Url::from_file_path(path).ok()?;
        let fragment = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("cell", id)
            .append_pair("revision", &cell.revision.to_string())
            .finish();
        uri.set_fragment(Some(&fragment));
        let attachments = vec![Attachment {
            uri: uri.to_string(),
            title: format!(
                "{} · Cell {}",
                path.file_name()?.to_string_lossy(),
                self.row(id) + 1,
            ),
            text: cell.source.clone(),
            session: Some(session.clone()),
        }];
        Some(TurnContext {
            policy: None,
            notebook: Some(path.clone()),
            cell: Some(id.into()),
            revision: Some(cell.revision),
            attachments,
            session: Some(session),
        })
    }

    pub(super) fn send_inline(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(i) = &self.agents.inline else { return };
        let text = i.prompt.read(cx).value().to_string();
        if self.publishing || i.pending.is_some() {
            return;
        }
        if !self.connected() {
            self.message = Some("Reconnect to the notebook before you ask the agent.".into());
            cx.notify();
            return;
        }
        if self.agent_config(cx).is_none() {
            if self.has_remote_agent_choices(cx) {
                self.message = Some("Choose a detected agent from the agent menu first.".into());
                cx.notify();
            } else {
                crate::appearance::open_agent_settings(cx);
            }
            return;
        }
        if text.trim().is_empty() {
            return;
        }
        if !self
            .agents
            .project
            .as_ref()
            .is_some_and(|p| p.read(cx).ready())
        {
            self.message = Some(
                "The project agent is unavailable. Check the project folder and agent settings."
                    .into(),
            );
            cx.notify();
            return;
        }
        let id = i.cell.clone();
        if self.active != id {
            self.message = Some("Select this cell again before you send the prompt.".into());
            cx.notify();
            return;
        }
        let Some(field) = self.fields.get(&id) else {
            return;
        };
        let current_revision = self.cell(&id).map(|cell| cell.revision);
        if field.input.read(cx).text() != i.source.as_str() || i.revision != current_revision {
            self.refresh_inline_context(cx);
            return;
        }
        let input = i.prompt.clone();
        self.start_inline(&input, text, cx);
    }

    fn refresh_inline_context(&mut self, cx: &mut Context<Self>) {
        let Some(i) = &mut self.agents.inline else {
            return;
        };
        let Some(field) = self.fields.get(&i.cell) else {
            return;
        };
        i.source = field.input.read(cx).value().to_string();
        i.revision = self
            .state
            .as_ref()
            .and_then(|state| state.cells.iter().find(|cell| cell.id == i.cell))
            .map(|cell| cell.revision);
        i.selection = None;
        self.message = Some("The source changed. Review the current cell before sending.".into());
        cx.notify();
    }

    fn start_inline(
        &mut self,
        input: &Entity<TextareaState>,
        text: String,
        cx: &mut Context<Self>,
    ) {
        let Some(i) = self
            .agents
            .inline
            .as_ref()
            .filter(|i| &i.prompt == input && i.pending.is_none())
        else {
            return;
        };
        let Some(session) = self.state.as_ref().map(|s| s.id.clone()) else {
            return;
        };
        let mut context = self.inline_context(&i.cell).unwrap_or_else(|| TurnContext {
            session: Some(session.clone()),
            notebook: self.path.clone(),
            cell: i.revision.map(|_| i.cell.clone()),
            revision: i.revision,
            ..Default::default()
        });
        context.policy = Some(self.agent_policy(cx));
        let text_to_share = i.selection.as_ref().unwrap_or(&i.source).clone();
        let title = if i.selection.is_some() {
            "Selection"
        } else {
            "Current cell"
        };
        if let Some(first) = context.attachments.first_mut() {
            first.text = text_to_share;
            first.title = title.into();
        } else {
            context.attachments.push(Attachment {
                uri: "turbobook://context/current".into(),
                title: title.into(),
                text: text_to_share,
                session: Some(session),
            });
        }
        if let Err(reason) = self.append_output_preview(input, &mut context.attachments, cx) {
            self.message = Some(reason.into());
            cx.notify();
            return;
        }
        if self.agents.runtime_context.enabled
            && let Some(runtime_ctx) = self.runtime_and_schema_context(cx)
        {
            context.attachments.push(runtime_ctx);
        }
        let input_id = input.entity_id();
        let pending_submission = PendingSubmission {
            input: input_id,
            prompt_version: self.prompt_version(input_id),
            preview_version: self.current_preview_version(input_id),
        };
        let (Some(config), Some(project)) = (self.agent_config(cx), self.agents.project.clone())
        else {
            return;
        };
        match project.update(cx, |p, cx| p.start(None, config, text, context, false, cx)) {
            Ok(id) => {
                self.message = None;
                let inline = self.agents.inline.as_mut().expect("current inline prompt");
                inline.pending = Some(id);
                inline.pending_submission = Some(pending_submission);
            }
            Err(error) => self.message = Some(error.to_string()),
        }
        cx.notify();
    }

    pub(crate) fn render_agent_prompt(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        use crate::appearance::Shell;
        use gpui_kit::{MouseButton, TestSupportExt as _};
        let inline = self.agents.inline.as_ref()?;
        let navigator = if self.project_picker_open() && Shell::navigator_pinned(window) {
            self.shell.effective_left_width()
        } else {
            px(0.)
        };
        let agent = if self.shell.pane_open && Shell::pane_pinned(window) {
            self.shell.effective_right_width(window)
        } else {
            px(0.)
        };
        // When the pinned sidebars leave too little room for all three modes,
        // center the prompt across the workspace without resizing the notebook.
        let (left, right) = if window.viewport_size().width - navigator - agent < px(394.) {
            (px(0.), px(0.))
        } else if crate::preferences::AgentSide::on_left(cx) {
            (agent, navigator)
        } else {
            (navigator, agent)
        };
        let id = inline.cell.as_str();
        let colors = Colors::from(cx);
        let dirty = self.fields.get(id).is_some_and(|f| f.dirty(id, cx));
        let scope = if id.is_empty() {
            "New cell".into()
        } else {
            self.agent_cell_label(id)
        };
        let header = row()
            .child(
                div()
                    .text_sm()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child("Turbobook Agent"),
            )
            .child(div().text_xs().text_color(colors.muted).child(format!(
                "{scope}{}",
                if dirty { " · Unapplied edits" } else { "" }
            )))
            .child(div().flex_1())
            .child(
                action("inline-close", "Esc", Self::close_inline, cx)
                    .accessibility_label("Dismiss agent prompt"),
            );
        let prompt = stack()
            .id("agent-prompt")
            .test_support()
            .track_focus(&inline.focus)
            .capture_action(cx.listener(|n, _: &Escape, w, cx| {
                cx.stop_propagation();
                n.close_inline(w, cx);
            }))
            .occlude()
            .w_full()
            .max_w(px(560.))
            .max_h_full()
            .overflow_y_scroll()
            .rounded(px(16.))
            .shadow_lg()
            .bg(colors.overlay)
            .border_1()
            .border_color(colors.ink(0.16))
            .p_3()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(header)
            .children(inline.selection.as_ref().map(|s| {
                div()
                    .truncate()
                    .text_xs()
                    .text_color(colors.muted)
                    .child(format!("Selection · {s}"))
            }))
            .child(self.composer(&inline.prompt, Composer::Inline, None, window, cx));
        Some(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(left)
                .right(right)
                .occlude()
                .flex()
                .justify_center()
                .items_start()
                .pt(px(48.))
                .px_4()
                .pb_3()
                .bg(gpui_kit::black().opacity(0.08))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|n, _, w, cx| n.close_inline(w, cx)),
                )
                .child(prompt)
                .into_any_element(),
        )
    }
}
