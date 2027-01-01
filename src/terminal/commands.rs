use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Result, anyhow, bail, ensure};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use turbobook::{
    client,
    editor::Mode,
    protocol::{CellKind, MoveTarget, Reply, Request, Resolution, RunScope},
};

use super::{
    Focus, InlineScreen, KeyResult, Notebook, PaletteCommand, Target, ViewMode, cell_numbers,
    color_enabled, desired_viewport_height, highlight, output, output_lines, palette, pause_label,
    python_label, run_label, style_action, style_emphasis, style_green, style_muted, style_warning,
    visible_text,
};

impl Notebook {
    pub(super) fn show_connections(&mut self, screen: &mut InlineScreen) -> Result<()> {
        let Reply::Connections(conns) = self.request(Request::Connections)? else {
            bail!("Could not load SQL connections.");
        };
        let mut lines = vec![Line::styled("SQL Connections", style_emphasis())];
        for conn in &conns {
            let active = conn.name == self.default_sql_connection;
            let marker = if active { "●" } else { "○" };
            let detail = if conn.detail.is_empty() {
                String::new()
            } else {
                format!("  {}", visible_text(&conn.detail))
            };
            lines.push(Line::from(vec![
                Span::styled(
                    format!("  {marker} "),
                    if active { style_green() } else { style_muted() },
                ),
                Span::styled(
                    visible_text(&conn.name),
                    if active {
                        style_action().add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    },
                ),
                Span::styled(format!(" ({})", conn.kind), style_muted()),
                Span::styled(detail, style_muted()),
            ]));
        }
        self.emit_command_lines(screen, lines)?;
        self.notice = format!(
            "{} SQL connection{}",
            conns.len(),
            if conns.len() == 1 { "" } else { "s" }
        );
        Ok(())
    }

    pub(super) fn show_schema(&mut self, argument: &str, screen: &mut InlineScreen) -> Result<()> {
        let mut refresh = false;
        let mut filter: Option<String> = None;
        for token in argument.split_whitespace() {
            if token == "--refresh" || token == "-r" {
                refresh = true;
            } else if filter.is_none() {
                filter = Some(token.to_owned());
            }
        }
        let connection = self.default_sql_connection.clone();
        let Reply::Schema(schema) = self.request(Request::IntrospectSchema {
            connection,
            refresh,
        })?
        else {
            bail!("Could not inspect SQL schema.");
        };
        let matched: Vec<_> = if let Some(ref needle) = filter {
            let lower = needle.to_ascii_lowercase();
            let exact: Vec<_> = schema
                .tables
                .iter()
                .filter(|t| t.name.to_ascii_lowercase() == lower)
                .collect();
            if !exact.is_empty() {
                exact
            } else {
                schema
                    .tables
                    .iter()
                    .filter(|t| t.name.to_ascii_lowercase().contains(&lower))
                    .collect()
            }
        } else {
            schema.tables.iter().collect()
        };

        let mut lines = vec![Line::styled(
            format!(
                "Schema · {} ({} table{})",
                visible_text(&schema.connection),
                matched.len(),
                if matched.len() == 1 { "" } else { "s" }
            ),
            style_emphasis(),
        )];
        if matched.is_empty() {
            let msg = match filter {
                Some(ref name) => format!("  No tables matching '{}'", visible_text(name)),
                None => "  No tables found".into(),
            };
            lines.push(Line::styled(msg, style_muted()));
        } else {
            for table in &matched {
                lines.push(Line::styled(
                    format!("  {}", visible_text(&table.name)),
                    style_action().add_modifier(Modifier::BOLD),
                ));
                for col in &table.columns {
                    lines.push(Line::from(vec![
                        Span::raw("    "),
                        Span::styled(visible_text(&col.name), Style::default()),
                        Span::styled(": ", style_muted()),
                        Span::styled(visible_text(&col.dtype), style_muted()),
                    ]));
                }
            }
        }
        self.emit_command_lines(screen, lines)?;
        self.notice = format!(
            "Schema: {} ({} table{})",
            schema.connection,
            matched.len(),
            if matched.len() == 1 { "" } else { "s" }
        );
        Ok(())
    }

    pub(super) fn toggle_or_insert_sql(
        &mut self,
        arg: &str,
        screen: &mut InlineScreen,
    ) -> Result<()> {
        let trimmed = arg.trim();
        if trimmed.eq_ignore_ascii_case("new") || trimmed.eq_ignore_ascii_case("insert") {
            let pos = self
                .current_cell_for_op()
                .and_then(|c| self.cells.iter().position(|x| x.id == c.id));
            if matches!(self.focus, Focus::Input) && self.draft().is_some() {
                self.publish(false, screen)?;
            }
            self.activate(None, true, pos.map(|index| index + 1));
            self.draft_kind = CellKind::Sql;
            self.notice = format!("New SQL cell (@{})", self.default_sql_connection);
            return Ok(());
        }
        if !trimmed.is_empty() {
            self.connect_sql(trimmed, screen)?;
            self.set_cell_kind(CellKind::Sql, screen)?;
            return Ok(());
        }
        if self.active_kind() == CellKind::Sql {
            self.set_cell_kind(CellKind::Code, screen)
        } else {
            self.set_cell_kind(CellKind::Sql, screen)
        }
    }

