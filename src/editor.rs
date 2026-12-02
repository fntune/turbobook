use std::ops::Range;

use anyhow::{Result, anyhow};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use modalkit::{
    actions::{
        Action, CommandBarAction, EditAction, Editable, EditorAction, InsertTextAction, Jumpable,
        PromptAction, Searchable,
    },
    editing::{
        application::EmptyInfo,
        buffer::{CursorGroupId, EditBuffer},
        context::{EditContext, EditContextBuilder, Resolve},
        cursor::{Cursor, CursorGroup, CursorState},
        key::KeyManager,
        store::Store,
    },
    env::vim::keybindings::default_vim_keys,
    key::TerminalKey,
    keybindings::BindingMachine,
    prelude::*,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    Normal,
    Insert,
    Visual,
    Other,
}

type Buffer = (EditBuffer<EmptyInfo>, CursorGroupId);
type Bindings = KeyManager<TerminalKey, Action<EmptyInfo>, RepeatType>;

struct Prompt {
    label: String,
    kind: CommandType,
    next: Action<EmptyInfo>,
    buffer: Buffer,
}

pub struct Editor {
    buffer: Buffer,
    bindings: Bindings,
    store: Store<EmptyInfo>,
    view: ViewportContext<Cursor>,
    prompt: Option<Prompt>,
    cursor: usize,
    selection: Option<Range<usize>>,
}

impl Editor {
    pub fn new(source: &str, insert: bool) -> Self {
        let mut editor = Self {
            buffer: new_buffer("cell", source),
            bindings: KeyManager::new(default_vim_keys()),
            store: Store::default(),
            view: ViewportContext {
                dimensions: (80, 8),
                ..Default::default()
            },
            prompt: None,
            cursor: 0,
            selection: None,
        };
        editor.position(0, insert);
        editor
    }

    pub fn source(&self) -> String {
        buffer_source(&self.buffer.0)
    }

    pub fn prompt(&self) -> Option<(&str, String)> {
        self.prompt
            .as_ref()
            .map(|prompt| (prompt.label.as_str(), buffer_source(&prompt.buffer.0)))
    }

