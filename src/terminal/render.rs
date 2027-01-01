use std::{
    collections::HashMap,
    io::{Stdout, Write, stdout},
    path::Path,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::Result;
use crossterm::{
    cursor::{MoveTo, Show},
    event::{
        DisableBracketedPaste, EnableBracketedPaste, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute, queue,
    terminal::{
        Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
        enable_raw_mode,
    },
};
use ratatui::{
    Terminal, TerminalOptions, Viewport,
    backend::CrosstermBackend,
    layout::{Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use turbobook::{
    editor::{Editor, Mode},
    protocol::{Actor, ActorKind, CellKind, CellState, Output, PauseReason},
};

use super::{Focus, Notebook, SPINNER_FRAMES, ViewMode, highlight, output, palette};

type Screen = Terminal<CrosstermBackend<Stdout>>;

pub(super) fn color_enabled() -> bool {
    static COLOR: OnceLock<bool> = OnceLock::new();
    *COLOR.get_or_init(|| std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty()))
}

pub(super) fn style_emphasis() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}

pub(super) fn style_muted() -> Style {
    if color_enabled() {
        Style::new().fg(Color::DarkGray)
    } else {
        Style::new().add_modifier(Modifier::DIM)
    }
}

pub(super) fn style_action() -> Style {
    if color_enabled() {
        Style::new().fg(Color::Cyan)
    } else {
        Style::new().add_modifier(Modifier::BOLD)
    }
}

pub(super) fn style_warning() -> Style {
    if color_enabled() {
        Style::new().fg(Color::Yellow)
    } else {
        Style::new().add_modifier(Modifier::BOLD)
    }
}

pub(super) fn style_error() -> Style {
    if color_enabled() {
        Style::new().fg(Color::Red)
    } else {
        Style::new().add_modifier(Modifier::BOLD)
    }
}

pub(super) fn style_green() -> Style {
    if color_enabled() {
        Style::new().fg(Color::Green)
    } else {
        Style::default()
    }
}

pub(super) fn style_markdown_header() -> Style {
    if color_enabled() {
        Style::new().fg(Color::Green).add_modifier(Modifier::BOLD)
    } else {
        Style::new().add_modifier(Modifier::BOLD)
    }
}

pub(super) fn style_code_header() -> Style {
    if color_enabled() {
        Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
    } else {
        Style::new().add_modifier(Modifier::BOLD)
    }
}

pub(super) fn style_out_label() -> Style {
    if color_enabled() {
        Style::new().fg(Color::DarkGray)
    } else {
        Style::new().add_modifier(Modifier::DIM)
    }
}

static IN_ALT_SCREEN: AtomicBool = AtomicBool::new(false);

pub(super) struct TerminalGuard;

impl TerminalGuard {
    pub(super) fn enter() -> Result<Self> {
        enable_raw_mode()?;
        let guard = Self;
        execute!(
            stdout(),
            EnableBracketedPaste,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if IN_ALT_SCREEN.swap(false, Ordering::SeqCst) {
            let _ = execute!(stdout(), LeaveAlternateScreen);
        }
        let _ = execute!(
            stdout(),
            PopKeyboardEnhancementFlags,
            DisableBracketedPaste,
            Show
        );
        let _ = disable_raw_mode();
    }
}

pub(super) struct InlineScreen {
    terminal: Screen,
    height: u16,
    fullscreen: bool,
}

impl InlineScreen {
    pub(super) fn new(height: u16) -> Result<Self> {
        let (_, term_h) = crossterm::terminal::size().unwrap_or((80, 24));
        let height = height.clamp(1, term_h.max(1));
        let terminal = Terminal::with_options(
            CrosstermBackend::new(stdout()),
            TerminalOptions {
                viewport: Viewport::Inline(height),
            },
        )?;
        Ok(Self {
            terminal,
            height,
            fullscreen: false,
        })
    }

    pub(super) fn size(&self) -> (u16, u16) {
        crossterm::terminal::size().unwrap_or_else(|_| {
            self.terminal
                .size()
                .map(|s| (s.width, s.height))
                .unwrap_or((80, 24))
        })
    }

    pub(super) fn on_resize(&mut self) -> Result<()> {
        self.terminal.autoresize()?;
        Ok(())
    }

    pub(super) fn enter_overview(&mut self) -> Result<()> {
        if self.fullscreen {
            return Ok(());
        }
        self.clear_inline_area();
        execute!(
            stdout(),
            EnterAlternateScreen,
            Clear(ClearType::All),
            MoveTo(0, 0)
        )?;
        IN_ALT_SCREEN.store(true, Ordering::SeqCst);
        self.terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
        self.fullscreen = true;
        Ok(())
    }

    pub(super) fn leave_overview(&mut self, desired_height: u16) -> Result<()> {
        if !self.fullscreen {
            return Ok(());
        }
        execute!(stdout(), LeaveAlternateScreen, Show)?;
        IN_ALT_SCREEN.store(false, Ordering::SeqCst);
        let (_, term_h) = self.size();
        let target = desired_height.clamp(1, term_h.max(1));
        self.terminal = Terminal::with_options(
            CrosstermBackend::new(stdout()),
            TerminalOptions {
                viewport: Viewport::Inline(target),
            },
        )?;
        self.height = target;
        self.fullscreen = false;
        Ok(())
    }

    pub(super) fn clear_inline_area(&mut self) {
        let area = self.terminal.get_frame().area();
        let (_, term_h) = self.size();
        let end = area.y.saturating_add(area.height).min(term_h);
        let mut out = stdout();
        for row in area.y..end {
            let _ = queue!(out, MoveTo(0, row), Clear(ClearType::CurrentLine));
        }
        let _ = queue!(out, MoveTo(area.x, area.y));
        let _ = out.flush();
    }

    pub(super) fn ensure_height(&mut self, desired: u16) -> Result<()> {
        if self.fullscreen {
            self.terminal.autoresize()?;
            return Ok(());
        }
        let (_, term_h) = self.size();
        let target = desired.clamp(1, term_h.max(1));
        if target == self.height {
            return Ok(());
        }
        let y = self
            .terminal
            .get_frame()
            .area()
            .y
            .min(term_h.saturating_sub(1));
        let end = y.saturating_add(self.height).min(term_h);
        // Clear line-by-line rather than ED 0 (`\x1b[J`) from (0,0), which causes
        // tmux and some terminal emulators to push the old chrome into scrollback.
        let mut out = stdout();
        for row in y..end {
            queue!(out, MoveTo(0, row), Clear(ClearType::CurrentLine))?;
        }
        queue!(out, MoveTo(0, y))?;
        out.flush()?;
        self.terminal = Terminal::with_options(
            CrosstermBackend::new(stdout()),
            TerminalOptions {
                viewport: Viewport::Inline(target),
            },
        )?;
        self.height = target;
        Ok(())
    }

    pub(super) fn insert_before(&mut self, lines: Vec<Line<'static>>) -> Result<()> {
        if lines.is_empty() || self.fullscreen {
            return Ok(());
        }
        self.terminal.autoresize()?;
        let width = self.terminal.size()?.width.max(1) as usize;
        let mut wrapped = Vec::new();
        for line in lines {
            let mut output = Vec::new();
            let mut column = 0;
            for span in line.spans {
                let style = line.style.patch(span.style);
                let mut text = String::new();
                for character in span.content.chars() {
                    let cells = character.width().unwrap_or(0);
                    if column > 0 && column + cells > width {
                        output.push(Span::styled(std::mem::take(&mut text), style));
                        wrapped.push(Line::from(std::mem::take(&mut output)));
                        column = 0;
                    }
                    text.push(character);
                    column += cells;
                }
                output.push(Span::styled(text, style));
            }
            wrapped.push(Line::from(output));
        }
        for batch in wrapped.chunks(256) {
            self.terminal.insert_before(batch.len() as u16, |buffer| {
                Paragraph::new(batch.to_vec()).render(buffer.area, buffer);
            })?;
        }
        Ok(())
    }

    pub(super) fn cleanup(&mut self) {
        if self.fullscreen {
            let _ = execute!(stdout(), LeaveAlternateScreen, Show);
            IN_ALT_SCREEN.store(false, Ordering::SeqCst);
            self.fullscreen = false;
            return;
        }
        let area = self.terminal.get_frame().area();
        let (_, term_h) = self.size();
        let end = area.y.saturating_add(area.height).min(term_h);
        let mut out = stdout();
        for row in area.y..end {
            let _ = queue!(out, MoveTo(0, row), Clear(ClearType::CurrentLine));
        }
        let _ = queue!(out, MoveTo(area.x, area.y), Show);
        let _ = out.flush();
    }
}

pub(super) fn format_stdin_prompt(prompt: &str, input: &str, password: bool) -> (String, String) {
    let label = if prompt.is_empty() {
        if password {
            "Password: ".to_owned()
        } else {
            "Input: ".to_owned()
        }
    } else {
        let cleaned = visible_text(prompt).replace('\n', " ");
        if cleaned.ends_with(char::is_whitespace) {
            cleaned
        } else {
            format!("{cleaned} ")
        }
    };
    let displayed = if password {
        "•".repeat(input.chars().count())
    } else {
        visible_text(input)
    };
    (label, displayed)
}

pub(super) fn source_choice(
    first: &str,
    original: &str,
    second: &str,
    updated: &str,
) -> Vec<Line<'static>> {
    let mut lines = vec![Line::styled(first.to_owned(), style_emphasis())];
    lines.extend(text_lines(original, style_muted()));
    lines.push(Line::styled(second.to_owned(), style_emphasis()));
    lines.extend(highlight::highlight_python_lines(updated, color_enabled()));
    lines
}

pub(super) fn cell_numbers(cells: &[CellState]) -> HashMap<&str, usize> {
    cells
        .iter()
        .enumerate()
        .map(|(index, cell)| (cell.id.as_str(), index + 1))
        .collect()
}

pub(super) fn run_label(
    cell: Option<&str>,
    actor: &Actor,
    numbers: &HashMap<&str, usize>,
    own_id: &str,
) -> String {
    let target = cell.map_or_else(
        || "Scratch".into(),
        |id| {
            numbers
                .get(id)
                .map_or_else(|| "Deleted cell".into(), |index| format!("Cell {index}"))
        },
    );
    format!("{target} · {}", visible_text(actor_label(actor, own_id)))
}

pub(super) fn actor_label<'a>(actor: &'a Actor, own_id: &str) -> &'a str {
    if actor.id == own_id {
        return "You";
    }
    match actor.kind {
        ActorKind::Mac => "Mac app",
        ActorKind::Terminal => "Terminal",
        ActorKind::Editor => "Another editor",
        ActorKind::Cli => match actor.id.as_str() {
            "vscode" => "VS Code",
            "zed" => "Zed",
            "cli" => "CLI",
            id if id.starts_with("agent:") => "Agent",
            id if uuid::Uuid::try_parse(id).is_ok() => "CLI",
            name => name,
        },
    }
}

