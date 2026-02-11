package ui

import (
	"fmt"
	"strings"

	"github.com/charmbracelet/lipgloss"

	"github.com/sour4bh/turbobook/internal/format"
	"github.com/sour4bh/turbobook/internal/state"
	"github.com/sour4bh/turbobook/internal/vim"
)

func renderNotebook(s state.AppState, viewportTop int) string {
	availHeight := s.TermRows - 2 // reserve status bar + command line
	if availHeight < 1 {
		availHeight = 1
	}

	// Render all cells and collect lines
	var allLines []string
	for i, cell := range s.Notebook.Cells {
		focused := i == s.Notebook.FocusedIndex
		cellLines := renderCell(cell, i, focused, s)
		allLines = append(allLines, cellLines...)
	}

	// Apply viewport
	if viewportTop > len(allLines) {
		viewportTop = len(allLines)
	}
	visible := allLines[viewportTop:]
	if len(visible) > availHeight {
		visible = visible[:availHeight]
	}

	// Pad to fill available height
	for len(visible) < availHeight {
		visible = append(visible, "")
	}

	body := strings.Join(visible, "\n")
	statusBar := renderStatusBar(s)
	cmdLine := renderCommandLine(s)

	return body + "\n" + statusBar + "\n" + cmdLine
}

func renderCell(cell state.CellState, index int, focused bool, s state.AppState) []string {
	var lines []string

	// Cell header/border
	borderStyle := cellBorderNormal
	if focused {
		borderStyle = cellBorderFocused
	}

	cellNum := fmt.Sprintf("[%d]", index+1)
	busyIndicator := ""
	if s.Kernel.ExecutingCellID == cell.ID {
		busyIndicator = cellBusyStyle.Render(" ●")
	}
	header := borderStyle.Render("─── ") + cellNumberStyle.Render(cellNum) + busyIndicator
	lines = append(lines, header)

	// Source code
	isEditing := focused && s.UI.AppMode == state.ModeEditor
	sourceLines := renderSource(cell, isEditing, s)
	lines = append(lines, sourceLines...)

	// Outputs
	if len(cell.Outputs) > 0 {
		lines = append(lines, borderStyle.Render("───"))
		for _, out := range cell.Outputs {
			outLines := renderOutput(out)
			lines = append(lines, outLines...)
		}
	}

	return lines
}

func renderSource(cell state.CellState, isEditing bool, s state.AppState) []string {
	buf := cell.Buffer
	var lines []string

	for i, line := range buf.Lines {
		prefix := "  "
		rendered := line

		if isEditing {
			// Show cursor position
			if i == buf.Cursor.Line {
				col := buf.Cursor.Col
				if col > len(line) {
					col = len(line)
				}

				// Highlight cursor position
				if s.Vim.Mode == vim.ModeInsert {
					// Insert mode: thin cursor (between chars)
					before := line[:col]
					after := line[col:]
					rendered = before + lipgloss.NewStyle().Background(colorCursorBg).Render("▏") + after
				} else if col < len(line) {
					// Normal/visual: block cursor on char
					before := line[:col]
					char := string(line[col])
					after := line[col+1:]
					rendered = before + lipgloss.NewStyle().Background(colorCursorBg).Foreground(colorWhite).Render(char) + after
				} else {
					// Cursor at end of line
					rendered = line + lipgloss.NewStyle().Background(colorCursorBg).Render(" ")
				}
			}

			// Visual selection highlighting
			if s.Vim.Mode == vim.ModeVisual || s.Vim.Mode == vim.ModeVisualLine {
				// Simple approach: just indicate the mode, selection rendering is complex
				// Full selection rendering would need anchor + cursor range highlighting
			}
		}

		lines = append(lines, prefix+rendered)
	}

	return lines
}

