//! Capture only the source and result a user chose for their next request.
use super::*;
use gpui_kit::{
    EntityId,
    base::SelectableText,
    component::{ActiveTheme as _, Disableable as _},
};
use turbobook::{guided::Mode as AgentMode, protocol::Outcome};

pub(super) const OUTPUT_URI: &str = "turbobook://context/output";
const OUTPUT_BYTES: usize = 4096;
const MAX_SOURCE_BYTES: usize = 32 * 1024;
const MAX_CELLS: usize = 12;
const CHANGED: &str = "Output changed. Remove this preview and select the result again.";
const LOADING: &str = "Loading output…";
const READ_ERROR: &str = "Could not load output. Remove the preview and try again.";
const SOURCE_LIMIT: &str =
    "Choose up to 12 cells and 32 KiB of source. Use Shift and the arrow keys to select cells.";

#[derive(Clone, Copy)]
pub(super) enum SourceScope {
    Current,
    Selected,
    Notebook,
}

pub(super) struct OutputPreview {
    input: EntityId,
    version: u64,
    state: Result<PreviewState, &'static str>,
}

enum PreviewState {
    Loading(OutputTarget),
    Ready(Capture),
}

#[derive(Clone)]
struct OutputTarget {
    session: String,
    cell: String,
    revision: u64,
    range: OutputRange,
}

struct Capture {
    target: OutputTarget,
    text: SharedString,
    partial: bool,
}

fn append_bounded(text: &mut String, value: &str) -> bool {
    let remaining = OUTPUT_BYTES - text.len();
    let end = value.floor_char_boundary(remaining);
    text.push_str(&value[..end]);
    end == value.len()
}

struct PreviewWriter<'a>(&'a mut String);

impl std::fmt::Write for PreviewWriter<'_> {
    fn write_str(&mut self, value: &str) -> std::fmt::Result {
        append_bounded(self.0, value)
            .then_some(())
            .ok_or(std::fmt::Error)
    }
}

impl DraftSource {
    fn add_to(self, items: &mut Vec<Self>) -> Result<bool, &'static str> {
        let mut count = self.cells;
        let mut bytes = self.capture.text.len();
        for item in items.iter() {
            if item
                .capture
                .is_capture(&self.capture.uri, self.capture.session.as_deref())
            {
                return Ok(false);
            }
            count += item.cells;
            bytes += item.capture.text.len();
        }
        if count > MAX_CELLS || bytes > MAX_SOURCE_BYTES {
            return Err(SOURCE_LIMIT);
        }
        items.push(self);
        Ok(true)
    }
}

