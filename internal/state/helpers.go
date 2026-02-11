package state

import (
	"github.com/sour4bh/turbobook/internal/buffer"
	"github.com/sour4bh/turbobook/internal/format"
)

// NewCell creates a new empty CellState with a random UUID.
func NewCell() CellState {
	return CellFromTb(format.NewCell(""))
}

// CellFromTb converts a format.TbCell to a CellState.
func CellFromTb(cell format.TbCell) CellState {
	return CellState{
		ID:      cell.ID,
		Source:  cell.Source,
		Outputs: cell.Outputs,
		Meta:    cell.Meta,
		Buffer:  buffer.NewBuffer(cell.Source),
	}
}

// UpdateCell updates a cell by ID using fn. Sets modified=true. Returns the notebook unchanged if the cell is not found.
func UpdateCell(nb NotebookState, cellID string, fn func(CellState) CellState) NotebookState {
	idx := -1
	for i, c := range nb.Cells {
		if c.ID == cellID {
			idx = i
			break
		}
	}
	if idx == -1 {
		return nb
	}
	cells := make([]CellState, len(nb.Cells))
	copy(cells, nb.Cells)
	cells[idx] = fn(cells[idx])
	nb.Cells = cells
	nb.Modified = true
	return nb
}

// SyncCellSource updates the cell's source from its buffer text. No-op if unchanged.
func SyncCellSource(nb NotebookState, cellID string) NotebookState {
	var cell *CellState
	for i := range nb.Cells {
		if nb.Cells[i].ID == cellID {
			cell = &nb.Cells[i]
			break
		}
	}
	if cell == nil {
		return nb
	}
	text := cell.Buffer.Text()
	if text == cell.Source {
		return nb
	}
	return UpdateCell(nb, cellID, func(c CellState) CellState {
		c.Source = text
		return c
	})
}

// FocusedCell returns a pointer to the focused cell, or nil if out of bounds.
func FocusedCell(nb NotebookState) *CellState {
	if nb.FocusedIndex < 0 || nb.FocusedIndex >= len(nb.Cells) {
		return nil
	}
	return &nb.Cells[nb.FocusedIndex]
}