func renderOutput(out format.TbOutput) []string {
	var lines []string
	prefix := "  "

	switch out.Type {
	case "stdout":
		for _, line := range strings.Split(out.Text, "\n") {
			lines = append(lines, prefix+cellOutputStyle.Render(line))
		}
	case "stderr":
		for _, line := range strings.Split(out.Text, "\n") {
			lines = append(lines, prefix+cellErrorStyle.Render(line))
		}
	case "execute_result":
		text := out.Text
		if text == "" {
			if t, ok := out.Data["text/plain"]; ok {
				text = t
			}
		}
		for _, line := range strings.Split(text, "\n") {
			lines = append(lines, prefix+cellOutputStyle.Render(line))
		}
	case "error":
		text := out.Text
		for _, line := range strings.Split(text, "\n") {
			lines = append(lines, prefix+cellErrorStyle.Render(line))
		}
		for _, tbLine := range out.Traceback {
			lines = append(lines, prefix+cellErrorStyle.Render(tbLine))
		}
	default:
		if out.Text != "" {
			for _, line := range strings.Split(out.Text, "\n") {
				lines = append(lines, prefix+cellOutputStyle.Render(line))
			}
		}
	}

	return lines
}

func renderStatusBar(s state.AppState) string {
	width := s.TermCols

	// Mode indicator
	var modeStr string
	if s.UI.AppMode == state.ModeEditor {
		switch s.Vim.Mode {
		case vim.ModeInsert:
			modeStr = statusModeInsert.Render(" INSERT ")
		case vim.ModeVisual:
			modeStr = statusModeVisual.Render(" VISUAL ")
		case vim.ModeVisualLine:
			modeStr = statusModeVisual.Render(" V-LINE ")
		case vim.ModeSearch:
			modeStr = statusModeSearch.Render(" SEARCH ")
		default:
			modeStr = statusModeNormal.Render(" NORMAL ")
		}
	} else if s.UI.AppMode == state.ModeCommand {
		modeStr = statusModeCommand.Render(" COMMAND ")
	} else {
		modeStr = statusModeNormal.Render(" NAV ")
	}

	// File info
	fileInfo := "untitled"
	if s.Notebook.FilePath != "" {
		fileInfo = s.Notebook.FilePath
	}
	if s.Notebook.Modified {
		fileInfo += " [+]"
	}

	// Kernel status
	kernelStr := ""
	switch s.Kernel.Status {
	case "ready":
		kernelStr = lipgloss.NewStyle().Foreground(colorGreen).Render("●")
	case "busy":
		kernelStr = lipgloss.NewStyle().Foreground(colorYellow).Render("●")
	default:
		kernelStr = lipgloss.NewStyle().Foreground(colorRed).Render("○")
	}

	// Cell position
	cellPos := fmt.Sprintf(" %d/%d ", s.Notebook.FocusedIndex+1, len(s.Notebook.Cells))

	// Assemble status bar
	left := modeStr + " " + statusBarStyle.Render(fileInfo)
	right := kernelStr + statusBarStyle.Render(cellPos)
	gap := width - lipgloss.Width(left) - lipgloss.Width(right)
	if gap < 0 {
		gap = 0
	}
	fill := statusBarStyle.Render(strings.Repeat(" ", gap))

	return left + fill + right
}

func renderCommandLine(s state.AppState) string {
	if s.UI.ExitPromptActive {
		return exitPromptStyle.Render("Save changes? (y)es (n)o (c)ancel")
	}

	if s.UI.AppMode == state.ModeCommand {
		return commandPromptStyle.Render(":") + s.UI.CommandBuffer + lipgloss.NewStyle().Background(colorCursorBg).Render(" ")
	}

	if s.Vim.Mode == vim.ModeSearch {
		prefix := "/"
		if s.Vim.SearchDir == "backward" {
			prefix = "?"
		}
		return commandPromptStyle.Render(prefix) + s.Vim.SearchBuf + lipgloss.NewStyle().Background(colorCursorBg).Render(" ")
	}

	if s.UI.StatusMessage != "" {
		return s.UI.StatusMessage
	}

	return ""
}