    pub(super) fn toggle_view(&mut self, screen: &mut InlineScreen) -> Result<()> {
        match self.view_mode {
            ViewMode::Repl => {
                self.refresh_missing_cell_previews();
                let keep_editing =
                    self.draft().is_some() || !self.editor.source().trim().is_empty();
                if matches!(self.focus, Focus::Input) && !keep_editing && !self.cells.is_empty() {
                    let selected = self
                        .target
                        .as_ref()
                        .map(|t| t.id.clone())
                        .or_else(|| self.cells.last().map(|c| c.id.clone()));
                    self.navigate(selected);
                }
                self.view_mode = ViewMode::Overview;
                self.overview_output.clear();
                screen.enter_overview()?;
                self.notice = "Overview · Ctrl+G for REPL".into();
            }
            ViewMode::Overview => {
                self.view_mode = ViewMode::Repl;
                self.overview_output.clear();
                if matches!(self.focus, Focus::Cells { .. }) {
                    // Return cleanly to the bottom-up REPL composer without losing any active draft.
                    if self.draft().is_none() {
                        self.activate(None, true, None);
                    } else {
                        self.focus = Focus::Input;
                    }
                }
                let (term_w, term_h) = screen.size();
                let desired = desired_viewport_height(self, term_w, term_h);
                screen.leave_overview(desired)?;
                let buffered = std::mem::take(&mut self.pending_scrollback);
                if !buffered.is_empty() {
                    screen.insert_before(buffered)?;
                    self.has_scrollback = true;
                }
                self.notice = "REPL · Ctrl+G for Overview".into();
            }
        }
        Ok(())
    }

    pub(super) fn move_current_cell(
        &mut self,
        target_move: MoveTarget,
        screen: &mut InlineScreen,
    ) -> Result<()> {
        let cell = self
            .current_cell_for_op()
            .ok_or_else(|| anyhow!("Select a cell first (Ctrl+D or Up) to move it."))?;
        let Some(pos) = self.cells.iter().position(|c| c.id == cell.id) else {
            bail!("Cell not found.");
        };
        let len = self.cells.len();
        let (dest, wire_target) = match target_move {
            MoveTarget::Up => {
                if pos == 0 {
                    self.notice = "Already at top".into();
                    return Ok(());
                }
                (pos - 1, MoveTarget::Up)
            }
            MoveTarget::Down => {
                if pos + 1 >= len {
                    self.notice = "Already at bottom".into();
                    return Ok(());
                }
                (pos + 1, MoveTarget::Down)
            }
            MoveTarget::Index { index } => {
                let clamped = index.min(len.saturating_sub(1));
                if clamped == pos {
                    self.notice = format!("Already at Cell {}", pos + 1);
                    return Ok(());
                }
                (clamped, MoveTarget::Index { index: clamped })
            }
        };
        let before_seq = self.cursor.sequence;
        self.request(Request::MoveCell {
            cell: cell.id.clone(),
            revision: cell.revision,
            target: wire_target,
        })?;
        self.sync_stream_until(screen, Duration::from_millis(250), |nb| {
            nb.cursor.sequence > before_seq
        })?;
        if matches!(self.focus, Focus::Cells { .. }) {
            self.navigate(Some(cell.id));
        }
        self.notice = format!("Moved to Cell {}", dest + 1);
        Ok(())
    }

    pub(super) fn duplicate_current_cell(&mut self, screen: &mut InlineScreen) -> Result<()> {
        if matches!(self.focus, Focus::Input) && self.target.is_some() {
            self.publish(false, screen)?;
        }
        let cell = self
            .current_cell_for_op()
            .ok_or_else(|| anyhow!("Select a cell first to duplicate it."))?;
        let before_seq = self.cursor.sequence;
        let Reply::Cell(copy) = self.request(Request::DuplicateCell {
            cell: cell.id,
            revision: cell.revision,
        })?
        else {
            bail!("Could not duplicate cell.");
        };
        self.sync_stream_until(screen, Duration::from_millis(250), |nb| {
            nb.cursor.sequence > before_seq && nb.cells.iter().any(|c| c.id == copy.id)
        })?;
        if matches!(self.focus, Focus::Cells { .. }) {
            self.navigate(Some(copy.id));
        } else {
            self.activate(Some(Target::from(&copy)), true, None);
        }
        self.notice = "Duplicated cell".into();
        Ok(())
    }

    pub(super) fn delete_current_cell(&mut self, screen: &mut InlineScreen) -> Result<()> {
        let cell = self
            .current_cell_for_op()
            .ok_or_else(|| anyhow!("No cell selected to delete."))?;
        let pos = self.cells.iter().position(|c| c.id == cell.id).unwrap_or(0);
        let before_seq = self.cursor.sequence;
        self.request(Request::Delete {
            cell: cell.id.clone(),
            revision: cell.revision,
        })?;
        self.sync_stream_until(screen, Duration::from_millis(250), |nb| {
            nb.cursor.sequence > before_seq && !nb.cells.iter().any(|c| c.id == cell.id)
        })?;
        if matches!(self.focus, Focus::Cells { .. }) {
            let next_id = self
                .cells
                .get(pos.min(self.cells.len().saturating_sub(1)))
                .map(|c| c.id.clone());
            self.navigate(next_id);
        } else {
            self.activate(None, true, None);
        }
        self.notice = "Deleted cell".into();
        Ok(())
    }

    pub(super) fn clear_outputs(
        &mut self,
        cell: Option<String>,
        screen: &mut InlineScreen,
    ) -> Result<()> {
        let before_seq = self.cursor.sequence;
        let single = cell.is_some();
        self.request(Request::ClearOutputs { cell: cell.clone() })?;
        self.sync_stream_until(screen, Duration::from_millis(250), |nb| {
            nb.cursor.sequence > before_seq
        })?;
        if let Some(id) = cell {
            self.cell_previews.remove(&id);
        } else {
            self.cell_previews.clear();
        }
        self.notice = if single {
            "Cleared cell outputs".into()
        } else {
            "Cleared all outputs".into()
        };
        Ok(())
    }

    pub(super) fn restart_kernel(
        &mut self,
        python: Option<PathBuf>,
        screen: &mut InlineScreen,
    ) -> Result<()> {
        let python = python.as_deref().map(std::path::absolute).transpose()?;
        let before_seq = self.cursor.sequence;
        self.request(Request::RestartKernel { python })?;
        self.sync_stream_until(screen, Duration::from_millis(400), |nb| {
            nb.cursor.sequence > before_seq
        })?;
        let mut lines = Vec::new();
        self.push_cell_separator(&mut lines);
        lines.push(Line::styled("── Kernel restarted ──", style_muted()));
        self.emit_lines(screen, lines)?;
        self.notice = "Kernel restarted".into();
        Ok(())
    }

