//! Interactive `/` slash command palette for notebook operations.
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

use super::visible_text;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PaletteCommand {
    Run,
    RunAll,
    RunAbove,
    RunBelow,
    Restart,
    Colab,
    DriveSync,
    ClearAll,
    ClearCell,
    Markdown,
    Code,
    Sql,
    Connect,
    Connections,
    Schema,
    NewBelow,
    NewAbove,
    Duplicate,
    Move,
    Delete,
    Save,
    SaveOverwrite,
    SaveClean,
    Export,
    ToggleView,
    Recent,
    History,
    Queue,
    Resume,
    Help,
    Quit,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct PaletteEntry {
    pub command: PaletteCommand,
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub args_hint: &'static str,
    pub description: &'static str,
    pub shortcut: &'static str,
}

pub(super) const COMMANDS: &[PaletteEntry] = &[
    PaletteEntry {
        command: PaletteCommand::Run,
        name: "run",
        aliases: &[],
        args_hint: "",
        description: "Run current cell (or render Markdown)",
        shortcut: "Ctrl+Enter",
    },
    PaletteEntry {
        command: PaletteCommand::RunAll,
        name: "all",
        aliases: &["run-all"],
        args_hint: "",
        description: "Run all code cells",
        shortcut: "",
    },
    PaletteEntry {
        command: PaletteCommand::RunAbove,
        name: "above",
        aliases: &["run-above"],
        args_hint: "",
        description: "Run code cells above current",
        shortcut: "",
    },
    PaletteEntry {
        command: PaletteCommand::RunBelow,
        name: "below",
        aliases: &["run-below"],
        args_hint: "",
        description: "Run current cell and cells below",
        shortcut: "",
    },
    PaletteEntry {
        command: PaletteCommand::Restart,
        name: "restart",
        aliases: &["restart-kernel"],
        args_hint: "[python]",
        description: "Restart Python kernel",
        shortcut: "",
    },
    PaletteEntry {
        command: PaletteCommand::Colab,
        name: "colab",
        aliases: &["gpu", "tpu"],
        args_hint: "[T4|L4|A100|H100|TPU|CPU|local]",
        description: "Switch kernel to Google Colab or local Python",
        shortcut: ":colab",
    },
    PaletteEntry {
        command: PaletteCommand::DriveSync,
        name: "drive-sync",
        aliases: &["sync"],
        args_hint: "[pull|force]",
        description: "Sync notebook with Google Drive",
        shortcut: ":drive-sync",
    },
    PaletteEntry {
        command: PaletteCommand::ClearAll,
        name: "clear",
        aliases: &["clear-all", "clear-outputs"],
        args_hint: "",
        description: "Clear all cell outputs",
        shortcut: "",
    },
    PaletteEntry {
        command: PaletteCommand::ClearCell,
        name: "clear-cell",
        aliases: &[],
        args_hint: "",
        description: "Clear current cell output",
        shortcut: "x",
    },
    PaletteEntry {
        command: PaletteCommand::Markdown,
        name: "md",
        aliases: &["markdown"],
        args_hint: "",
        description: "Switch cell to Markdown",
        shortcut: "m",
    },
    PaletteEntry {
        command: PaletteCommand::Code,
        name: "code",
        aliases: &["python"],
        args_hint: "",
        description: "Switch cell to Python code",
        shortcut: "y",
    },
    PaletteEntry {
        command: PaletteCommand::Sql,
        name: "sql",
        aliases: &["query"],
        args_hint: "[conn]",
        description: "Insert or toggle SQL cell",
        shortcut: "s",
    },
    PaletteEntry {
        command: PaletteCommand::Connect,
        name: "connect",
        aliases: &[],
        args_hint: "<name>",
        description: "Set default SQL connection",
        shortcut: ":connect",
    },
    PaletteEntry {
        command: PaletteCommand::Connections,
        name: "connections",
        aliases: &["conns"],
        args_hint: "",
        description: "List SQL connections",
        shortcut: ":connections",
    },
    PaletteEntry {
        command: PaletteCommand::Schema,
        name: "schema",
        aliases: &[],
        args_hint: "[table]",
        description: "Inspect SQL tables and columns",
        shortcut: ":schema",
    },
    PaletteEntry {
        command: PaletteCommand::NewBelow,
        name: "new",
        aliases: &["below-new", "add"],
        args_hint: "",
        description: "Insert new cell below",
        shortcut: "a",
    },
    PaletteEntry {
        command: PaletteCommand::NewAbove,
        name: "above-new",
        aliases: &["insert-above"],
        args_hint: "",
        description: "Insert new cell above",
        shortcut: "b",
    },
    PaletteEntry {
        command: PaletteCommand::Duplicate,
        name: "dup",
        aliases: &["duplicate"],
        args_hint: "",
        description: "Duplicate current cell",
        shortcut: "c",
    },
    PaletteEntry {
        command: PaletteCommand::Move,
        name: "move",
        aliases: &["move-up", "move-down"],
        args_hint: "up|down|N",
        description: "Move current cell up, down, or to #N",
        shortcut: "J/K",
    },
    PaletteEntry {
        command: PaletteCommand::Delete,
        name: "delete",
        aliases: &["del", "rm"],
        args_hint: "",
        description: "Delete current cell",
        shortcut: "dd",
    },
    PaletteEntry {
        command: PaletteCommand::Save,
        name: "save",
        aliases: &["w"],
        args_hint: "[path]",
        description: "Save notebook",
        shortcut: ":w",
    },
    PaletteEntry {
        command: PaletteCommand::SaveOverwrite,
        name: "save!",
        aliases: &["w!"],
        args_hint: "[path]",
        description: "Save notebook (overwrite destination)",
        shortcut: ":w!",
    },
    PaletteEntry {
        command: PaletteCommand::SaveClean,
        name: "save-clean",
        aliases: &["w-clean", "clean"],
        args_hint: "[path]",
        description: "Save notebook without outputs",
        shortcut: ":w-clean",
    },
    PaletteEntry {
        command: PaletteCommand::Export,
        name: "export",
        aliases: &["ipynb"],
        args_hint: "[path.ipynb]",
        description: "Export notebook to .ipynb",
        shortcut: "",
    },
    PaletteEntry {
        command: PaletteCommand::ToggleView,
        name: "overview",
        aliases: &["repl", "view"],
        args_hint: "",
        description: "Toggle REPL and full-notebook overview",
        shortcut: "Ctrl+G",
    },
    PaletteEntry {
        command: PaletteCommand::Recent,
        name: "recent",
        aliases: &[],
        args_hint: "",
        description: "Open a recent notebook",
        shortcut: ":recent",
    },
    PaletteEntry {
        command: PaletteCommand::History,
        name: "history",
        aliases: &[],
        args_hint: "",
        description: "Print session run history",
        shortcut: ":history",
    },
    PaletteEntry {
        command: PaletteCommand::Queue,
        name: "queue",
        aliases: &[],
        args_hint: "",
        description: "Show active and queued runs",
        shortcut: ":queue",
    },
    PaletteEntry {
        command: PaletteCommand::Resume,
        name: "resume",
        aliases: &[],
        args_hint: "",
        description: "Resume paused execution queue",
        shortcut: ":resume",
    },
    PaletteEntry {
        command: PaletteCommand::Help,
        name: "help",
        aliases: &["?"],
        args_hint: "",
        description: "Show shortcuts and commands",
        shortcut: ":help",
    },
    PaletteEntry {
        command: PaletteCommand::Quit,
        name: "quit",
        aliases: &["q", "exit"],
        args_hint: "",
        description: "Quit Turbobook",
        shortcut: ":q",
    },
];

pub(super) const MAX_VISIBLE_ROWS: usize = 8;

/// Split a palette query into `(command_head, argument)`.
pub(super) fn split_query(query: &str) -> (&str, &str) {
    let trimmed = query.trim_start().trim_start_matches('/');
    match trimmed.split_once(char::is_whitespace) {
        Some((head, arg)) => (head, arg.trim()),
        None => (trimmed, ""),
    }
}

/// Filter and rank commands by prefix/substring match against `query`.
pub(super) fn filter_commands(query: &str) -> Vec<&'static PaletteEntry> {
    let (head, _) = split_query(query);
    if head.is_empty() {
        return COMMANDS.iter().collect();
    }
    let needle = head.to_ascii_lowercase();
    let mut ranked: Vec<(u8, usize, &'static PaletteEntry)> = Vec::new();

    for (order, entry) in COMMANDS.iter().enumerate() {
        let name = entry.name.to_ascii_lowercase();
        let rank = if name == needle {
            Some(0)
        } else if entry
            .aliases
            .iter()
            .any(|alias| alias.eq_ignore_ascii_case(&needle))
        {
            Some(1)
        } else if name.starts_with(&needle) {
            Some(2)
        } else if entry
            .aliases
            .iter()
            .any(|alias| alias.to_ascii_lowercase().starts_with(&needle))
        {
            Some(3)
        } else if name.contains(&needle)
            || entry
                .aliases
                .iter()
                .any(|alias| alias.to_ascii_lowercase().contains(&needle))
        {
            Some(4)
        } else if entry.description.to_ascii_lowercase().contains(&needle) {
            Some(5)
        } else {
            None
        };
        if let Some(rank) = rank {
            ranked.push((rank, order, entry));
        }
    }

    ranked.sort_by_key(|(rank, order, _)| (*rank, *order));
    ranked.into_iter().map(|(_, _, entry)| entry).collect()
}

/// Render the filtered command rows for the inline palette.
pub(super) fn render_rows(
    matches: &[&'static PaletteEntry],
    selected: usize,
    max_rows: usize,
    width: u16,
    colored: bool,
) -> Vec<Line<'static>> {
    let dim = if colored {
        Style::new().fg(Color::DarkGray)
    } else {
        Style::new().add_modifier(Modifier::DIM)
    };
    if matches.is_empty() {
        return vec![Line::styled("  No matching commands", dim)];
    }

    let visible = matches.len().min(max_rows.max(1));
    let selected = selected.min(matches.len() - 1);
    let start = selected.saturating_sub(visible.saturating_sub(1));

    let selected_cmd = if colored {
        Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
    } else {
        Style::new().add_modifier(Modifier::BOLD | Modifier::REVERSED)
    };
    let normal_cmd = if colored {
        Style::new().fg(Color::Cyan)
    } else {
        Style::new().add_modifier(Modifier::BOLD)
    };
    let selected_desc = if colored {
        Style::new().add_modifier(Modifier::BOLD)
    } else {
        Style::new()
    };

    let width = usize::from(width);
    matches
        .iter()
        .enumerate()
        .skip(start)
        .take(visible)
        .map(|(index, entry)| {
            let active = index == selected;
            let marker = if active { "› " } else { "  " };
            let cmd_label = if entry.args_hint.is_empty() {
                format!("/{}", entry.name)
            } else {
                format!("/{} {}", entry.name, entry.args_hint)
            };
            let padded = format!("{cmd_label:<18}");
            let mut spans = vec![
                Span::styled(marker, if active { selected_cmd } else { dim }),
                Span::styled(
                    visible_text(&padded),
                    if active { selected_cmd } else { normal_cmd },
                ),
                Span::styled(" ", Style::default()),
                Span::styled(
                    visible_text(entry.description),
                    if active { selected_desc } else { dim },
                ),
            ];
            if !entry.shortcut.is_empty() && width >= 62 {
                spans.push(Span::styled(format!("  [{}]", entry.shortcut), dim));
            }
            Line::from(spans)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_by_exact_prefix_alias_and_substring() {
        let all = filter_commands("");
        assert_eq!(all.len(), COMMANDS.len());

        let md = filter_commands("md");
        assert_eq!(md[0].command, PaletteCommand::Markdown);

        let markdown_alias = filter_commands("markdown");
        assert_eq!(markdown_alias[0].command, PaletteCommand::Markdown);

        let run_all = filter_commands("run-all");
        assert_eq!(run_all[0].command, PaletteCommand::RunAll);

        let save_bang = filter_commands("save! /tmp/out.tb");
        assert_eq!(save_bang[0].command, PaletteCommand::SaveOverwrite);
        assert_eq!(split_query("save! /tmp/out.tb"), ("save!", "/tmp/out.tb"));

        let kernel = filter_commands("kernel");
        assert!(kernel.iter().any(|e| e.command == PaletteCommand::Restart));
    }

    #[test]
    fn required_slash_commands_are_all_present() {
        for name in [
            "run",
            "all",
            "above",
            "below",
            "restart",
            "clear",
            "clear-cell",
            "md",
            "code",
            "sql",
            "connect",
            "connections",
            "schema",
            "new",
            "above-new",
            "dup",
            "move",
            "delete",
            "save",
            "save!",
            "save-clean",
            "export",
            "overview",
            "help",
            "quit",
        ] {
            let matches = filter_commands(name);
            assert!(
                !matches.is_empty() && matches[0].name == name,
                "expected /{name} as top match"
            );
        }
    }
}
