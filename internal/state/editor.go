package state

import (
	"github.com/sour4bh/turbobook/internal/vim"
)

func reduceEditor(state AppState, ki keyInfo) ReducerResult {
	cell := FocusedCell(state.Notebook)
	if cell == nil {
		return ReducerResult{State: state, Effects: []Effect{effectNone}}
	}

	vimKey := toVimKeyEvent(ki)
	result := vim.HandleVimKey(state.Vim, vimKey, cell.Buffer)

	// Update cell buffer
	nb := UpdateCell(state.Notebook, cell.ID, func(c CellState) CellState {
		c.Buffer = result.Buffer
		return c
	})

	// Sync source from buffer
	text := result.Buffer.Text()
	if text != cell.Source {
		cells := make([]CellState, len(nb.Cells))
		copy(cells, nb.Cells)
		for i := range cells {
			if cells[i].ID == cell.ID {
				cells[i].Source = text
				break
			}
		}
		nb.Cells = cells
	} else {
		// No change to source: preserve original modified flag
		nb.Modified = state.Notebook.Modified
	}

	s := state
	s.Vim = result.Vim
	s.Notebook = nb
	effects := []Effect{}

	switch result.Action.Type {
	case vim.ActionEnterCommand:
		s.UI.AppMode = ModeCommand
		s.UI.CommandBuffer = ""

	case vim.ActionExecuteCell:
		syncedNb := SyncCellSource(s.Notebook, cell.ID)
		var syncedCell *CellState
		for i := range syncedNb.Cells {
			if syncedNb.Cells[i].ID == cell.ID {
				syncedCell = &syncedNb.Cells[i]
				break
			}
		}
		if syncedCell != nil && len(syncedCell.Source) > 0 {
			s.Notebook = syncedNb
			effects = append(effects, Effect{
				Type:   EffectKernelExecute,
				CellID: cell.ID,
				Code:   syncedCell.Source,
			})
		}

	case vim.ActionExitCell:
		s.Notebook = SyncCellSource(s.Notebook, cell.ID)
		s.UI.AppMode = ModeNavigation

	case vim.ActionModeChange:
		// Vim mode changed, no state machine action needed

	case vim.ActionSearchUpdate, vim.ActionSearchCommit, vim.ActionSearchCancel:
		// Search handled within vim layer

	case vim.ActionNone:
		// no-op
	}

	if len(effects) == 0 {
		effects = append(effects, effectNone)
	}
	return ReducerResult{State: s, Effects: effects}
}
