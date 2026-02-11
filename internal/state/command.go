package state

import (
	"fmt"
	"strings"
)

func reduceCommand(state AppState, ki keyInfo) ReducerResult {
	k := ki.key

	// Escape or Ctrl+[: cancel command
	if k == "escape" || (k == "[" && ki.ctrl) {
		s := state
		s.UI.AppMode = ModeNavigation
		s.UI.CommandBuffer = ""
		s.UI.StatusMessage = ""
		return ReducerResult{State: s, Effects: []Effect{effectNone}}
	}

	// Backspace: delete last char
	if k == "backspace" {
		buf := state.UI.CommandBuffer
		if len(buf) == 0 {
			s := state
			s.UI.AppMode = ModeNavigation
			s.UI.CommandBuffer = ""
			return ReducerResult{State: s, Effects: []Effect{effectNone}}
		}
		s := state
		s.UI.CommandBuffer = buf[:len(buf)-1]
		if len(s.UI.CommandBuffer) == 0 {
			s.UI.AppMode = ModeNavigation
			return ReducerResult{State: s, Effects: []Effect{effectNone}}
		}
		return ReducerResult{State: s, Effects: []Effect{effectNone}}
	}

	// Enter: execute command
	if k == "enter" {
		return executeCommand(state, state.UI.CommandBuffer)
	}

	// Printable char: append to command buffer
	if ki.char != "" && len(ki.char) == 1 && !ki.ctrl {
		s := state
		s.UI.CommandBuffer = state.UI.CommandBuffer + ki.char
		return ReducerResult{State: s, Effects: []Effect{effectNone}}
	}

	return ReducerResult{State: state, Effects: []Effect{effectNone}}
}

func executeCommand(state AppState, cmd string) ReducerResult {
	parts := strings.Fields(strings.TrimSpace(cmd))
	command := ""
	if len(parts) > 0 {
		command = parts[0]
	}
	arg := ""
	if len(parts) > 1 {
		arg = strings.Join(parts[1:], " ")
	}

	baseUI := state.UI
	baseUI.AppMode = ModeNavigation
	baseUI.CommandBuffer = ""

	switch command {
	case "w":
		filePath := arg
		if filePath == "" {
			filePath = state.Notebook.FilePath
		}
		if filePath == "" {
			s := state
			s.UI = baseUI
			s.UI.StatusMessage = "No file name"
			return ReducerResult{State: s, Effects: []Effect{effectNone}}
		}
		cell := FocusedCell(state.Notebook)
		nb := state.Notebook
		if cell != nil {
			nb = SyncCellSource(nb, cell.ID)
		}
		nb.FilePath = filePath
		nb.Modified = false
		s := state
		s.Notebook = nb
		s.UI = baseUI
		s.UI.StatusMessage = fmt.Sprintf("Saved %s", filePath)
		return ReducerResult{State: s, Effects: []Effect{{Type: EffectSave, FilePath: filePath}}}

	case "q":
		if state.Notebook.Modified {
			s := state
			s.UI = baseUI
			s.UI.StatusMessage = "Unsaved changes (use :q! to force)"
			return ReducerResult{State: s, Effects: []Effect{effectNone}}
		}
		s := state
		s.UI = baseUI
		return ReducerResult{State: s, Effects: []Effect{{Type: EffectExit}}}

	case "q!":
		s := state
		s.UI = baseUI
		return ReducerResult{State: s, Effects: []Effect{{Type: EffectExit}}}

	case "wq":
		filePath := arg
		if filePath == "" {
			filePath = state.Notebook.FilePath
		}
		if filePath == "" {
			s := state
			s.UI = baseUI
			s.UI.StatusMessage = "No file name"
			return ReducerResult{State: s, Effects: []Effect{effectNone}}
		}
		cell := FocusedCell(state.Notebook)
		nb := state.Notebook
		if cell != nil {
			nb = SyncCellSource(nb, cell.ID)
		}
		nb.FilePath = filePath
		nb.Modified = false
		s := state
		s.Notebook = nb
		s.UI = baseUI
		return ReducerResult{State: s, Effects: []Effect{{Type: EffectSave, FilePath: filePath}, {Type: EffectExit}}}

	case "e":
		if arg == "" {
			s := state
			s.UI = baseUI
			s.UI.StatusMessage = "Filename required"
			return ReducerResult{State: s, Effects: []Effect{effectNone}}
		}
		s := state
		s.UI = baseUI
		return ReducerResult{State: s, Effects: []Effect{{Type: EffectLoad, FilePath: arg}}}

	case "new":
		s := state
		s.UI = baseUI
		s.Notebook = NotebookState{
			Cells:        []CellState{NewCell()},
			FocusedIndex: 0,
			Modified:     false,
		}
		return ReducerResult{State: s, Effects: []Effect{effectNone}}

	default:
		s := state
		s.UI = baseUI
		s.UI.StatusMessage = fmt.Sprintf("Unknown command: %s", command)
		return ReducerResult{State: s, Effects: []Effect{effectNone}}
	}
}
