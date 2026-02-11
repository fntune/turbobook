package state

import (
	"github.com/sour4bh/turbobook/internal/format"
	"github.com/sour4bh/turbobook/internal/vim"
)

// NewAppState creates the initial application state with a splash screen and one empty cell.
func NewAppState() AppState {
	return AppState{
		Screen: ScreenSplash,
		Splash: SplashState{
			RecentFiles:   []format.RecentEntry{},
			SelectedIndex: 0,
		},
		Notebook: NotebookState{
			Cells:        []CellState{NewCell()},
			FocusedIndex: 0,
			Modified:     false,
		},
		Vim: vim.NewVimState(),
		Kernel: KernelState{
			Status: "disconnected",
		},
		UI: UIState{
			AppMode: ModeNavigation,
		},
		TermRows: 24,
		TermCols: 80,
	}
}
