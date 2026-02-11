package state

import (
	"strings"

	"github.com/sour4bh/turbobook/internal/buffer"
	"github.com/sour4bh/turbobook/internal/vim"
)

func reduceNavigation(state AppState, ki keyInfo) ReducerResult {
	k := ki.key
	nb := state.Notebook
	cellCount := len(nb.Cells)

	// Reset pendingD on any non-d key
	if state.UI.PendingD && !(k == "d" && ki.char != "") {
		state.UI.PendingD = false
	}

	// Ctrl+Enter: execute focused cell (must be before plain Enter)
	if k == "enter" && ki.ctrl {
		cell := FocusedCell(nb)
		if cell != nil && strings.TrimSpace(cell.Source) != "" {
			return ReducerResult{
				State:   state,
				Effects: []Effect{{Type: EffectKernelExecute, CellID: cell.ID, Code: cell.Source}},
			}
		}
		return ReducerResult{State: state, Effects: []Effect{effectNone}}
	}

	// Enter: enter editor mode for focused cell
	if k == "enter" {
		cell := FocusedCell(nb)
		if cell != nil {
			s := state
			s.UI.AppMode = ModeEditor
			s.Vim = vim.NewVimState()
			s.Vim.Mode = vim.ModeNormal
			// Refresh the buffer from source
			cells := make([]CellState, len(nb.Cells))
			copy(cells, nb.Cells)
			cells[nb.FocusedIndex].Buffer = buffer.NewBuffer(cells[nb.FocusedIndex].Source)
			s.Notebook.Cells = cells
			return ReducerResult{State: s, Effects: []Effect{effectNone}}
		}
	}

	// j/down: move focus down
	if k == "j" || k == "down" {
		idx := nb.FocusedIndex + 1
		if idx >= cellCount {
			idx = cellCount - 1
		}
		s := state
		s.Notebook.FocusedIndex = idx
		return ReducerResult{State: s, Effects: []Effect{effectNone}}
	}

	// k/up: move focus up
	if k == "k" || k == "up" {
		idx := nb.FocusedIndex - 1
		if idx < 0 {
			idx = 0
		}
		s := state
		s.Notebook.FocusedIndex = idx
		return ReducerResult{State: s, Effects: []Effect{effectNone}}
	}

	// a: add cell below, enter editor
	if k == "a" && ki.char != "" {
		cell := NewCell()
		cells := make([]CellState, 0, len(nb.Cells)+1)
		cells = append(cells, nb.Cells[:nb.FocusedIndex+1]...)
		cells = append(cells, cell)
		cells = append(cells, nb.Cells[nb.FocusedIndex+1:]...)
		s := state
		s.Notebook.Cells = cells
		s.Notebook.FocusedIndex = nb.FocusedIndex + 1
		s.Notebook.Modified = true
		s.UI.AppMode = ModeEditor
		s.Vim = vim.NewVimState()
		s.Vim.Mode = vim.ModeInsert
		return ReducerResult{State: s, Effects: []Effect{effectNone}}
	}

	// b: add cell above, enter editor
	if k == "b" && ki.char != "" {
		cell := NewCell()
		cells := make([]CellState, 0, len(nb.Cells)+1)
		cells = append(cells, nb.Cells[:nb.FocusedIndex]...)
		cells = append(cells, cell)
		cells = append(cells, nb.Cells[nb.FocusedIndex:]...)
		s := state
		s.Notebook.Cells = cells
		// focusedIndex stays the same (new cell is at the old index)
		s.Notebook.Modified = true
		s.UI.AppMode = ModeEditor
		s.Vim = vim.NewVimState()
		s.Vim.Mode = vim.ModeInsert
		return ReducerResult{State: s, Effects: []Effect{effectNone}}
	}

	// dd: delete focused cell (requires double-press)
	if k == "d" && ki.char != "" {
		if !state.UI.PendingD {
			s := state
			s.UI.PendingD = true
			return ReducerResult{State: s, Effects: []Effect{effectNone}}
		}
		// Second d: delete
		if cellCount > 1 {
			cells := make([]CellState, 0, len(nb.Cells)-1)
			cells = append(cells, nb.Cells[:nb.FocusedIndex]...)
			cells = append(cells, nb.Cells[nb.FocusedIndex+1:]...)
			idx := nb.FocusedIndex
			if idx >= len(cells) {
				idx = len(cells) - 1
			}
			s := state
			s.Notebook.Cells = cells
			s.Notebook.FocusedIndex = idx
			s.Notebook.Modified = true
			s.UI.PendingD = false
			return ReducerResult{State: s, Effects: []Effect{effectNone}}
		}
		s := state
		s.UI.PendingD = false
		return ReducerResult{State: s, Effects: []Effect{effectNone}}
	}

	// :: enter command mode
	if k == ":" && ki.char != "" {
		s := state
		s.UI.AppMode = ModeCommand
		s.UI.CommandBuffer = ""
		return ReducerResult{State: s, Effects: []Effect{effectNone}}
	}

	return ReducerResult{State: state, Effects: []Effect{effectNone}}
}