pub(super) fn pause_label(reason: PauseReason) -> &'static str {
    match reason {
        PauseReason::RunFailed => "Run failed",
        PauseReason::SourceChanged => "Cell changed",
        PauseReason::WorkerLost => "Python process ended",
    }
}

pub(super) fn python_label(path: &Path) -> String {
    if path.as_os_str().is_empty() {
        return "no python".into();
    }
    if let Some(parent) = path.parent()
        && parent.file_name().is_some_and(|name| name == "bin")
        && let Some(env_name) = parent.parent().and_then(Path::file_name)
    {
        let text = env_name.to_string_lossy();
        if text.contains("venv")
            || text.starts_with('.')
            || parent
                .parent()
                .is_some_and(|dir| dir.join("pyvenv.cfg").is_file())
        {
            return format!("py · {text}");
        }
    }
    path.file_name().map_or_else(
        || "python".into(),
        |name| name.to_string_lossy().into_owned(),
    )
}

pub(crate) fn visible_text(text: &str) -> String {
    use std::fmt::Write;
    let mut output = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\r' => {}
            '\t' => output.push_str("    "),
            '\n' => output.push(character),
            character if character.is_control() => {
                let _ = write!(output, "\\u{{{:x}}}", character as u32);
            }
            character => output.push(character),
        }
    }
    output
}