    pub(super) fn switch_colab_backend(
        &mut self,
        arg: &str,
        screen: &mut InlineScreen,
    ) -> Result<()> {
        let trimmed = arg.trim();
        let target = if trimmed.eq_ignore_ascii_case("local") {
            turbobook::colab::KernelTarget::Local { python: None }
        } else if trimmed.starts_with("runtimes/") {
            turbobook::colab::KernelTarget::ColabExisting {
                runtime_name: trimmed.to_owned(),
            }
        } else {
            let mut high_mem = false;
            let mut accel = "cpu";
            for token in trimmed.split_whitespace() {
                if token.eq_ignore_ascii_case("high-ram")
                    || token.eq_ignore_ascii_case("highmem")
                    || token.eq_ignore_ascii_case("--high-mem")
                {
                    high_mem = true;
                } else {
                    accel = token;
                }
            }
            let spec = turbobook::colab::parse_accelerator_spec(accel, high_mem)?;
            turbobook::colab::KernelTarget::ColabNew {
                variant: spec.variant,
                accelerator: spec.accelerator,
                shape: spec.shape,
            }
        };
        let before_seq = self.cursor.sequence;
        let Reply::Snapshot(snapshot) = self.request(Request::SwitchBackend { target })? else {
            bail!("Could not switch kernel backend.");
        };
        self.sync_stream_until(screen, Duration::from_millis(400), |nb| {
            nb.cursor.sequence > before_seq
        })?;
        let label = snapshot
            .backend
            .display_label()
            .unwrap_or_else(|| python_label(&snapshot.python));
        let mut lines = Vec::new();
        self.push_cell_separator(&mut lines);
        lines.push(Line::styled(
            format!("── Switched kernel to {label} ──"),
            style_action(),
        ));
        self.emit_lines(screen, lines)?;
        self.notice = format!("Kernel: {label}");
        Ok(())
    }

    pub(super) fn show_colab_status(&mut self, screen: &mut InlineScreen) -> Result<()> {
        let py = (!self.state.python.as_os_str().is_empty()).then_some(self.state.python.as_path());
        let auth = turbobook::colab::auth_status(py)?;
        let backend_str = self
            .state
            .backend
            .display_label()
            .unwrap_or_else(|| format!("Local ({})", python_label(&self.state.python)));
        let auth_str = if auth.authenticated {
            format!(
                "authenticated ({})",
                auth.source.as_deref().unwrap_or("token")
            )
        } else {
            "not signed in".into()
        };
        let mut lines = Vec::new();
        self.push_cell_separator(&mut lines);
        lines.push(Line::styled(
            format!("Colab: {auth_str} · Kernel: {backend_str}"),
            style_action(),
        ));
        self.emit_lines(screen, lines)?;
        self.notice = format!("Colab: {auth_str}");
        Ok(())
    }

    pub(super) fn stop_colab_runtime(
        &mut self,
        arg: &str,
        screen: &mut InlineScreen,
    ) -> Result<()> {
        let runtime_name = if !arg.trim().is_empty() {
            arg.trim().to_owned()
        } else if let Some(rt) = self.state.backend.runtime_name() {
            rt.to_owned()
        } else {
            bail!("Specify a Colab runtime name or attach to a Colab runtime first.");
        };
        let py = (!self.state.python.as_os_str().is_empty()).then_some(self.state.python.as_path());
        let deleted = turbobook::colab::delete_runtime(py, &runtime_name)?;
        if self.state.backend.runtime_name() == Some(deleted.as_str()) {
            let _ = self.request(Request::SwitchBackend {
                target: turbobook::colab::KernelTarget::Local { python: None },
            });
        }
        let mut lines = Vec::new();
        self.push_cell_separator(&mut lines);
        lines.push(Line::styled(
            format!("── Terminated Colab runtime {deleted} ──"),
            style_warning(),
        ));
        self.emit_lines(screen, lines)?;
        self.notice = format!("Terminated {deleted}");
        Ok(())
    }

    pub(super) fn sync_drive(&mut self, arg: &str, screen: &mut InlineScreen) -> Result<()> {
        let low = arg.trim().to_ascii_lowercase();
        let pull = low == "pull";
        let force = low == "force";
        let before_seq = self.cursor.sequence;
        let Reply::DriveSynced(outcome) = self.request(Request::DriveSync {
            force,
            pull,
            discard_local: false,
            expected_revision: None,
            expected_draft_generation: None,
            expected_file_id: None,
            operation_id: None,
        })?
        else {
            bail!("Could not sync with Google Drive.");
        };
        self.sync_stream_until(screen, Duration::from_millis(400), |nb| {
            nb.cursor.sequence > before_seq
        })?;
        self.notice = if outcome.conflict {
            "Drive conflict: run :drive-sync pull or :drive-sync force".into()
        } else {
            format!("Google Drive: {} {}", outcome.action, outcome.drive.name)
        };
        Ok(())
    }

    pub(super) fn build_checked_run_range_request(
        &self,
        scope: RunScope,
        cell: Option<String>,
        request_id: String,
    ) -> Result<Request> {
        let expected_cells = self.check_range_sql_connections(scope, cell.as_deref())?;
        Ok(Request::RunRange {
            scope,
            cell,
            request_id,
            expected_cells: Some(expected_cells),
        })
    }

    pub(super) fn run_range(&mut self, scope: RunScope, screen: &mut InlineScreen) -> Result<()> {
        if matches!(self.focus, Focus::Input) && self.draft().is_some() {
            self.publish(false, screen)?;
        }
        self.drain_stream(screen)?;
        let cell = match scope {
            RunScope::All => None,
            RunScope::Above | RunScope::Below => Some(
                self.current_cell_for_op()
                    .or_else(|| self.cells.last().cloned())
                    .ok_or_else(|| anyhow!("No cells in this notebook."))?
                    .id,
            ),
        };
        let request_id = uuid::Uuid::new_v4().simple().to_string();
        let req = self.build_checked_run_range_request(scope, cell, request_id)?;
        let Reply::Runs(runs) = self.request(req)? else {
            bail!("Could not start cell runs.");
        };
        self.notice = if runs.is_empty() {
            "No code cells to run".into()
        } else if runs.len() == 1 {
            "Queued 1 cell".into()
        } else {
            format!("Queued {} cells", runs.len())
        };
        Ok(())
    }