impl Notebook {
    fn source_snapshot(&self, scope: SourceScope, cx: &App) -> Result<DraftSource, &'static str> {
        let path = self
            .path
            .as_ref()
            .ok_or("Save the notebook before attaching it.")?;
        let state = self.state.as_ref().ok_or("Connect to a notebook first.")?;
        let cells = &state.cells;
        let rows = match scope {
            SourceScope::Current => self.row(&self.active)..self.row(&self.active) + 1,
            SourceScope::Selected => {
                let range = self.selection();
                *range.start()..*range.end() + 1
            }
            SourceScope::Notebook => 0..cells.len(),
        };
        let source = cells
            .get(rows.clone())
            .filter(|v| !v.is_empty())
            .ok_or("Select an applied cell to attach its source.")?;
        if source.len() > MAX_CELLS {
            return Err(SOURCE_LIMIT);
        }
        let mut text = String::new();
        for (index, cell) in rows.clone().zip(source) {
            if self
                .fields
                .get(&cell.id)
                .is_some_and(|field| field.conflict.is_some() || field.dirty(&cell.id, cx))
            {
                return Err("Apply or discard the selected edits before sharing the source.");
            }
            let kind = match cell.kind {
                CellKind::Code => "Python",
                CellKind::Markdown => "Markdown",
                CellKind::Sql => "SQL",
            };
            let label = format!("Cell {} · {kind} · revision {}\n", index + 1, cell.revision);
            if text.len() + label.len() + cell.source.len() + 2 > MAX_SOURCE_BYTES {
                return Err(SOURCE_LIMIT);
            }
            text.push_str(&label);
            text.push_str(&cell.source);
            text.push_str("\n\n");
        }
        let mut uri = url::Url::from_file_path(path).map_err(|_| "Save the notebook first.")?;
        let mut fragment = url::form_urlencoded::Serializer::new(String::new());
        let title = if let [cell] = source {
            fragment
                .append_pair("cell", &cell.id)
                .append_pair("revision", &cell.revision.to_string());
            format!("Cell {} · Source", rows.start + 1)
        } else {
            fragment
                .append_pair("revision", &state.revision.to_string())
                .append_pair("rows", &format!("{}-{}", rows.start + 1, rows.end));
            format!("Cells {}–{} · Source", rows.start + 1, rows.end)
        };
        uri.set_fragment(Some(&fragment.finish()));
        Ok(DraftSource {
            cells: source.len(),
            capture: Attachment {
                uri: uri.to_string(),
                title,
                text,
                session: Some(state.id.clone()),
            },
        })
    }

    pub(super) fn attach_source(&mut self, scope: SourceScope, cx: &mut Context<Self>) {
        let Some(project) = self.agents.project.clone() else {
            return;
        };
        let result = self.source_snapshot(scope, cx).and_then(|source| {
            if let Some(target) = &self.agents.selected {
                project.update(cx, |project, cx| {
                    if source.add_to(project.attachments.entry(target.0.clone()).or_default())? {
                        project.turn_changed(target, false, cx);
                    }
                    Ok(())
                })
            } else {
                source.add_to(&mut self.agents.draft_sources).map(|_| ())
            }
        });
        if let Err(reason) = result {
            self.message = Some(reason.into());
        }
        cx.notify();
    }

    fn current_result(&self, id: &str, cx: &App) -> Result<OutputRange, &'static str> {
        let cell = self.cell(id).ok_or("Select a cell with output first.")?;
        if cell.previous_session
            || cell.result_revision != Some(cell.revision)
            || self
                .fields
                .get(id)
                .is_some_and(|field| field.conflict.is_some() || field.dirty(id, cx))
        {
            return Err("Run the current cell before sharing its output.");
        }
        if self
            .state
            .as_ref()
            .and_then(|state| state.active.as_ref())
            .and_then(|key| self.runs.get(key))
            .is_some_and(|run| run.run.cell.as_deref() == Some(id))
        {
            return Err("Wait until the cell finishes.");
        }
        if let Some(index) = self.runs_by_cell.get(id) {
            if !index.waiting.is_empty() {
                return Err("Wait until the cell finishes.");
            }
            if let Some(run) = index.latest.as_ref().and_then(|key| self.runs.get(key))
                && (run.run.outcome != Some(Outcome::Succeeded)
                    || run.run.revision != Some(cell.revision))
            {
                return Err("A successful run of this revision is required.");
            }
        }
        self.result_range(id)
            .filter(|range| range.count > 0)
            .ok_or("The selected cell has no output.")
    }

    fn output_target(&self, cx: &App) -> Result<OutputTarget, &'static str> {
        let id = &self.active;
        let range = self.current_result(id, cx)?;
        Ok(OutputTarget {
            session: self.state.as_ref().expect("current result").id.clone(),
            cell: id.clone(),
            revision: self.cell(id).expect("current result").revision,
            range,
        })
    }

    fn check_target(&self, target: &OutputTarget, cx: &App) -> Result<(), &'static str> {
        if self.active != target.cell
            || self.state.as_ref().is_none_or(|s| s.id != target.session)
            || self
                .cell(&target.cell)
                .is_none_or(|cell| cell.revision != target.revision)
            || self.current_result(&target.cell, cx).as_ref() != Ok(&target.range)
        {
            return Err(CHANGED);
        }
        Ok(())
    }

    fn load_preview(
        &mut self,
        target: OutputTarget,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Result<PreviewState, &'static str> {
        let range = &target.range;
        if self
            .outputs
            .get(&range.owner)
            .is_none_or(|output| output.received < range.count)
        {
            self.hydrate_output(range, window, cx);
        }
        let output = &self.outputs[&range.owner];
        if output.pending.is_some() {
            return Ok(PreviewState::Loading(target));
        }
        if output.error.is_some() || output.received != range.count {
            return Err(READ_ERROR);
        }
        let mut text = String::new();
        let mut partial = false;
        for item in &output.values {
            if !text.is_empty() && !text.ends_with('\n') && !append_bounded(&mut text, "\n") {
                partial = true;
                break;
            }
            let complete = match item {
                OutputItem::Stream(_, transcript) => transcript
                    .read(cx)
                    .chunks()
                    .all(|part| append_bounded(&mut text, part)),
                OutputItem::Result(item) => match &**item {
                    PresentedOutput::Text(value)
                    | PresentedOutput::Markdown(value)
                    | PresentedOutput::Latex(value) => append_bounded(&mut text, value),
                    PresentedOutput::Table(table) => {
                        partial |= !table.row_count_exact
                            || table.rows.len() != table.total_rows
                            || table.columns.len() != table.total_columns
                            || table.truncated_values > 0;
                        table
                            .write_csv(0..table.rows.len(), &mut PreviewWriter(&mut text))
                            .is_ok()
                    }
                    _ => {
                        partial = true;
                        continue;
                    }
                },
            };
            if !complete {
                partial = true;
                break;
            }
        }
        let plain = crate::output::strip_ansi(&text);
        if plain.trim().is_empty() {
            return Err("There is no text or table preview. Use Explore to inspect the data.");
        }
        Ok(PreviewState::Ready(Capture {
            target,
            text: plain.into(),
            partial,
        }))
    }

    fn preview_for(&self, input: EntityId) -> Option<&OutputPreview> {
        self.agents
            .output_preview
            .as_ref()
            .filter(|p| p.input == input)
    }

    pub(super) fn current_preview_version(&self, input: EntityId) -> Option<u64> {
        self.preview_for(input).map(|preview| preview.version)
    }

    pub(super) fn clear_output_preview(&mut self, input: EntityId) {
        if self.preview_for(input).is_some() {
            self.agents.next_preview_version += 1;
            self.agents.output_preview = None;
        }
    }

    pub(super) fn clear_output_preview_if_version(
        &mut self,
        input: EntityId,
        expected: Option<u64>,
    ) {
        let Some(expected) = expected else {
            return;
        };
        if self
            .preview_for(input)
            .is_some_and(|preview| preview.version == expected)
        {
            self.agents.next_preview_version += 1;
            self.agents.output_preview = None;
        }
    }

    pub(super) fn toggle_output_preview(
        &mut self,
        input: EntityId,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        // A queued metadata fetch may dispatch its prompt once it returns.
        if self.agent_policy(cx).mode != AgentMode::Ask
            || self.agents.runtime_context.pending_thread_send == Some(self.generation)
        {
            return;
        }
        self.agents.next_preview_version += 1;
        let version = self.agents.next_preview_version;
        self.agents.output_preview = if self.preview_for(input).is_some() {
            None
        } else {
            let state = self.output_target(cx).and_then(|target| {
                // Only another explicit click may retry a failed output read.
                if let Some(output) = self.outputs.get_mut(&target.range.owner)
                    && output.pending.is_none()
                    && output.error.is_some()
                {
                    output.requested = output.received;
                }
                self.load_preview(target, window, cx)
            });
            Some(OutputPreview {
                input,
                version,
                state,
            })
        };
        cx.notify();
    }

    pub(in crate::notebook) fn finish_output_preview(
        &mut self,
        owner: &OutputOwner,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(OutputPreview {
            input,
            version,
            state: Ok(PreviewState::Loading(target)),
        }) = &self.agents.output_preview
        else {
            return false;
        };
        if target.range.owner != *owner {
            return false;
        }
        if self.agent_policy(cx).mode != AgentMode::Ask {
            self.agents.next_preview_version += 1;
            self.agents.output_preview = None;
            return true;
        }
        let input = *input;
        let version = *version;
        let target = target.clone();
        let state = self
            .check_target(&target, cx)
            .and_then(|_| self.load_preview(target, window, cx));
        // Finishing the local read never sends a prompt.
        self.agents.output_preview = Some(OutputPreview {
            input,
            version,
            state,
        });
        true
    }

    fn checked_preview<'a>(
        &self,
        preview: &'a OutputPreview,
        cx: &App,
    ) -> Result<Option<&'a Capture>, &'static str> {
        match preview.state.as_ref().map_err(|error| *error)? {
            PreviewState::Loading(target) => self.check_target(target, cx).map(|_| None),
            PreviewState::Ready(result) => {
                self.check_target(&result.target, cx).map(|_| Some(result))
            }
        }
    }

    pub(super) fn output_preview_ready(&self, input: EntityId, cx: &App) -> bool {
        self.preview_for(input)
            .is_none_or(|preview| matches!(self.checked_preview(preview, cx), Ok(Some(_))))
    }

    pub(super) fn append_output_preview(
        &self,
        input: &Entity<TextareaState>,
        attachments: &mut Vec<Attachment>,
        cx: &App,
    ) -> Result<(), &'static str> {
        if let Some(preview) = self.preview_for(input.entity_id())
            && self.agent_policy(cx).mode == AgentMode::Ask
        {
            let capture = self.checked_preview(preview, cx)?.ok_or(LOADING)?;
            let title = self.result_title(capture);
            attachments.push(Attachment {
                uri: OUTPUT_URI.into(),
                text: format!("{title}\n{}", capture.text),
                title,
                session: Some(capture.target.session.clone()),
            });
        }
        Ok(())
    }

    fn result_title(&self, capture: &Capture) -> String {
        let scope = if capture.partial {
            "Partial output"
        } else {
            "Output"
        };
        format!(
            "{} · {scope} · Revision {}",
            self.agent_cell_label(&capture.target.cell),
            capture.target.revision
        )
    }

    pub(super) fn output_control(&self, input: EntityId, cx: &Context<Self>) -> Div {
        let mut bar = row();
        let Some(preview) = self.preview_for(input) else {
            return bar
                .child(
                    action(
                        "include-output",
                        "Include output…",
                        move |book, window, cx| book.toggle_output_preview(input, window, cx),
                        cx,
                    )
                    .disabled(
                        self.agents.runtime_context.pending_thread_send == Some(self.generation),
                    )
                    .tooltip("Preview up to 4 KiB of text or table output for this message only."),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(Colors::from(cx).muted)
                        .child("Output off"),
                );
        };
        let result = self.checked_preview(preview, cx);
        bar = bar.child(div().flex_1().text_xs().child(match result {
            Ok(Some(result)) => self.result_title(result),
            Ok(None) => LOADING.to_owned(),
            Err(error) => error.to_owned(),
        }));
        if result.is_err() || result.is_ok_and(|capture| capture.is_some_and(|c| c.partial)) {
            bar = bar.child(action(
                "explore-output",
                "Explore",
                |book, _, cx| book.set_agent_policy(AgentMode::Explore, None, cx),
                cx,
            ));
        }
        bar = bar.child(
            action(
                "remove-output",
                "×",
                move |book, _, cx| {
                    book.clear_output_preview(input);
                    cx.notify();
                },
                cx,
            )
            .accessibility_label("Exclude output"),
        );
        stack()
            .child(bar)
            .children(result.ok().flatten().map(|capture| {
                div()
                    .id("output-preview")
                    .max_h(px(76.))
                    .overflow_y_scroll()
                    .text_xs()
                    .font_family(cx.theme().mono_font_family.clone())
                    .child(SelectableText::new("shared-output", capture.text.clone()))
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notebook::tests::state;
    use gpui_kit::{TestAppContext, size};

    #[gpui_kit::test]
    fn offscreen_output_loads_for_review_without_sending_or_expanding(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(900.), px(520.)), |window, cx| {
            let mut book = Notebook::unconnected(None, cx);
            let mut snapshot = state(7, &"train()\n".repeat(160));
            snapshot.cells[0].result_revision = Some(7);
            snapshot.cells[0].output_collapsed = true;
            book.receive(snapshot, window, cx);
            book.select_cell_command_mode("cell", window, cx);
            book.agents.branch_policy = Some(Default::default());
            book
        });
        cx.run_until_parked();
        window
            .update(cx, |book, w, cx| {
                let owner = OutputOwner::Cell {
                    id: "cell".into(),
                    generation: 11,
                };
                let input = prompt("Ask", w, cx);
                let id = input.entity_id();
                book.cell_outputs.insert(
                    "cell".into(),
                    OutputRange {
                        owner: owner.clone(),
                        count: 1,
                    },
                );
                assert!(book.is_output_collapsed("cell"));
                assert!(!book.outputs.contains_key(&owner));
                book.agents.runtime_context.pending_thread_send = Some(book.generation);
                book.toggle_output_preview(id, w, cx);
                assert!(book.agents.output_preview.is_none());
                book.agents.runtime_context.pending_thread_send = None;
                // An offline click requests the result even without rendering an output row.
                book.toggle_output_preview(id, w, cx);
                let mut shared = Vec::new();
                assert_eq!(
                    book.append_output_preview(&input, &mut shared, cx),
                    Err(READ_ERROR)
                );
                assert!(book.outputs.contains_key(&owner));
                book.clear_output_preview(id);

                let start_read = |book: &mut Notebook, w: &Window, cx: &mut Context<Notebook>| {
                    let token = Arc::new(());
                    book.outputs.insert(
                        owner.clone(),
                        LoadedOutput {
                            requested: 1,
                            pending: Some(token.clone()),
                            ..Default::default()
                        },
                    );
                    book.toggle_output_preview(id, w, cx);
                    assert!(!book.output_preview_ready(id, cx));
                    token
                };
                let finish = |book: &mut Notebook,
                              token: &Arc<()>,
                              w: &Window,
                              cx: &mut Context<Notebook>| {
                    book.complete_output(
                        &owner,
                        token,
                        Ok(vec![PresentedOutput::Text("epoch 6".into())]),
                        w,
                        cx,
                    );
                };
                let token = start_read(book, w, cx);
                assert_eq!(
                    book.append_output_preview(&input, &mut shared, cx),
                    Err(LOADING)
                );
                assert!(shared.is_empty());
                finish(book, &token, w, cx);
                assert!(book.output_preview_ready(id, cx));
                assert!(book.is_output_collapsed("cell"));
                assert!(book.agents.pending_draft.is_none());
                book.append_output_preview(&input, &mut shared, cx).unwrap();
                assert!(shared.pop().unwrap().text.ends_with("epoch 6"));
                book.clear_output_preview(id);

                let token = start_read(book, w, cx);
                book.clear_output_preview(id);
                finish(book, &token, w, cx);
                book.append_output_preview(&input, &mut shared, cx).unwrap();
                assert!(shared.is_empty());

                let token = start_read(book, w, cx);
                book.state.as_mut().unwrap().cells[0].revision = 8;
                finish(book, &token, w, cx);
                assert!(!book.output_preview_ready(id, cx));
                assert_eq!(
                    book.append_output_preview(&input, &mut shared, cx),
                    Err(CHANGED)
                );
                assert!(shared.is_empty());
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn ask_shares_a_fresh_preview_only_with_the_approved_prompt(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(940.), px(640.)), |window, cx| {
            let mut book = Notebook::unconnected(None, cx);
            let mut snapshot = state(7, "train()");
            snapshot.cells[0].result_revision = Some(7);
            book.receive(snapshot, window, cx);
            book.select_cell_command_mode("cell", window, cx);
            book.agents.branch_policy = Some(Default::default());
            let owner = OutputOwner::Cell {
                id: "cell".into(),
                generation: 11,
            };
            book.cell_outputs.insert(
                "cell".into(),
                OutputRange {
                    owner: owner.clone(),
                    count: 2,
                },
            );
            book.outputs.entry(owner.clone()).or_default().append(
                vec![
                    PresentedOutput::Stream(StreamChannel::Stdout, "epoch 6\n".into()),
                    PresentedOutput::Text("loss = 0.06883".into()),
                ],
                &owner,
                cx,
            );
            book
        });
        window
            .update(cx, |book, w, cx| {
                let input = prompt("Ask", w, cx);
                let other = prompt("Another conversation", w, cx);
                book.agents.runtime_context.enabled = true;
                let mut shared = Vec::new();
                book.append_output_preview(&input, &mut shared, cx).unwrap();
                assert!(shared.is_empty());
                book.toggle_output_preview(input.entity_id(), w, cx);
                book.append_output_preview(&other, &mut shared, cx).unwrap();
                assert!(shared.is_empty());
                book.append_output_preview(&input, &mut shared, cx).unwrap();
                assert_eq!(shared.len(), 1);
                assert_eq!(
                    shared[0].text,
                    "Cell 1 · Output · Revision 7\nepoch 6\nloss = 0.06883"
                );
                shared.clear();
                let snapshot = book.state.as_mut().unwrap();
                snapshot.cells[0].revision += 1;
                assert_eq!(
                    book.append_output_preview(&input, &mut shared, cx),
                    Err(CHANGED)
                );
                assert!(book.output_target(cx).is_err());
                let snapshot = book.state.as_mut().unwrap();
                snapshot.cells[0].revision = 7;
                snapshot.cells[0].previous_session = true;
                assert!(book.output_target(cx).is_err());
                book.state.as_mut().unwrap().cells[0].previous_session = false;
                book.cell_outputs.get_mut("cell").unwrap().owner = OutputOwner::Cell {
                    id: "cell".into(),
                    generation: 12,
                };
                assert_eq!(
                    book.append_output_preview(&input, &mut shared, cx),
                    Err(CHANGED)
                );
                book.set_agent_policy(AgentMode::Explore, None, cx);
                book.set_agent_policy(AgentMode::Ask, None, cx);
                book.append_output_preview(&input, &mut shared, cx).unwrap();
                assert!(shared.is_empty());
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn notebook_and_range_attachments_include_applied_source_without_paths_or_output(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(900.), px(640.)), |w, cx| {
            let mut book = Notebook::unconnected(None, cx);
            let mut snapshot = state(9, "def train(): pass");
            snapshot.path = Some("/private/fixtures/book.tb".into());
            snapshot.cells[0].outputs.push(turbobook::protocol::Output {
                text: Some("private values".into()),
                ..Default::default()
            });
            for index in 2..=3 {
                let mut cell = snapshot.cells[0].clone();
                cell.id = format!("cell-{index}");
                cell.source = format!("trial_{index} = train()");
                snapshot.cells.push(cell);
            }
            book.branches.attached = Some(turbobook::branches::BranchInfo {
                id: "child".into(),
                name: "Trial".into(),
                parent: Some("root".into()),
                checkpoint: Some("saved".into()),
                inherited: 2,
                path: None,
                session: Some(snapshot.id.clone()),
                available: true,
                last_run: None,
                compute: "Local".into(),
            });
            book.receive(snapshot, w, cx);
            book.select_cell_command_mode("cell-3", w, cx);
            book
        });
        cx.run_until_parked();
        cx.simulate_keystrokes(*window, "up enter d d shift-enter");
        window
            .update(cx, |book, w, cx| {
                assert_eq!(book.active, "cell-2");
                assert!(book.focus.is_focused(w));
                assert!(!book.publishing);
                assert!(book.source_readonly("cell-2"));
                book.apply_cell_text_replacement("cell-2", "overwrite".into(), w, cx);
                assert_eq!(book.collect_live_cells(cx)[1].source, "trial_2 = train()");
                let current = book
                    .source_snapshot(SourceScope::Current, cx)
                    .unwrap()
                    .capture;
                assert_eq!(current.title, "Cell 2 · Source");
                assert!(!current.text.contains("trial_3"));
                book.click_source("cell", w, cx);
                assert_eq!(book.active, "cell");
                assert!(book.focus.is_focused(w));
                let all = book
                    .source_snapshot(SourceScope::Notebook, cx)
                    .unwrap()
                    .capture;
                assert_eq!(all.title, "Cells 1–3 · Source");
                assert_eq!(all.source().unwrap().2, 9);
                assert!(all.text.contains("def train(): pass"));
                assert!(all.text.contains("trial_3 = train()"));
                assert!(!all.text.contains("private"));
                book.move_selection(true, true, w, cx);
                let range = book
                    .source_snapshot(SourceScope::Selected, cx)
                    .unwrap()
                    .capture;
                assert!(range.text.contains("trial_2 = train()"));
                assert!(!range.text.contains("trial_3"));
                let mut attached = Vec::new();
                let selected = || book.source_snapshot(SourceScope::Selected, cx).unwrap();
                assert_eq!(selected().add_to(&mut attached), Ok(true));
                assert_eq!(selected().add_to(&mut attached), Ok(false));
                for i in 1..=5 {
                    book.state.as_mut().unwrap().revision += 1;
                    let selected = book.source_snapshot(SourceScope::Selected, cx).unwrap();
                    assert_eq!(selected.add_to(&mut attached), Ok(true));
                    assert_eq!(attached.len(), i + 1);
                }
                let last = book.source_snapshot(SourceScope::Current, cx).unwrap();
                assert_eq!(last.add_to(&mut attached), Err(SOURCE_LIMIT));
                book.state.as_mut().unwrap().cells[0].source = "a".repeat(MAX_SOURCE_BYTES);
                assert_eq!(
                    book.source_snapshot(SourceScope::Notebook, cx).unwrap_err(),
                    SOURCE_LIMIT
                );
                let cells = &mut book.state.as_mut().unwrap().cells;
                cells.resize(MAX_CELLS + 1, cells[1].clone());
                assert_eq!(
                    book.source_snapshot(SourceScope::Notebook, cx).unwrap_err(),
                    SOURCE_LIMIT
                );
            })
            .unwrap();
    }

    #[test]
    fn output_limit_keeps_complete_unicode_characters() {
        let mut text = "β".repeat(OUTPUT_BYTES / 2 - 1);
        assert!(!append_bounded(&mut text, "🙂private"));
        assert!(text.len() <= OUTPUT_BYTES);
        assert!(text.ends_with('β'));
    }

    #[test]
    fn large_table_stops_at_the_preview_limit() {
        let table = crate::output::Preview::parse(
            &serde_json::json!({
                "total_rows": 2, "total_columns": 1, "truncated_values": 0,
                "columns": [{"name": "name", "dtype": "str"}],
                "rows": [["🙂".repeat(OUTPUT_BYTES)], ["unshared"]]
            })
            .to_string(),
        )
        .unwrap();
        let mut text = String::new();
        assert!(
            table
                .write_csv(0..table.rows.len(), &mut PreviewWriter(&mut text))
                .is_err()
        );
        assert!(text.starts_with("name\n🙂"));
        assert!(text.len() <= OUTPUT_BYTES);
        assert!(!text.contains("unshared"));
    }

    #[gpui_kit::test]
    fn sql_truncated_101_row_preview_is_labeled_partial_while_100_exact_rows_is_complete(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let rows: Vec<serde_json::Value> = (0..100).map(|i| serde_json::json!([i])).collect();
        let exact_100 = crate::output::Preview::parse(
            &serde_json::json!({
                "total_rows": 100,
                "total_columns": 1,
                "truncated_values": 0,
                "row_count_exact": true,
                "has_more": false,
                "columns": [{"name": "id", "dtype": "int"}],
                "rows": rows,
            })
            .to_string(),
        )
        .unwrap();
        let truncated_101 = crate::output::Preview::parse(
            &serde_json::json!({
                "total_rows": 100,
                "total_columns": 1,
                "truncated_values": 0,
                "row_count_exact": false,
                "has_more": true,
                "columns": [{"name": "id", "dtype": "int"}],
                "rows": rows,
            })
            .to_string(),
        )
        .unwrap();
        let has_more_only = crate::output::Preview::parse(
            &serde_json::json!({
                "total_rows": 100,
                "total_columns": 1,
                "truncated_values": 0,
                "has_more": true,
                "columns": [{"name": "id", "dtype": "int"}],
                "rows": rows,
            })
            .to_string(),
        )
        .unwrap();

        let window = cx.open_window(size(px(900.), px(520.)), |window, cx| {
            let mut book = Notebook::unconnected(None, cx);
            let mut snapshot = state(7, "SELECT id FROM t");
            snapshot.cells[0].result_revision = Some(7);
            book.receive(snapshot, window, cx);
            book.select_cell_command_mode("cell", window, cx);
            book.agents.branch_policy = Some(Default::default());
            book
        });
        window
            .update(cx, |book, w, cx| {
                let input = prompt("Ask", w, cx);
                let mut check = |generation: u64, table: crate::output::Preview| -> String {
                    let owner = OutputOwner::Cell {
                        id: "cell".into(),
                        generation,
                    };
                    book.clear_output_preview(input.entity_id());
                    book.cell_outputs.insert(
                        "cell".into(),
                        OutputRange {
                            owner: owner.clone(),
                            count: 1,
                        },
                    );
                    book.outputs.insert(owner.clone(), LoadedOutput::default());
                    book.outputs.get_mut(&owner).unwrap().append(
                        vec![PresentedOutput::Table(Arc::new(table))],
                        &owner,
                        cx,
                    );
                    book.toggle_output_preview(input.entity_id(), w, cx);
                    let mut shared = Vec::new();
                    book.append_output_preview(&input, &mut shared, cx).unwrap();
                    assert_eq!(shared.len(), 1);
                    shared.pop().unwrap().title
                };

                assert_eq!(check(1, exact_100), "Cell 1 · Output · Revision 7");
                assert_eq!(
                    check(2, truncated_101),
                    "Cell 1 · Partial output · Revision 7"
                );
                assert_eq!(
                    check(3, has_more_only),
                    "Cell 1 · Partial output · Revision 7"
                );
            })
            .unwrap();
    }
}