pub(super) fn text_lines(text: &str, style: Style) -> Vec<Line<'static>> {
    visible_text(text)
        .split_terminator('\n')
        .map(|line| Line::styled(line.to_owned(), style))
        .collect()
}

pub(super) fn stream_style(name: Option<&str>) -> Style {
    if name == Some("stderr") {
        style_error()
    } else {
        Style::default()
    }
}

pub(super) fn stream_lines(name: Option<&str>, text: &str, colored: bool) -> Vec<Line<'static>> {
    let base = stream_style(name);
    let mut style = base;
    output::styled_lines_colored(text, base, &mut style, colored)
}

pub(super) fn output_lines(
    output: &Output,
    out_label: Option<&str>,
    colored: bool,
) -> Vec<Line<'static>> {
    if output.kind == "error" || !output.traceback.is_empty() {
        return output::traceback_lines(
            &output.traceback,
            output.ename.as_deref(),
            output.evalue.as_deref(),
            colored,
        );
    }
    let mut lines = Vec::new();
    let text = output
        .text
        .as_deref()
        .or_else(|| output.data.get("text/plain").map(String::as_str));
    if output.kind == "execute_result"
        && let Some(label) = out_label
        && (text.is_some() || output.data.contains_key("image/png"))
    {
        lines.push(Line::styled(label.to_owned(), style_out_label()));
    }
    if let Some(text) = text {
        lines.extend(stream_lines(
            output.name.as_deref().or(Some(&output.kind)),
            text,
            colored,
        ));
    }
    if output.data.contains_key("image/png") {
        lines.push(Line::styled(
            "PNG image · inspect in the Mac app or export from the CLI",
            style_muted(),
        ));
    }
    lines
}

pub(super) fn rail_style(notebook: &Notebook) -> Style {
    if !color_enabled() {
        return Style::new().add_modifier(Modifier::DIM);
    }
    if notebook.conflict.is_some() || notebook.state.pause.is_some() {
        return Style::new().fg(Color::Yellow);
    }
    if matches!(notebook.focus, Focus::Palette { .. } | Focus::Stdin { .. }) {
        return Style::new().fg(Color::Cyan);
    }
    if notebook.active_kind() == CellKind::Markdown {
        return Style::new().fg(Color::Green);
    }
    match (&notebook.focus, notebook.editor.mode()) {
        (Focus::Cells { .. }, _) => Style::new().fg(Color::Blue),
        (_, Mode::Visual) => Style::new().fg(Color::Magenta),
        (_, Mode::Insert) => Style::new().fg(Color::Cyan),
        _ => Style::new().fg(Color::Blue),
    }
}

pub(super) fn editor_lines(
    editor: &Editor,
    kind: CellKind,
    width: u16,
    colored: bool,
) -> (Vec<Line<'static>>, usize, usize) {
    let source = editor.source();
    let selection = editor.selection();
    let highlights = match kind {
        CellKind::Code | CellKind::Sql => highlight::highlight_python_spans(&source, colored),
        CellKind::Markdown => highlight::highlight_markdown_spans(&source, colored),
    };
    let width = usize::from(width.max(1));
    let mut lines = Vec::new();
    let mut spans = Vec::<Span<'static>>::new();
    let (mut column, mut row) = (0, 0);
    let mut cursor = (0, 0);
    let mut span_idx = 0usize;

    for (offset, character) in source
        .char_indices()
        .chain(std::iter::once((source.len(), '\n')))
    {
        while span_idx < highlights.len() && highlights[span_idx].0.end <= offset {
            span_idx += 1;
        }
        let base_style = highlights
            .get(span_idx)
            .filter(|(range, _)| range.contains(&offset))
            .map_or(Style::default(), |(_, style)| *style);

        let display = visible_text(&character.to_string());
        let cells = display.width();
        if character != '\n' && column > 0 && column + cells > width {
            lines.push(Line::from(std::mem::take(&mut spans)));
            column = 0;
            row += 1;
        }
        if editor.cursor() == offset {
            cursor = (column.min(width - 1), row);
        }
        if character == '\n' {
            lines.push(Line::from(std::mem::take(&mut spans)));
            column = 0;
            row += 1;
        } else {
            let selected = selection
                .as_ref()
                .is_some_and(|range| range.contains(&offset));
            let style = if selected {
                base_style.add_modifier(Modifier::REVERSED)
            } else {
                base_style
            };
            if let Some(last) = spans.last_mut().filter(|last| last.style == style) {
                last.content.to_mut().push_str(&display);
            } else {
                spans.push(Span::styled(display, style));
            }
            column += cells;
        }
    }
    (lines, cursor.0, cursor.1)
}