    pub(super) fn run_palette_command(
        &mut self,
        command: PaletteCommand,
        arg: &str,
        raw_query: &str,
        screen: &mut InlineScreen,
    ) -> Result<bool> {
        match command {
            PaletteCommand::Run => {
                if self.publish(true, screen)?.is_some() && matches!(self.focus, Focus::Input) {
                    self.activate(None, true, None);
                }
            }
            PaletteCommand::RunAll => self.run_range(RunScope::All, screen)?,
            PaletteCommand::RunAbove => self.run_range(RunScope::Above, screen)?,
            PaletteCommand::RunBelow => self.run_range(RunScope::Below, screen)?,
            PaletteCommand::Restart => {
                let python = (!arg.is_empty()).then(|| PathBuf::from(arg));
                self.restart_kernel(python, screen)?;
            }
            PaletteCommand::Colab => {
                self.switch_colab_backend(arg, screen)?;
            }
            PaletteCommand::DriveSync => {
                self.sync_drive(arg, screen)?;
            }
            PaletteCommand::ClearAll => self.clear_outputs(None, screen)?,
            PaletteCommand::ClearCell => {
                let cell = self
                    .current_cell_for_op()
                    .ok_or_else(|| anyhow!("Select a cell first to clear its outputs."))?;
                self.clear_outputs(Some(cell.id), screen)?;
            }
            PaletteCommand::Markdown => self.set_cell_kind(CellKind::Markdown, screen)?,
            PaletteCommand::Code => self.set_cell_kind(CellKind::Code, screen)?,
            PaletteCommand::Sql => self.toggle_or_insert_sql(arg, screen)?,
            PaletteCommand::Connect => self.connect_sql(arg, screen)?,
            PaletteCommand::Connections => self.show_connections(screen)?,
            PaletteCommand::Schema => self.show_schema(arg, screen)?,
            PaletteCommand::NewBelow => {
                let pos = self
                    .current_cell_for_op()
                    .and_then(|c| self.cells.iter().position(|x| x.id == c.id));
                if matches!(self.focus, Focus::Input) && self.draft().is_some() {
                    self.publish(false, screen)?;
                }
                self.activate(None, true, pos.map(|index| index + 1));
            }
            PaletteCommand::NewAbove => {
                let pos = self
                    .current_cell_for_op()
                    .and_then(|c| self.cells.iter().position(|x| x.id == c.id));
                if matches!(self.focus, Focus::Input) && self.draft().is_some() {
                    self.publish(false, screen)?;
                }
                self.activate(None, true, Some(pos.unwrap_or(0)));
            }
            PaletteCommand::Duplicate => self.duplicate_current_cell(screen)?,
            PaletteCommand::Move => {
                let (head, _) = palette::split_query(raw_query);
                let target_move = if head.eq_ignore_ascii_case("move-up")
                    || arg.eq_ignore_ascii_case("up")
                {
                    MoveTarget::Up
                } else if head.eq_ignore_ascii_case("move-down") || arg.eq_ignore_ascii_case("down")
                {
                    MoveTarget::Down
                } else if !arg.is_empty() {
                    let one_based: usize = arg
                        .parse()
                        .map_err(|_| anyhow!("Use /move up, /move down, or /move <number>."))?;
                    ensure!(one_based >= 1, "Cell numbers start at 1.");
                    MoveTarget::Index {
                        index: one_based - 1,
                    }
                } else {
                    let pos = self
                        .current_cell_for_op()
                        .and_then(|c| self.cells.iter().position(|x| x.id == c.id))
                        .unwrap_or(0);
                    if pos > 0 {
                        MoveTarget::Up
                    } else {
                        MoveTarget::Down
                    }
                };
                self.move_current_cell(target_move, screen)?;
            }
            PaletteCommand::Delete => self.delete_current_cell(screen)?,
            PaletteCommand::Save => {
                self.save(
                    (!arg.is_empty()).then(|| PathBuf::from(arg)),
                    false,
                    false,
                    screen,
                )?;
            }
            PaletteCommand::SaveOverwrite => {
                self.save(
                    (!arg.is_empty()).then(|| PathBuf::from(arg)),
                    true,
                    false,
                    screen,
                )?;
            }
            PaletteCommand::SaveClean => {
                self.save(
                    (!arg.is_empty()).then(|| PathBuf::from(arg)),
                    false,
                    true,
                    screen,
                )?;
            }
            PaletteCommand::Export => {
                let (path_arg, force) = if let Some(rest) = arg.strip_prefix("--force") {
                    (rest.trim(), true)
                } else if let Some(rest) = arg.strip_suffix("--force") {
                    (rest.trim(), true)
                } else {
                    (arg, false)
                };
                self.export_ipynb(path_arg, force, screen)?;
            }
            PaletteCommand::ToggleView => self.toggle_view(screen)?,
            PaletteCommand::Recent => return self.command("recent".into(), screen),
            PaletteCommand::History => return self.command("history".into(), screen),
            PaletteCommand::Queue => return self.command("queue".into(), screen),
            PaletteCommand::Resume => return self.command("resume".into(), screen),
            PaletteCommand::Help => return self.command("help".into(), screen),
            PaletteCommand::Quit => {
                let cmd = if arg == "!" { "q!" } else { "q" };
                return self.command(cmd.into(), screen);
            }
        }
        Ok(false)
    }