    pub fn mode(&self) -> Mode {
        if self.prompt.is_some() {
            return Mode::Other;
        }
        match self.bindings.show_mode().as_deref() {
            Some(mode) if mode.starts_with("-- INSERT") || mode.starts_with("-- REPLACE") => {
                Mode::Insert
            }
            Some(mode) if mode.starts_with("-- VISUAL") || mode.starts_with("-- SELECT") => {
                Mode::Visual
            }
            _ => Mode::Normal,
        }
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn selection(&self) -> Option<Range<usize>> {
        self.selection.clone()
    }

    pub fn set_viewport(&mut self, width: usize, height: usize) {
        self.view.dimensions = (width.max(1), height.max(1));
    }

    pub fn position(&mut self, byte_offset: usize, insert: bool) {
        // These two bindings only change mode and cursor placement.
        if self.mode() != Mode::Normal {
            let _ = self.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        }
        if insert {
            let _ = self.key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
        }
        let source = self.source();
        set_position(&mut self.buffer, &source, byte_offset);
        self.refresh_cursor();
    }

    pub fn sync(&mut self, source: &str, byte_offset: usize, insert: bool) {
        let previous = self.source();
        if previous != source {
            let (old, new) = changed_ranges(&previous, source);
            self.replace(old, &source[new]);
        }
        if self.cursor != byte_offset || (insert && self.mode() != Mode::Insert) {
            self.position(byte_offset, insert);
        }
    }

    pub fn replace(&mut self, range: Range<usize>, text: &str) {
        let mut source = self.source();
        let start = source.floor_char_boundary(range.start.min(source.len()));
        let end = source
            .floor_char_boundary(range.end.min(source.len()))
            .max(start);
        self.position(start, true);
        if end > start {
            let last = previous_char(&source, end);
            let leader = self
                .buffer
                .0
                .get()
                .offset_to_cursor(source[..start].chars().count().into());
            let anchor = self
                .buffer
                .0
                .get()
                .offset_to_cursor(source[..last].chars().count().into());
            self.buffer.0.set_group(
                self.buffer.1,
                CursorGroup::new(
                    CursorState::Selection(leader, anchor, TargetShape::CharWise),
                    Vec::new(),
                ),
            );
            let delete = EditAction::Delete(Register::Blackhole.into(), Specifier::Contextual);
            let command = EditorAction::Edit(delete.into(), EditTarget::Selection);
            let context = EditContextBuilder::default().last_column(true).build();
            if self
                .buffer
                .0
                .editor_command(
                    &command,
                    &(self.buffer.1, &self.view, &context),
                    &mut self.store,
                )
                .is_err()
            {
                source.replace_range(start..end, text);
                self.buffer.0.set_text(format!("{source}\n"));
                self.position(start + text.len(), true);
                return;
            }
        }
        if self.insert_text(text).is_err() {
            source.replace_range(start..end, text);
            self.buffer.0.set_text(format!("{source}\n"));
        }
        self.position(start + text.len(), true);
    }

    pub fn insert_text(&mut self, text: &str) -> Result<()> {
        if text.is_empty() {
            self.refresh_cursor();
            return Ok(());
        }
        if self.prompt.is_none() && self.mode() != Mode::Insert {
            self.position(self.cursor, true);
        }
        let buffer = match self.prompt.as_mut() {
            Some(prompt) => &mut prompt.buffer,
            None => &mut self.buffer,
        };
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let action = InsertTextAction::Transcribe(normalized, MoveDir1D::Previous, Count::Exact(1));
        let context = EditContextBuilder::default()
            .insert_style(Some(InsertStyle::Insert))
            .build();
        buffer
            .0
            .editor_command(
                &EditorAction::InsertText(action),
                &(buffer.1, &self.view, &context),
                &mut self.store,
            )
            .map_err(|error| anyhow!(error.to_string()))?;
        self.refresh_cursor();
        Ok(())
    }

    pub fn key(&mut self, event: KeyEvent) -> Result<()> {
        let event = if self.prompt.is_some() && event.modifiers == KeyModifiers::CONTROL {
            match event.code {
                KeyCode::Char('c') => KeyCode::Esc.into(),
                KeyCode::Char('j') | KeyCode::Enter => KeyCode::Enter.into(),
                _ => event,
            }
        } else {
            event
        };
        self.bindings.input_key(event.into());
        while let Some((action, context)) = self.bindings.pop() {
            self.apply(action, &context)?;
        }
        self.refresh_cursor();
        Ok(())
    }

    fn apply(&mut self, action: Action<EmptyInfo>, ctx: &EditContext) -> Result<()> {
        let buffer = match self.prompt.as_mut() {
            Some(prompt) => &mut prompt.buffer,
            None => &mut self.buffer,
        };
        let editor_context = &(buffer.1, &self.view, ctx);
        match action {
            Action::Editor(action) => {
                buffer
                    .0
                    .editor_command(&action, editor_context, &mut self.store)
                    .map_err(|error| anyhow!(error.to_string()))?;
            }
            Action::Jump(list, direction, count) => {
                buffer
                    .0
                    .jump(list, direction, ctx.resolve(&count), editor_context)
                    .map_err(|error| anyhow!(error.to_string()))?;
            }
            Action::Macro(action) => {
                self.bindings
                    .macro_command(&action, ctx, &mut self.store)
                    .map_err(|error| anyhow!(error.to_string()))?;
            }
            Action::Repeat(kind) => self.bindings.repeat(kind, Some(ctx.clone())),
            Action::Search(direction, count) => {
                self.buffer
                    .0
                    .search(
                        direction,
                        count,
                        &(self.buffer.1, &self.view, ctx),
                        &mut self.store,
                    )
                    .map_err(|error| anyhow!(error.to_string()))?;
            }
            Action::CommandBar(CommandBarAction::Focus(label, kind, next)) => {
                self.prompt = Some(Prompt {
                    label,
                    kind,
                    next: *next,
                    buffer: new_buffer("search", ""),
                });
            }
            Action::Prompt(PromptAction::Submit) => {
                if let Some(prompt) = self.prompt.take() {
                    self.store
                        .registers
                        .set_last_command(prompt.kind, buffer_source(&prompt.buffer.0));
                    self.apply(prompt.next, ctx)?;
                }
            }
            Action::Prompt(PromptAction::Abort(_))
            | Action::CommandBar(CommandBarAction::Unfocus) => {
                self.prompt = None;
            }
            _ => {}
        }
        Ok(())
    }

    fn refresh_cursor(&mut self) {
        let source = self.source();
        let (buffer, group) = &mut self.buffer;
        let cursor = buffer.get_leader(*group);
        self.cursor = byte_offset(&source, buffer.get().cursor_to_offset(&cursor).into());
        self.selection = buffer
            .get_leader_selection(*group)
            .map(|(left, right, shape)| {
                let (left, right) = if left <= right {
                    (left, right)
                } else {
                    (right, left)
                };
                let start = byte_offset(&source, buffer.get().cursor_to_offset(&left).into());
                let end = byte_offset(
                    &source,
                    usize::from(buffer.get().cursor_to_offset(&right)).saturating_add(1),
                );
                match shape {
                    TargetShape::LineWise => {
                        let start = source[..start].rfind('\n').map_or(0, |offset| offset + 1);
                        let end = if source[..end].ends_with('\n') {
                            end
                        } else {
                            source[end..]
                                .find('\n')
                                .map_or(source.len(), |offset| offset + end + 1)
                        };
                        start..end
                    }
                    _ => start..end,
                }
            });
    }
}

fn new_buffer(id: &str, source: &str) -> Buffer {
    // ModalKit reserves a final newline. Add one even when the user's source has one.
    let mut buffer = EditBuffer::from_str(id.to_owned(), &format!("{source}\n"));
    let group = buffer.create_group();
    (buffer, group)
}

fn buffer_source(buffer: &EditBuffer<EmptyInfo>) -> String {
    let mut source = buffer.get_text();
    if source.ends_with('\n') {
        source.pop();
    }
    source
}

fn set_position((buffer, group): &mut Buffer, source: &str, offset: usize) {
    let offset = source.floor_char_boundary(offset.min(source.len()));
    let cursor = buffer
        .get()
        .offset_to_cursor(source[..offset].chars().count().into());
    buffer.set_group(
        *group,
        CursorGroup::new(CursorState::Location(cursor), Vec::new()),
    );
}

fn byte_offset(source: &str, chars: usize) -> usize {
    source
        .char_indices()
        .nth(chars)
        .map_or(source.len(), |(offset, _)| offset)
}

fn previous_char(source: &str, end: usize) -> usize {
    source[..end]
        .char_indices()
        .next_back()
        .map_or(end, |(offset, _)| offset)
}

fn changed_ranges(previous: &str, next: &str) -> (Range<usize>, Range<usize>) {
    let prefix = previous
        .chars()
        .zip(next.chars())
        .take_while(|(a, b)| a == b)
        .map(|(character, _)| character.len_utf8())
        .sum();
    let suffix: usize = previous[prefix..]
        .chars()
        .rev()
        .zip(next[prefix..].chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(character, _)| character.len_utf8())
        .sum();
    (prefix..previous.len() - suffix, prefix..next.len() - suffix)
}

pub fn merge_sources(base: &str, draft: &str, published: &str) -> Result<String, String> {
    let conflict = match diffy::merge(base, draft, published) {
        Ok(merged) => return Ok(merged),
        Err(conflict) => conflict,
    };
    // Diffy's merge combines adjacent changes into one hunk. Position-based merging is
    // safe when both diffs replace lines in place without adding or removing lines.
    let mut options = diffy::DiffOptions::new();
    options.set_context_len(0);
    if [draft, published].iter().any(|source| {
        options
            .create_patch(base, source)
            .hunks()
            .iter()
            .any(|hunk| hunk.old_range().len() != hunk.new_range().len())
    }) {
        return Err(conflict);
    }

    let mut merged = String::new();
    for ((base_line, draft_line), published_line) in base
        .split_inclusive('\n')
        .zip(draft.split_inclusive('\n'))
        .zip(published.split_inclusive('\n'))
    {
        if draft_line == base_line {
            merged.push_str(published_line);
        } else if published_line == base_line || draft_line == published_line {
            merged.push_str(draft_line);
        } else {
            return Err(conflict);
        }
    }
    Ok(merged)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(editor: &mut Editor, keys: &str) {
        for key in keys.chars() {
            let code = if key == '\n' {
                KeyCode::Enter
            } else {
                KeyCode::Char(key)
            };
            editor.key(KeyEvent::new(code, KeyModifiers::NONE)).unwrap();
        }
    }

    #[test]
    fn composes_counted_actions_and_tracks_selection() {
        let mut editor = Editor::new("one two three", false);
        press(&mut editor, "d2w");
        assert_eq!(editor.source(), "three");
        press(&mut editor, "vll");
        assert_eq!(editor.mode(), Mode::Visual);
        assert_eq!(editor.selection(), Some(0..3));
        press(&mut editor, "d");
        assert_eq!(editor.source(), "ee");
    }

    #[test]
    fn native_input_preserves_unicode_and_trailing_lines() {
        let mut editor = Editor::new("a\n", true);
        editor.position(1, true);
        editor.insert_text("🙂\né").unwrap();
        assert_eq!(editor.source(), "a🙂\né\n");
        editor.replace(1..5, "漢");
        assert_eq!(editor.source(), "a漢\né\n");
        editor.sync("a漢🙂\né\n", 8, true);
        assert_eq!(editor.source(), "a漢🙂\né\n");
        assert_eq!(editor.cursor(), 8);
    }

    #[test]
    fn runs_search_from_the_shared_prompt() {
        let mut editor = Editor::new("first second third", false);
        press(&mut editor, "/second\n");
        assert_eq!(editor.cursor(), 6);
    }

    #[test]
    fn merges_independent_lines_and_retains_conflicts() {
        assert_eq!(
            merge_sources("a\nb\n", "A\nb\n", "a\nB\n").unwrap(),
            "A\nB\n"
        );
        assert!(merge_sources("a\n", "A\n", "B\n").is_err());
    }
}