pub(super) fn desired_viewport_height(notebook: &Notebook, term_w: u16, term_h: u16) -> u16 {
    let max_body = (usize::from(term_h) / 2)
        .clamp(3, 12)
        .min(usize::from(term_h).saturating_sub(2).max(1));
    let content_w = term_w.saturating_sub(2).max(1);
    let body_rows = match &notebook.focus {
        Focus::Palette { query, .. } => {
            let matches = palette::filter_commands(query).len();
            let list_rows = matches.clamp(1, palette::MAX_VISIBLE_ROWS);
            (1 + list_rows).min(usize::from(term_h).saturating_sub(2).max(1))
        }
        Focus::Recent { paths, .. } => paths.len().clamp(1, 6.min(max_body)),
        Focus::Recovery | Focus::Stdin { .. } => 1,
        Focus::Cells { id, .. } => {
            let (lines, _, _) =
                editor_lines(&notebook.editor, notebook.active_kind(), content_w, false);
            let has_preview = id
                .as_ref()
                .is_some_and(|cid| notebook.cell_previews.contains_key(cid));
            let rows = lines.len().clamp(1, max_body.min(6)) + usize::from(has_preview);
            rows.clamp(1, max_body)
        }
        Focus::Input | Focus::Command(..) => {
            let (lines, _, _) =
                editor_lines(&notebook.editor, notebook.active_kind(), content_w, false);
            lines.len().clamp(1, max_body)
        }
    };
    let total = 1 + body_rows + 1;
    (total as u16).clamp(1, term_h.max(1))
}

pub(super) struct OverviewLayout {
    pub(super) lines: Vec<Line<'static>>,
    pub(super) focus_range: (usize, usize),
    pub(super) cursor: Option<(usize, usize)>,
}

pub(super) struct OverviewParams<'a> {
    pub(super) cells: &'a [CellState],
    pub(super) cell_previews: &'a HashMap<String, (bool, String)>,
    pub(super) selected_id: Option<&'a str>,
    pub(super) editing_target_id: Option<&'a str>,
    pub(super) editing_new_at: Option<usize>,
    pub(super) editor: &'a Editor,
    pub(super) active_kind: CellKind,
    pub(super) default_sql_connection: &'a str,
    pub(super) width: u16,
    pub(super) colored: bool,
}

pub(super) fn build_overview_lines(params: &OverviewParams<'_>) -> OverviewLayout {
    let OverviewParams {
        cells,
        cell_previews,
        selected_id,
        editing_target_id,
        editing_new_at,
        editor,
        active_kind,
        default_sql_connection,
        width,
        colored,
    } = *params;
    let content_w = width.saturating_sub(4).max(1);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut focus_range = (0usize, 1usize);
    let mut cursor: Option<(usize, usize)> = None;

    let render_new_editor = |lines: &mut Vec<Line<'static>>,
                             focus_range: &mut (usize, usize),
                             cursor: &mut Option<(usize, usize)>| {
        let start = lines.len();
        let kind_label = match active_kind {
            CellKind::Code => "New Code cell".to_owned(),
            CellKind::Markdown => "New Markdown cell".to_owned(),
            CellKind::Sql => format!("New SQL cell (@{})", visible_text(default_sql_connection)),
        };
        lines.push(Line::from(vec![
            Span::styled("› ", style_action().add_modifier(Modifier::BOLD)),
            Span::styled(kind_label, style_code_header()),
        ]));
        let (raw_lines, cx, cy) = editor_lines(editor, active_kind, content_w, colored);
        let editor_start = lines.len();
        let rail = if colored {
            Style::new().fg(Color::Cyan)
        } else {
            Style::new().add_modifier(Modifier::BOLD)
        };
        if editor.source().is_empty() && editor.mode() == Mode::Insert && editor.prompt().is_none()
        {
            let placeholder = match active_kind {
                CellKind::Code => "Write Python… (/ for commands)",
                CellKind::Markdown => "Write Markdown… (Ctrl+Enter to render)",
                CellKind::Sql => "Write SQL… (/ for commands)",
            };
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled("┃ ", rail),
                Span::styled(placeholder, style_muted()),
            ]));
        } else {
            for line in raw_lines {
                let mut spans = Vec::with_capacity(line.spans.len() + 2);
                spans.push(Span::raw("  "));
                spans.push(Span::styled("┃ ", rail));
                spans.extend(line.spans);
                lines.push(Line::from(spans));
            }
        }
        *cursor = Some((4 + cx, editor_start + cy));
        lines.push(Line::raw(""));
        *focus_range = (start, lines.len());
    };

    if cells.is_empty() && editing_new_at.is_none() {
        lines.push(Line::styled(
            "  No cells yet — press i to write a cell, or Ctrl+G for REPL",
            style_muted(),
        ));
        return OverviewLayout {
            lines,
            focus_range: (0, 1),
            cursor: None,
        };
    }

    let mut inserted_new = false;
    for (idx, cell) in cells.iter().enumerate() {
        if let Some(pos) = editing_new_at
            && pos == idx
            && !inserted_new
        {
            render_new_editor(&mut lines, &mut focus_range, &mut cursor);
            inserted_new = true;
        }

        let start = lines.len();
        let is_editing = editing_target_id == Some(cell.id.as_str());
        let is_selected = is_editing || selected_id == Some(cell.id.as_str());
        let marker = if is_selected { "› " } else { "  " };
        let marker_style = if is_selected {
            style_action().add_modifier(Modifier::BOLD)
        } else {
            style_muted()
        };
        let (badge, badge_style) = match cell.kind {
            CellKind::Code => (format!("In [{}]", idx + 1), style_code_header()),
            CellKind::Markdown => (format!("Md [{}]", idx + 1), style_markdown_header()),
            CellKind::Sql => {
                let conn = visible_text(
                    cell.sql_connection
                        .as_deref()
                        .filter(|c| !c.is_empty())
                        .unwrap_or("local"),
                );
                let into_part = cell
                    .sql_into
                    .as_deref()
                    .filter(|v| !v.is_empty())
                    .map(|v| format!(" → {}", visible_text(v)))
                    .unwrap_or_default();
                (
                    format!("SQL [{}] @{conn}{into_part}", idx + 1),
                    style_code_header(),
                )
            }
        };
        let mut header = vec![
            Span::styled(marker, marker_style),
            Span::styled(badge, badge_style),
        ];
        if cell.previous_session {
            header.push(Span::styled(" · saved", style_muted()));
        }
        if let Some(ms) = cell.exec_ms {
            header.push(Span::styled(
                format!(" · {}", output::format_duration(ms)),
                style_muted(),
            ));
        }
        if cell
            .result_revision
            .is_some_and(|result_rev| result_rev != cell.revision)
        {
            header.push(Span::styled(" · stale", style_warning()));
        }
        lines.push(Line::from(header));

        let rail_glyph = if is_selected { "┃ " } else { "│ " };
        let rail_style = if is_selected {
            if colored {
                Style::new().fg(Color::Cyan)
            } else {
                style_emphasis()
            }
        } else {
            style_muted()
        };

        if is_editing {
            let (raw_lines, cx, cy) = editor_lines(editor, cell.kind, content_w, colored);
            let editor_start = lines.len();
            for line in raw_lines {
                let mut spans = Vec::with_capacity(line.spans.len() + 2);
                spans.push(Span::raw("  "));
                spans.push(Span::styled(rail_glyph, rail_style));
                spans.extend(line.spans);
                lines.push(Line::from(spans));
            }
            cursor = Some((4 + cx, editor_start + cy));
        } else {
            let source_lines = match cell.kind {
                CellKind::Markdown => highlight::render_markdown_lines(&cell.source, colored),
                CellKind::Code | CellKind::Sql => {
                    highlight::highlight_python_lines(&cell.source, colored)
                }
            };
            let max_lines = if is_selected { 12 } else { 5 };
            let total = source_lines.len();
            for line in source_lines.into_iter().take(max_lines) {
                let mut spans = Vec::with_capacity(line.spans.len() + 2);
                spans.push(Span::raw("  "));
                spans.push(Span::styled(rail_glyph, rail_style));
                spans.extend(line.spans);
                lines.push(Line::from(spans));
            }
            if total > max_lines {
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(rail_glyph, rail_style),
                    Span::styled(format!("… (+{} lines)", total - max_lines), style_muted()),
                ]));
            }
        }

        if let Some((is_err, preview)) = cell_previews.get(&cell.id) {
            let preview_style = if *is_err {
                style_error()
            } else {
                style_muted()
            };
            lines.push(Line::from(vec![
                Span::styled("    ↳ ", style_muted()),
                Span::styled(preview.clone(), preview_style),
            ]));
        } else if cell.outputs.count > 0 {
            lines.push(Line::styled(
                format!(
                    "    ↳ {} output{}",
                    cell.outputs.count,
                    if cell.outputs.count == 1 { "" } else { "s" }
                ),
                style_muted(),
            ));
        }

        lines.push(Line::raw(""));
        if is_selected {
            focus_range = (start, lines.len());
        }
    }

    if editing_new_at.is_some() && !inserted_new {
        render_new_editor(&mut lines, &mut focus_range, &mut cursor);
    }

    OverviewLayout {
        lines,
        focus_range,
        cursor,
    }
}