    pub(super) fn command(&mut self, command: String, screen: &mut InlineScreen) -> Result<bool> {
        let (name, argument) = command
            .trim()
            .split_once(char::is_whitespace)
            .unwrap_or((command.trim(), ""));
        let argument = argument.trim();
        match name {
            "" => {}
            "w" | "w!" | "wq" | "wq!" => {
                let overwrite = name.ends_with('!');
                self.save(
                    (!argument.is_empty()).then(|| PathBuf::from(argument)),
                    overwrite,
                    false,
                    screen,
                )?;
                if name.starts_with("wq") {
                    self.require_close()?;
                    return Ok(true);
                }
            }
            "w-clean" | "w-clean!" | "wq-clean" | "wq-clean!" | "clean" | "save-clean" => {
                let overwrite = name.ends_with('!');
                self.save(
                    (!argument.is_empty()).then(|| PathBuf::from(argument)),
                    overwrite,
                    true,
                    screen,
                )?;
                if name.starts_with("wq") {
                    self.require_close()?;
                    return Ok(true);
                }
            }
            "q" => {
                self.drain_stream(screen)?;
                self.require_close()?;
                return Ok(true);
            }
            "q!" => {
                self.request(Request::CloseEditor { discard: true })?;
                return Ok(true);
            }
            "e" | "new" => {
                ensure!(name == "new" || !argument.is_empty(), "Use :e path.tb");
                self.drain_stream(screen)?;
                self.require_close()?;
                let path = (!argument.is_empty()).then(|| Path::new(argument));
                let mut notebook = Self::open(path, None)?;
                notebook.has_scrollback = self.has_scrollback;
                notebook.view_mode = self.view_mode;
                notebook.default_sql_connection = self.default_sql_connection.clone();
                if notebook.view_mode == ViewMode::Overview {
                    notebook.refresh_missing_cell_previews();
                    notebook.navigate(notebook.cells.last().map(|c| c.id.clone()));
                } else {
                    notebook.show_existing(screen)?;
                }
                std::mem::swap(self, &mut notebook);
            }
            "recent" => {
                let paths = client::recent()?;
                if paths.is_empty() {
                    self.notice = "No recent notebooks".into();
                } else {
                    self.focus = Focus::Recent { paths, index: 0 };
                }
            }
            "draft" => {
                ensure!(
                    self.draft().is_none(),
                    "Apply or discard your edits before opening recovered edits."
                );
                self.drain_stream(screen)?;
                self.activate_recovered()?;
            }
            "md" | "markdown" => {
                self.set_cell_kind(CellKind::Markdown, screen)?;
            }
            "code" => {
                self.set_cell_kind(CellKind::Code, screen)?;
            }
            "sql" => {
                self.toggle_or_insert_sql(argument, screen)?;
            }
            "connect" => {
                self.connect_sql(argument, screen)?;
            }
            "connections" => {
                self.show_connections(screen)?;
            }
            "schema" => {
                self.show_schema(argument, screen)?;
            }
            "overview" => {
                if self.view_mode != ViewMode::Overview {
                    self.toggle_view(screen)?;
                }
            }
            "repl" => {
                if self.view_mode != ViewMode::Repl {
                    self.toggle_view(screen)?;
                }
            }
            "restart" => {
                let python = (!argument.is_empty()).then(|| PathBuf::from(argument));
                self.restart_kernel(python, screen)?;
            }
            "colab" => {
                self.switch_colab_backend(argument, screen)?;
            }
            "colab-status" => {
                self.show_colab_status(screen)?;
            }
            "colab-stop" => {
                self.stop_colab_runtime(argument, screen)?;
            }
            "drive-sync" => {
                self.sync_drive(argument, screen)?;
            }
            "clear" => {
                self.clear_outputs(None, screen)?;
            }
            "export" | "export!" => {
                self.export_ipynb(argument, name.ends_with('!'), screen)?;
            }
            "history" => {
                self.drain_stream(screen)?;
                let colored = color_enabled();
                let mut lines = Vec::new();
                let numbers = cell_numbers(&self.cells);
                let ordered = self.run_order.clone();
                for (index, id) in ordered.iter().enumerate() {
                    let Some(run) = self.runs.get(id).cloned() else {
                        continue;
                    };
                    let label = run_label(
                        run.cell.as_deref(),
                        &run.actor,
                        &numbers,
                        self.attachment.id(),
                    );
                    let state = run.outcome.map_or_else(
                        || {
                            if run.started {
                                "running".into()
                            } else {
                                "waiting".into()
                            }
                        },
                        |outcome| format!("{outcome:?}").to_lowercase(),
                    );
                    let dur = run
                        .duration_ms
                        .map(|ms| format!(" · {}", output::format_duration(ms)))
                        .unwrap_or_default();
                    lines.push(Line::styled(
                        format!("#{} · {label} · {state}{dur}", index + 1),
                        style_emphasis(),
                    ));
                    lines.extend(highlight::highlight_python_lines(&run.source, colored));
                    for idx in 0..run.outputs.count {
                        if let Ok(item) = self.client.fetch_output(&run.outputs, idx) {
                            lines.extend(output_lines(&item, None, colored));
                        }
                    }
                }
                for (index, _) in self.state.unknown_runs.iter().enumerate() {
                    lines.push(Line::styled(
                        format!("Unconfirmed run {} · Unknown outcome", index + 1),
                        style_warning(),
                    ));
                }
                if lines.is_empty() {
                    lines.push(Line::raw("No runs in this session"));
                }
                self.emit_command_lines(screen, lines)?;
            }
            "queue" => {
                self.drain_stream(screen)?;
                let numbers = cell_numbers(&self.cells);
                let mut lines = Vec::new();
                if let Some(pause) = &self.state.pause {
                    lines.push(Line::styled(
                        format!("Queue paused · {}", pause_label(pause.reason)),
                        style_warning(),
                    ));
                }
                let pending: HashSet<_> = self.state.pending.iter().collect();
                for (index, id) in self.run_order.iter().enumerate() {
                    let Some(run) = self.runs.get(id) else {
                        continue;
                    };
                    let status = if self.state.active.as_ref() == Some(id) {
                        "Running"
                    } else if pending.contains(id) {
                        "Queued"
                    } else {
                        continue;
                    };
                    let label = run_label(
                        run.cell.as_deref(),
                        &run.actor,
                        &numbers,
                        self.attachment.id(),
                    );
                    lines.push(Line::raw(format!("#{} · {status} · {label}", index + 1)));
                }
                if lines.is_empty() {
                    lines.push(Line::raw("No active or queued runs"));
                }
                self.emit_command_lines(screen, lines)?;
            }
            "resume" | "resolve" => {
                self.drain_stream(screen)?;
                let pause = self
                    .state
                    .pause
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("The queue is running"))?;
                if name == "resolve" && self.reviewed_pause.as_ref() != Some(&pause) {
                    self.review_pause(screen)?;
                    bail!("Review the two versions before choosing.");
                }
                let request = if name == "resume" {
                    Request::Resume { pause: pause.id }
                } else {
                    let choice = match argument {
                        "current" => Resolution::Current,
                        "cancel" => Resolution::Cancel,
                        _ => bail!("Use :resolve current or :resolve cancel"),
                    };
                    Request::Resolve {
                        pause: pause.id,
                        choice,
                        revision: pause.current_revision,
                    }
                };
                self.request(request)?;
                self.notice.clear();
            }
            "cancel" => {
                self.drain_stream(screen)?;
                ensure!(
                    !argument.is_empty(),
                    "Use :cancel #N. See :queue for run numbers."
                );
                self.request(Request::Cancel {
                    id: self.resolve_run(argument)?,
                })?;
            }
            "discard" => {
                self.discard_draft_with_screen(Some(screen))?;
            }
            "ours" | "theirs" => {
                self.resolve_conflict_with_screen(name == "theirs", Some(screen))?;
            }
            "keep" => {
                self.drain_stream(screen)?;
                if argument.is_empty() {
                    if let Some(old_target) = &self.target {
                        self.pending_sql_connections.remove(&old_target.id);
                    }
                    let source = self.editor.source();
                    let kind = self.active_kind();
                    self.activate(None, true, None);
                    self.draft_kind = kind;
                    self.editor.sync(&source, source.len(), true);
                    self.publish(false, screen)?;
                } else {
                    let before_seq = self.cursor.sequence;
                    self.request(Request::Keep {
                        id: self.resolve_run(argument)?,
                    })?;
                    self.sync_stream_until(screen, Duration::from_millis(250), |nb| {
                        nb.cursor.sequence > before_seq
                    })?;
                }
            }
            "help" => {
                self.emit_command_lines(
                    screen,
                    vec![
                        Line::raw(
                            "Ctrl+Enter / Ctrl+J  Run · Ctrl+C  Interrupt · Ctrl+D  Navigate · Ctrl+G  REPL/Overview · /  Palette",
                        ),
                        Line::raw(
                            "Cells: j/k Select · Enter Edit · a/b Below/Above · J/K Move · c Dup · m/y/s Md/Code/SQL · x Clear · dd Delete",
                        ),
                        Line::raw(
                            "Palette: /run /all /above /below /restart /clear /md /code /sql /connect /connections /schema /save-clean /overview /quit",
                        ),
                        Line::raw(
                            ":w [path]  Save · :w-clean  Save source-only · :w!  Overwrite · :wq  Save & quit · :q  Quit · :q!  Force quit",
                        ),
                        Line::raw(
                            ":connect <name>  Set SQL connection · :connections  List connections · :schema [table]  Inspect schema",
                        ),
                        Line::raw(":e path  Open · :new  New notebook · :recent  Recent notebooks"),
                        Line::raw(
                            ":queue  Waiting runs · :resume  Resume after failure · :history  All runs",
                        ),
                        Line::raw(":resolve current|cancel  Review a changed cell"),
                        Line::raw(
                            ":cancel #N  Cancel a waiting run · :keep #N  Keep a scratch result",
                        ),
                        Line::raw(":draft  Open recovered edits · :discard  Discard local edits"),
                        Line::raw(
                            ":ours  Keep my edits · :theirs  Use latest code · :keep  Copy edits to a new cell",
                        ),
                    ],
                )?;
            }
            _ => bail!("Unknown command :{name}. Use :help or /help."),
        }
        Ok(false)
    }

    pub(super) fn recall_cell(&mut self, up: bool) -> bool {
        if self.draft().is_some() {
            return false;
        }
        let source = self.editor.source();
        let cursor = self.editor.cursor().min(source.len());
        let insert = self.editor.mode() == Mode::Insert;
        if up {
            if source[..cursor].contains('\n') || self.cells.is_empty() {
                return false;
            }
            let next_pos = match &self.target {
                None => self.cells.len() - 1,
                Some(target) => {
                    let Some(pos) = self.cells.iter().position(|c| c.id == target.id) else {
                        return false;
                    };
                    if pos == 0 {
                        return false;
                    }
                    pos - 1
                }
            };
            let cell = Target::from(&self.cells[next_pos]);
            self.activate(Some(cell), insert, None);
            self.editor.position(0, insert);
            return true;
        }
        if source[cursor..].contains('\n') {
            return false;
        }
        let Some(target) = &self.target else {
            return false;
        };
        let Some(pos) = self.cells.iter().position(|c| c.id == target.id) else {
            return false;
        };
        if pos + 1 < self.cells.len() {
            let cell = Target::from(&self.cells[pos + 1]);
            let end = cell.base.len();
            self.activate(Some(cell), insert, None);
            self.editor.position(end, insert);
        } else {
            self.activate(None, insert, None);
        }
        true
    }

    pub(super) fn key(&mut self, key: KeyEvent, screen: &mut InlineScreen) -> Result<KeyResult> {
        if key.kind == KeyEventKind::Release {
            return Ok(KeyResult {
                exit: false,
                redraw: false,
            });
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if matches!(self.focus, Focus::Input) && self.editor.prompt().is_some() {
            self.editor.key(key)?;
            return Ok(KeyResult {
                exit: false,
                redraw: true,
            });
        }
        if ctrl
            && key.code == KeyCode::Char('c')
            && !matches!(self.focus, Focus::Command(..) | Focus::Palette { .. })
        {
            if let Some(id) = self.state.active.clone() {
                self.request(Request::Interrupt { id })?;
                self.clear_stdin_focus();
                self.notice = "Interrupt requested".into();
            } else if self.require_close().is_ok() {
                return Ok(KeyResult {
                    exit: true,
                    redraw: false,
                });
            } else {
                self.notice = "Use :w to save or :q! to close".into();
            }
            return Ok(KeyResult {
                exit: false,
                redraw: true,
            });
        }

        if self.view_mode == ViewMode::Overview
            && !self.overview_output.is_empty()
            && key.code == KeyCode::Esc
            && !matches!(
                self.focus,
                Focus::Command(..) | Focus::Palette { .. } | Focus::Stdin { .. }
            )
        {
            self.overview_output.clear();
            return Ok(KeyResult {
                exit: false,
                redraw: true,
            });
        }
        if ctrl
            && key.code == KeyCode::Char('g')
            && !matches!(
                self.focus,
                Focus::Command(..)
                    | Focus::Palette { .. }
                    | Focus::Stdin { .. }
                    | Focus::Recent { .. }
                    | Focus::Recovery
            )
        {
            self.toggle_view(screen)?;
            return Ok(KeyResult {
                exit: false,
                redraw: true,
            });
        }

        self.notice.clear();
        if self.view_mode == ViewMode::Overview
            && !matches!(self.focus, Focus::Command(..) | Focus::Palette { .. })
        {
            self.overview_output.clear();
        }
        let focus = std::mem::replace(&mut self.focus, Focus::Input);
        let exit = match focus {
            Focus::Input => {
                match (key.code, ctrl, self.editor.mode()) {
                    (KeyCode::Enter | KeyCode::Char('j'), true, _) => {
                        if let Some(cell_id) = self.publish(true, screen)? {
                            if self.view_mode == ViewMode::Overview {
                                self.navigate(Some(cell_id));
                            } else {
                                self.activate(None, true, None);
                            }
                        }
                    }
                    (KeyCode::Enter, false, Mode::Normal)
                        if self.active_kind() == CellKind::Markdown =>
                    {
                        if let Some(cell_id) = self.publish(true, screen)? {
                            if self.view_mode == ViewMode::Overview {
                                self.navigate(Some(cell_id));
                            } else {
                                self.activate(None, true, None);
                            }
                        }
                    }
                    (KeyCode::Char('p'), true, _) => {
                        self.focus = Focus::Input;
                        self.open_palette();
                    }
                    (KeyCode::Char('/'), false, Mode::Insert)
                        if self.editor.source().is_empty() =>
                    {
                        self.focus = Focus::Input;
                        self.open_palette();
                    }
                    (KeyCode::Char('d'), true, Mode::Normal) => {
                        let id = self.publish(false, screen)?;
                        self.navigate(id);
                    }
                    (KeyCode::Esc, false, Mode::Normal) if self.view_mode == ViewMode::Overview => {
                        let id = self.publish(false, screen)?;
                        self.navigate(id);
                    }
                    (KeyCode::Char(':'), false, Mode::Normal) => {
                        self.open_command();
                    }
                    (KeyCode::Up, false, Mode::Insert | Mode::Normal) => {
                        if !self.recall_cell(true) {
                            self.editor.key(key)?;
                        }
                    }
                    (KeyCode::Down, false, Mode::Insert | Mode::Normal) => {
                        if !self.recall_cell(false) {
                            self.editor.key(key)?;
                        }
                    }
                    _ => self.editor.key(key)?,
                }
                false
            }
            Focus::Cells { id, deleting } => {
                self.focus = Focus::Cells {
                    id: id.clone(),
                    deleting: false,
                };
                let at = id
                    .as_ref()
                    .and_then(|id| self.cells.iter().position(|c| c.id == *id));
                match (key.code, ctrl) {
                    (KeyCode::Char(':'), false) => self.open_command(),
                    (KeyCode::Char('/'), false) | (KeyCode::Char('p'), true) => {
                        self.open_palette();
                    }
                    (KeyCode::Enter | KeyCode::Char('j'), true) => {
                        self.publish(true, screen)?;
                    }
                    (KeyCode::Enter, false) => {
                        self.activate(self.target.clone(), id.is_none(), None);
                    }
                    (KeyCode::Char('a' | 'b'), false) => {
                        let after = usize::from(key.code == KeyCode::Char('a'));
                        self.activate(None, true, Some(at.map_or(0, |index| index + after)));
                    }
                    (KeyCode::Up | KeyCode::Down | KeyCode::Char('j' | 'k' | 'g' | 'G'), false) => {
                        let last = self.cells.len().saturating_sub(1);
                        let next = match key.code {
                            KeyCode::Up | KeyCode::Char('k') => {
                                at.unwrap_or(last).saturating_sub(1)
                            }
                            KeyCode::Char('g') => 0,
                            KeyCode::Char('G') => last,
                            _ => at.map_or(0, |index| (index + 1).min(last)),
                        };
                        self.navigate(self.cells.get(next).map(|cell| cell.id.clone()));
                    }
                    (KeyCode::Char('J'), false) => {
                        self.move_current_cell(MoveTarget::Down, screen)?;
                    }
                    (KeyCode::Char('K'), false) => {
                        self.move_current_cell(MoveTarget::Up, screen)?;
                    }
                    (KeyCode::Char('c'), false) => {
                        self.duplicate_current_cell(screen)?;
                    }
                    (KeyCode::Char('m'), false) => {
                        self.set_cell_kind(CellKind::Markdown, screen)?;
                    }
                    (KeyCode::Char('y'), false) => {
                        self.set_cell_kind(CellKind::Code, screen)?;
                    }
                    (KeyCode::Char('s'), false) => {
                        self.set_cell_kind(CellKind::Sql, screen)?;
                    }
                    (KeyCode::Char('x'), false) => {
                        if let Some(cell) = self.current_cell_for_op() {
                            self.clear_outputs(Some(cell.id), screen)?;
                        }
                    }
                    (KeyCode::Char('d'), false) if deleting => {
                        self.delete_current_cell(screen)?;
                    }
                    (KeyCode::Char('d'), false) => {
                        self.focus = Focus::Cells { id, deleting: true };
                    }
                    (KeyCode::Char('i'), false) => self.activate(None, true, None),
                    (KeyCode::Esc, false) if self.view_mode == ViewMode::Repl => {
                        self.activate(None, true, None);
                    }
                    _ => {}
                }
                false
            }
            Focus::Command(mut command, previous) => {
                match key.code {
                    KeyCode::Esc | KeyCode::Char('c') if key.code == KeyCode::Esc || ctrl => {
                        self.focus = *previous;
                        return Ok(KeyResult {
                            exit: false,
                            redraw: true,
                        });
                    }
                    KeyCode::Enter => {
                        self.focus = *previous;
                        return self
                            .command(command, screen)
                            .map(|exit| KeyResult { exit, redraw: true });
                    }
                    KeyCode::Backspace => {
                        command.pop();
                    }
                    KeyCode::Char(character) if !ctrl => command.push(character),
                    _ => {}
                }
                self.focus = Focus::Command(command, previous);
                false
            }
            Focus::Palette {
                mut query,
                mut selected,
                previous,
            } => {
                match key.code {
                    KeyCode::Esc => {
                        self.focus = *previous;
                        return Ok(KeyResult {
                            exit: false,
                            redraw: true,
                        });
                    }
                    KeyCode::Char('c') if ctrl => {
                        self.focus = *previous;
                        return Ok(KeyResult {
                            exit: false,
                            redraw: true,
                        });
                    }
                    KeyCode::Backspace => {
                        if query.is_empty() {
                            self.focus = *previous;
                            return Ok(KeyResult {
                                exit: false,
                                redraw: true,
                            });
                        }
                        query.pop();
                        selected = 0;
                    }
                    KeyCode::Up => {
                        selected = selected.saturating_sub(1);
                    }
                    KeyCode::Char('k' | 'p') if ctrl => {
                        selected = selected.saturating_sub(1);
                    }
                    KeyCode::Down => {
                        let count = palette::filter_commands(&query).len();
                        if count > 0 {
                            selected = (selected + 1).min(count - 1);
                        }
                    }
                    KeyCode::Char('j' | 'n') if ctrl => {
                        let count = palette::filter_commands(&query).len();
                        if count > 0 {
                            selected = (selected + 1).min(count - 1);
                        }
                    }
                    KeyCode::Enter | KeyCode::Tab => {
                        let matches = palette::filter_commands(&query);
                        self.focus = *previous;
                        if matches.is_empty() {
                            self.notice = format!("Unknown command /{query}. Use /help.");
                            return Ok(KeyResult {
                                exit: false,
                                redraw: true,
                            });
                        }
                        let entry = matches[selected.min(matches.len() - 1)];
                        let (_, arg) = palette::split_query(&query);
                        return self
                            .run_palette_command(entry.command, arg, &query, screen)
                            .map(|exit| KeyResult { exit, redraw: true });
                    }
                    KeyCode::Char(character) if !ctrl => {
                        query.push(character);
                        selected = 0;
                    }
                    _ => {}
                }
                self.focus = Focus::Palette {
                    query,
                    selected,
                    previous,
                };
                false
            }
            Focus::Stdin {
                run,
                sequence,
                prompt,
                password,
                input,
                previous,
            } => {
                return self
                    .handle_stdin_key(key, run, sequence, prompt, password, input, previous);
            }
            Focus::Recent { paths, mut index } => {
                match key.code {
                    KeyCode::Esc => {
                        return Ok(KeyResult {
                            exit: false,
                            redraw: true,
                        });
                    }
                    KeyCode::Up | KeyCode::Char('k') => index = index.saturating_sub(1),
                    KeyCode::Down | KeyCode::Char('j') => index = (index + 1).min(paths.len() - 1),
                    KeyCode::Enter => {
                        self.drain_stream(screen)?;
                        self.require_close()?;
                        let mut notebook = Self::open(Some(&paths[index]), None)?;
                        notebook.has_scrollback = self.has_scrollback;
                        notebook.view_mode = self.view_mode;
                        notebook.default_sql_connection = self.default_sql_connection.clone();
                        if notebook.view_mode == ViewMode::Overview {
                            notebook.refresh_missing_cell_previews();
                            notebook.navigate(notebook.cells.last().map(|c| c.id.clone()));
                        } else {
                            notebook.show_existing(screen)?;
                        }
                        std::mem::swap(self, &mut notebook);
                        return Ok(KeyResult {
                            exit: false,
                            redraw: true,
                        });
                    }
                    _ => {}
                }
                self.focus = Focus::Recent { paths, index };
                false
            }
            Focus::Recovery => {
                let restore = match key.code {
                    KeyCode::Char('y') => true,
                    KeyCode::Char('n') => false,
                    KeyCode::Esc => {
                        return Ok(KeyResult {
                            exit: true,
                            redraw: false,
                        });
                    }
                    _ => {
                        self.focus = Focus::Recovery;
                        return Ok(KeyResult {
                            exit: false,
                            redraw: false,
                        });
                    }
                };
                let before_seq = self.cursor.sequence;
                self.request(Request::Recover { restore })?;
                self.sync_stream_until(screen, Duration::from_millis(400), |nb| {
                    nb.cursor.sequence > before_seq && !nb.state.recovery_available
                })?;
                if restore && !self.state.recovered_drafts.is_empty() {
                    self.activate_recovered()?;
                } else if restore {
                    self.notice = "Recovered notebook".into();
                }
                self.show_existing(screen)?;
                if restore && !self.state.unknown_runs.is_empty() {
                    self.emit_lines(
                        screen,
                        vec![Line::styled(
                            "A previous run has an unknown outcome. Use :history for details.",
                            style_warning(),
                        )],
                    )?;
                }
                false
            }
        };
        Ok(KeyResult { exit, redraw: true })
    }
}
