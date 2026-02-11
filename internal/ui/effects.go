package ui

import (
	tea "github.com/charmbracelet/bubbletea"

	"github.com/sour4bh/turbobook/internal/format"
	"github.com/sour4bh/turbobook/internal/kernel"
	"github.com/sour4bh/turbobook/internal/state"
)

// effectsToCmds converts state effects into Bubble Tea commands.
// Save+Exit uses tea.Sequence to guarantee order (fixes the :wq race).
func effectsToCmds(effects []state.Effect, k *kernel.Client, s state.AppState) []tea.Cmd {
	var cmds []tea.Cmd
	hasSave := false
	hasExit := false
	var saveCmd tea.Cmd

	for _, eff := range effects {
		switch eff.Type {
		case state.EffectNone:
			// no-op

		case state.EffectExit:
			hasExit = true

		case state.EffectSave:
			hasSave = true
			filePath := eff.FilePath
			nb := s.Notebook
			saveCmd = func() tea.Msg {
				err := saveNotebook(nb, filePath)
				return saveCompleteMsg{err: err}
			}

		case state.EffectLoad:
			path := eff.FilePath
			cmds = append(cmds, func() tea.Msg {
				f, err := format.LoadTbFile(path)
				return loadCompleteMsg{file: f, path: path, err: err}
			})

		case state.EffectKernelExecute:
			cellID := eff.CellID
			code := eff.Code
			cmds = append(cmds, func() tea.Msg {
				_ = k.Execute(cellID, code)
				return nil
			})

		case state.EffectKernelInterrupt:
			cmds = append(cmds, func() tea.Msg {
				_ = k.Interrupt()
				return nil
			})
		}
	}

	// Save+Exit: use tea.Sequence to ensure save completes first
	if hasSave && hasExit {
		cmds = append(cmds, tea.Sequence(saveCmd, tea.Quit))
	} else if hasSave {
		cmds = append(cmds, saveCmd)
	} else if hasExit {
		cmds = append(cmds, tea.Quit)
	}

	return cmds
}

// saveNotebook builds a TbFile from state and saves it.
func saveNotebook(nb state.NotebookState, filePath string) error {
	cells := make([]format.TbCell, len(nb.Cells))
	for i, c := range nb.Cells {
		cells[i] = format.TbCell{
			ID:      c.ID,
			Source:  c.Source,
			Outputs: c.Outputs,
			Meta:    c.Meta,
		}
	}

	f := format.TbFile{
		Version: 1,
		Metadata: format.TbMetadata{
			Title: nb.Title,
		},
		Cells: cells,
	}

	return format.SaveTbFile(filePath, f)
}