pub(super) fn adjust_overview_scroll(
    current_scroll: usize,
    focus_range: (usize, usize),
    cursor_y: Option<usize>,
    viewport_height: usize,
    total_lines: usize,
) -> usize {
    if viewport_height == 0 || total_lines <= viewport_height {
        return 0;
    }
    let max_scroll = total_lines.saturating_sub(viewport_height);
    let mut scroll = current_scroll.min(max_scroll);
    if let Some(cy) = cursor_y {
        if cy < scroll {
            scroll = cy;
        } else if cy >= scroll + viewport_height {
            scroll = cy + 1 - viewport_height;
        }
    } else {
        let (start, end) = focus_range;
        if start < scroll {
            scroll = start;
        } else if end > scroll + viewport_height {
            scroll = end.saturating_sub(viewport_height).min(start);
        }
    }
    scroll.min(max_scroll)
}

pub(super) fn draw(screen: &mut InlineScreen, notebook: &mut Notebook) -> Result<Rect> {
    let (term_w, term_h) = screen.size();
    let desired = desired_viewport_height(notebook, term_w, term_h);
    screen.ensure_height(desired)?;
    let colored = color_enabled();
    let progress_line = notebook.active_progress_line();

    let frame = screen.terminal.draw(|frame| {
        let area = frame.area();
        if area.height == 0 || area.width == 0 {
            return;
        }
        // Top status strip
        let name = notebook
            .state
            .path
            .as_deref()
            .and_then(Path::file_name)
            .map_or_else(
                || "Untitled".into(),
                |name| name.to_string_lossy().into_owned(),
            );
        let mark = if notebook.dirty() || notebook.draft().is_some() {
            " *"
        } else {
            ""
        };
        let mut header_spans = vec![Span::styled(
            visible_text(&format!("{name}{mark}")),
            style_emphasis(),
        )];
        header_spans.push(Span::styled("  ·  ", style_muted()));
        if notebook.stream.disconnected {
            header_spans.push(Span::styled("● Disconnected", style_error()));
        } else if let Some(pause) = &notebook.state.pause {
            header_spans.push(Span::styled(
                format!("▲ Queue paused: {} · :queue", pause_label(pause.reason)),
                style_warning(),
            ));
        } else if let Some(prompt) = notebook
            .state
            .stdin_prompt
            .as_ref()
            .filter(|prompt| notebook.state.active.as_deref() == Some(prompt.run.as_str()))
        {
            let label = if prompt.password {
                "● Waiting for password"
            } else {
                "● Waiting for input"
            };
            header_spans.push(Span::styled(label, style_action()));
        } else if notebook.state.active.is_some() {
            let spinner = SPINNER_FRAMES[notebook.spinner_index % SPINNER_FRAMES.len()];
            let suffix = if notebook.state.pending.is_empty() {
                String::new()
            } else {
                format!(" · {} waiting", notebook.state.pending.len())
            };
            header_spans.push(Span::styled(
                format!("{spinner} Running{suffix}"),
                style_action(),
            ));
            if let Some(ref progress) = progress_line {
                header_spans.push(Span::styled(" · ", style_muted()));
                header_spans.push(Span::styled(visible_text(progress), style_muted()));
            }
        } else if !notebook.state.pending.is_empty() {
            header_spans.push(Span::styled(
                format!("● {} waiting", notebook.state.pending.len()),
                style_muted(),
            ));
        } else {
            if let Some(colab_label) = notebook.state.backend.display_label() {
                header_spans.push(Span::styled("● ", style_action()));
                header_spans.push(Span::styled(visible_text(&colab_label), style_action()));
            } else {
                let py = python_label(&notebook.state.python);
                let dot_style = if notebook.state.python.as_os_str().is_empty() {
                    style_warning()
                } else {
                    style_green()
                };
                header_spans.push(Span::styled("● ", dot_style));
                header_spans.push(Span::styled(visible_text(&py), style_muted()));
            }
            if let Some(ref drive) = notebook.state.drive {
                header_spans.push(Span::styled(" · ", style_muted()));
                let (label, style) = match drive.state {
                    turbobook::drive::DriveSyncState::Conflict => ("Drive !", style_error()),
                    turbobook::drive::DriveSyncState::Dirty => ("Drive •", style_warning()),
                    _ => ("Drive", style_muted()),
                };
                header_spans.push(Span::styled(label, style));
            }
        }
        if notebook.view_mode == ViewMode::Overview {
            header_spans.push(Span::styled("  ·  ", style_muted()));
            header_spans.push(Span::styled("Overview", style_action()));
            header_spans.push(Span::styled(" (Ctrl+G REPL)", style_muted()));
        }
        frame.render_widget(
            Line::from(header_spans),
            Rect::new(area.x, area.y, area.width, 1),
        );
        if area.height == 1 {
            return;
        }
        let body = Rect::new(
            area.x,
            area.y + 1,
            area.width,
            area.height.saturating_sub(2),
        );
        let footer = Rect::new(area.x, area.bottom() - 1, area.width, 1);

        if body.height > 0 {
            if notebook.view_mode == ViewMode::Overview
                && !matches!(
                    notebook.focus,
                    Focus::Palette { .. }
                        | Focus::Stdin { .. }
                        | Focus::Recent { .. }
                        | Focus::Recovery
                )
            {
                let drawer_h = if notebook.overview_output.is_empty() || body.height <= 4 {
                    0
                } else {
                    (notebook.overview_output.len() as u16 + 1).min(body.height / 2)
                };
                let cells_area = Rect::new(
                    body.x,
                    body.y,
                    body.width,
                    body.height.saturating_sub(drawer_h),
                );
                let editing_target_id = if matches!(notebook.focus, Focus::Input) {
                    notebook.target.as_ref().map(|t| t.id.as_str())
                } else {
                    None
                };
                let editing_new_at =
                    if matches!(notebook.focus, Focus::Input) && notebook.target.is_none() {
                        Some(notebook.insert_at.unwrap_or(notebook.cells.len()))
                    } else {
                        None
                    };
                let selected_id = match &notebook.focus {
                    Focus::Cells { id, .. } => id.as_deref(),
                    Focus::Command(_, prev) => match prev.as_ref() {
                        Focus::Cells { id, .. } => id.as_deref(),
                        _ => notebook.target.as_ref().map(|t| t.id.as_str()),
                    },
                    _ => notebook.target.as_ref().map(|t| t.id.as_str()),
                };
                let layout = build_overview_lines(&OverviewParams {
                    cells: &notebook.cells,
                    cell_previews: &notebook.cell_previews,
                    selected_id,
                    editing_target_id,
                    editing_new_at,
                    editor: &notebook.editor,
                    active_kind: notebook.active_kind(),
                    default_sql_connection: &notebook.default_sql_connection,
                    width: cells_area.width,
                    colored,
                });
                let scroll = adjust_overview_scroll(
                    notebook.overview_scroll,
                    layout.focus_range,
                    layout.cursor.map(|(_, y)| y),
                    usize::from(cells_area.height),
                    layout.lines.len(),
                );
                notebook.overview_scroll = scroll;
                frame.render_widget(
                    Paragraph::new(layout.lines).scroll((scroll as u16, 0)),
                    cells_area,
                );
                if matches!(notebook.focus, Focus::Input)
                    && notebook.editor.prompt().is_none()
                    && let Some((cx, cy)) = layout.cursor
                    && cy >= scroll
                    && cy - scroll < usize::from(cells_area.height)
                {
                    frame.set_cursor_position(Position::new(
                        (cells_area.x + cx as u16)
                            .min(cells_area.x + cells_area.width.saturating_sub(1)),
                        cells_area.y + (cy - scroll) as u16,
                    ));
                }
                if drawer_h > 0 {
                    let divider_y = cells_area.bottom();
                    let sep = "─".repeat(usize::from(body.width));
                    frame.render_widget(
                        Line::styled(sep, style_muted()),
                        Rect::new(body.x, divider_y, body.width, 1),
                    );
                    let drawer = Rect::new(body.x, divider_y + 1, body.width, drawer_h - 1);
                    frame.render_widget(Paragraph::new(notebook.overview_output.clone()), drawer);
                }
            } else {
                match &notebook.focus {
                    Focus::Palette {
                        query, selected, ..
                    } => {
                        let rail = rail_style(notebook);
                        let query_text = visible_text(query);
                        let prompt_line = Line::from(vec![
                            Span::styled("┃ ", rail),
                            Span::styled("/", style_action().add_modifier(Modifier::BOLD)),
                            Span::styled(query_text.clone(), Style::default()),
                        ]);
                        frame.render_widget(prompt_line, Rect::new(body.x, body.y, body.width, 1));
                        let cursor_x = (body.x
                            + 3
                            + query_text
                                .width()
                                .min(usize::from(body.width.saturating_sub(4)))
                                as u16)
                            .min(body.x + body.width.saturating_sub(1));
                        frame.set_cursor_position(Position::new(cursor_x, body.y));

                        let list_height = body.height.saturating_sub(1);
                        if list_height > 0 {
                            let matches = palette::filter_commands(query);
                            let rows = palette::render_rows(
                                &matches,
                                *selected,
                                usize::from(list_height),
                                body.width,
                                colored,
                            );
                            frame.render_widget(
                                Paragraph::new(rows),
                                Rect::new(body.x, body.y + 1, body.width, list_height),
                            );
                        }
                    }
                    Focus::Stdin {
                        prompt,
                        password,
                        input,
                        ..
                    } => {
                        let rail = rail_style(notebook);
                        let (label, displayed) = format_stdin_prompt(prompt, input, *password);
                        let prompt_line = Line::from(vec![
                            Span::styled("┃ ", rail),
                            Span::styled(
                                label.clone(),
                                style_action().add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(displayed.clone(), Style::default()),
                        ]);
                        frame.render_widget(prompt_line, Rect::new(body.x, body.y, body.width, 1));
                        let cursor_x = (body.x
                            + 2
                            + (label.width() + displayed.width())
                                .min(usize::from(body.width.saturating_sub(3)))
                                as u16)
                            .min(body.x + body.width.saturating_sub(1));
                        frame.set_cursor_position(Position::new(cursor_x, body.y));
                    }
                    Focus::Recent { paths, index } => {
                        let start =
                            index.saturating_sub(usize::from(body.height).saturating_sub(1));
                        let lines: Vec<Line<'static>> = paths
                            .iter()
                            .enumerate()
                            .skip(start)
                            .map(|(position, path)| {
                                let style = if position == *index {
                                    style_action()
                                } else {
                                    Style::default()
                                };
                                Line::styled(
                                    format!(
                                        "{} {}",
                                        if position == *index { "›" } else { " " },
                                        path.display()
                                    ),
                                    style,
                                )
                            })
                            .collect();
                        frame.render_widget(Paragraph::new(lines), body);
                    }
                    Focus::Recovery => frame.render_widget(
                        Paragraph::new("Restore the unsaved notebook from the previous session?"),
                        body,
                    ),
                    Focus::Cells { id, .. } => {
                        let preview = id
                            .as_ref()
                            .and_then(|cid| notebook.cell_previews.get(cid))
                            .cloned();
                        let code_height = if preview.is_some() && body.height > 1 {
                            body.height - 1
                        } else {
                            body.height
                        };
                        let content_w = body.width.saturating_sub(2).max(1);
                        let rail = rail_style(notebook);
                        if id.is_none() {
                            frame.render_widget(
                                Line::from(vec![
                                    Span::styled("┃ ", rail),
                                    Span::styled(
                                        "No cells yet — press i to write a cell",
                                        style_muted(),
                                    ),
                                ]),
                                Rect::new(body.x, body.y, body.width, 1),
                            );
                        } else {
                            let (raw_lines, _, _) = editor_lines(
                                &notebook.editor,
                                notebook.active_kind(),
                                content_w,
                                colored,
                            );
                            let railed = add_left_rail(raw_lines, rail);
                            frame.render_widget(
                                Paragraph::new(railed),
                                Rect::new(body.x, body.y, body.width, code_height),
                            );
                        }
                        if let Some((is_err, text)) = preview
                            && body.height > 1
                        {
                            let preview_style = if is_err { style_error() } else { style_muted() };
                            frame.render_widget(
                                Line::from(vec![
                                    Span::styled("  ↳ ", style_muted()),
                                    Span::styled(text, preview_style),
                                ]),
                                Rect::new(body.x, body.y + code_height, body.width, 1),
                            );
                        }
                    }
                    Focus::Input | Focus::Command(..) => {
                        let content_w = body.width.saturating_sub(2).max(1);
                        let rail = rail_style(notebook);
                        let (raw_lines, cursor_x, cursor_y) = editor_lines(
                            &notebook.editor,
                            notebook.active_kind(),
                            content_w,
                            colored,
                        );
                        notebook
                            .editor
                            .set_viewport(content_w as usize, body.height as usize);
                        let offset = cursor_y.saturating_sub(body.height as usize - 1);
                        let show_placeholder = matches!(notebook.focus, Focus::Input)
                            && notebook.editor.source().is_empty()
                            && notebook.editor.mode() == Mode::Insert
                            && notebook.editor.prompt().is_none();
                        let railed = if show_placeholder {
                            let placeholder = match notebook.active_kind() {
                                CellKind::Code => "Write Python… (/ for commands)",
                                CellKind::Markdown => "Write Markdown… (Ctrl+Enter to render)",
                                CellKind::Sql => "Write SQL… (/ for commands)",
                            };
                            vec![Line::from(vec![
                                Span::styled("┃ ", rail),
                                Span::styled(placeholder, style_muted()),
                            ])]
                        } else {
                            add_left_rail(raw_lines, rail)
                        };
                        frame
                            .render_widget(Paragraph::new(railed).scroll((offset as u16, 0)), body);
                        if matches!(notebook.focus, Focus::Input)
                            && notebook.editor.prompt().is_none()
                        {
                            let rail_offset = if body.width >= 2 { 2 } else { 0 };
                            frame.set_cursor_position(Position::new(
                                (body.x + rail_offset + cursor_x as u16)
                                    .min(body.x + body.width.saturating_sub(1)),
                                body.y + (cursor_y - offset) as u16,
                            ));
                        }
                    }
                }
            }
        }

        // Bottom footer strip
        let mut footer_cursor_x: Option<u16> = None;
        let footer_line: Line<'static> = match &notebook.focus {
            Focus::Command(text, _) => {
                let rendered = visible_text(&format!(":{text}"));
                footer_cursor_x = Some(
                    footer.x
                        + rendered
                            .width()
                            .min(usize::from(footer.width.saturating_sub(1)))
                            as u16,
                );
                Line::styled(rendered, style_action())
            }
            Focus::Palette { .. } => {
                Line::styled("↑/↓ Select · Tab/Enter Run · Esc Close", style_muted())
            }
            Focus::Stdin { password, .. } => {
                if !notebook.notice.is_empty() {
                    Line::styled(visible_text(&notebook.notice), style_warning())
                } else if *password {
                    Line::styled(
                        "Password hidden · Enter Submit · Ctrl+U Clear · Ctrl+C Interrupt",
                        style_muted(),
                    )
                } else {
                    Line::styled(
                        "Enter Submit · Ctrl+U Clear · Ctrl+C Interrupt",
                        style_muted(),
                    )
                }
            }
            Focus::Recovery => Line::styled("y Restore  n Discard  Esc Close", style_action()),
            Focus::Cells { id, deleting } => {
                let selected_cell = id.as_ref().and_then(|cid| {
                    notebook
                        .cells
                        .iter()
                        .enumerate()
                        .find(|(_, c)| c.id == *cid)
                });
                let mut spans = Vec::new();
                if let Some((position, cell)) = selected_cell {
                    spans.push(Span::styled(
                        format!("Cell {} of {}", position + 1, notebook.cells.len()),
                        style_emphasis(),
                    ));
                    spans.push(Span::styled(" · ", style_muted()));
                    let (kind_label, kind_style) = match cell.kind {
                        CellKind::Code => ("code", style_muted()),
                        CellKind::Markdown => ("md", style_green()),
                        CellKind::Sql => ("sql", style_emphasis()),
                    };
                    spans.push(Span::styled(kind_label, kind_style));
                } else {
                    spans.push(Span::styled("No cells", style_muted()));
                }
                if !notebook.notice.is_empty() {
                    spans.push(Span::styled("  ·  ", style_muted()));
                    spans.push(Span::styled(
                        visible_text(&notebook.notice),
                        style_warning(),
                    ));
                } else {
                    let keys = if *deleting {
                        "  ·  d Delete cell"
                    } else if footer.width >= 72 {
                        "  ·  j/k Enter a/b J/K Move c Dup m/y Md/Code / Cmd"
                    } else {
                        "  ·  Enter Edit · a/b · / Cmd"
                    };
                    spans.push(Span::styled(
                        keys,
                        if *deleting {
                            style_warning()
                        } else {
                            style_muted()
                        },
                    ));
                }
                Line::from(spans)
            }
            _ if !notebook.notice.is_empty() => {
                Line::styled(visible_text(&notebook.notice), style_warning())
            }
            Focus::Recent { .. } => {
                Line::styled("↑/↓ Select  Enter Open  Esc Close", style_muted())
            }
            Focus::Input => {
                if let Some((label, text)) = notebook.editor.prompt() {
                    let rendered = visible_text(&format!("{label}{text}"));
                    footer_cursor_x = Some(
                        footer.x
                            + rendered
                                .width()
                                .min(usize::from(footer.width.saturating_sub(1)))
                                as u16,
                    );
                    Line::styled(rendered, style_action())
                } else {
                    let (mode_label, mode_style) = match notebook.editor.mode() {
                        Mode::Insert => (
                            "Insert",
                            if colored {
                                Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
                            } else {
                                style_emphasis()
                            },
                        ),
                        Mode::Visual => (
                            "Visual",
                            if colored {
                                Style::new().fg(Color::Magenta).add_modifier(Modifier::BOLD)
                            } else {
                                style_emphasis()
                            },
                        ),
                        _ => (
                            "Normal",
                            if colored {
                                Style::new().fg(Color::Blue).add_modifier(Modifier::BOLD)
                            } else {
                                style_emphasis()
                            },
                        ),
                    };
                    let target = notebook
                        .target
                        .as_ref()
                        .and_then(|target| {
                            notebook.cells.iter().position(|cell| cell.id == target.id)
                        })
                        .map_or_else(
                            || "New cell".into(),
                            |position| format!("Cell {}", position + 1),
                        );
                    let run_hint = if notebook.active_kind() == CellKind::Markdown {
                        "Ctrl+Enter Render"
                    } else {
                        "Ctrl+Enter Run"
                    };
                    let mut spans = vec![Span::styled(mode_label, mode_style)];
                    match notebook.active_kind() {
                        CellKind::Markdown => {
                            spans.push(Span::styled(" · ", style_muted()));
                            spans.push(Span::styled("md", style_green()));
                        }
                        CellKind::Sql => {
                            let conn = notebook.displayed_sql_connection(
                                notebook.target.as_ref().map(|t| t.id.as_str()),
                            );
                            spans.push(Span::styled(" · ", style_muted()));
                            spans.push(Span::styled(
                                format!("sql @{}", visible_text(conn)),
                                style_action(),
                            ));
                        }
                        CellKind::Code => {}
                    }
                    let rest = match notebook.editor.mode() {
                        Mode::Normal => {
                            if footer.width < 52 {
                                format!(" · {target} · Ctrl+D Cells")
                            } else {
                                format!(" · {target} · {run_hint} · Ctrl+D Cells")
                            }
                        }
                        Mode::Visual => format!(" · {target} · Esc Normal"),
                        _ => {
                            if footer.width >= 66 {
                                format!(" · {target} · / Cmd · {run_hint} · Esc Normal")
                            } else {
                                format!(" · {target} · {run_hint} · Esc Normal")
                            }
                        }
                    };
                    spans.push(Span::styled(rest, style_muted()));
                    Line::from(spans)
                }
            }
        };
        if let Some(cx) = footer_cursor_x {
            frame.set_cursor_position(Position::new(cx, footer.y));
        }
        frame.render_widget(footer_line, footer);
    })?;
    Ok(frame.area)
}

pub(super) fn add_left_rail(lines: Vec<Line<'static>>, rail: Style) -> Vec<Line<'static>> {
    lines
        .into_iter()
        .map(|line| {
            let mut spans = Vec::with_capacity(line.spans.len() + 1);
            spans.push(Span::styled("┃ ", rail));
            spans.extend(line.spans);
            Line::from(spans)
        })
        .collect()
}
