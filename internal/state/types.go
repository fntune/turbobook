package state

import (
	"github.com/fntune/turbobook/internal/buffer"
	"github.com/fntune/turbobook/internal/format"
	"github.com/fntune/turbobook/internal/vim"
)

// Screen represents the current screen.
type Screen string

const (
	ScreenSplash   Screen = "splash"
	ScreenNotebook Screen = "notebook"
)

// AppMode represents the current interaction mode within the notebook screen.
type AppMode string

const (
	ModeNavigation AppMode = "navigation"
	ModeEditor     AppMode = "editor"
	ModeCommand    AppMode = "command"
)

// CellState holds the state of a single notebook cell.
type CellState struct {
	ID      string
	Source  string
	Outputs []format.TbOutput
	Meta    format.CellMeta
	Buffer  *buffer.Buffer
}

// NotebookState holds the state of the notebook.
type NotebookState struct {
	Cells        []CellState
	FocusedIndex int
	Modified     bool
	FilePath     string
	Title        string
	// Created is the notebook's creation time from its .tb metadata, kept so
	// that saving does not reset it. Empty for a notebook not yet saved.
	Created string
}

// KernelState holds the state of the Python kernel connection.
type KernelState struct {
	Status          string
	ExecutingCellID string
	ExecCount       int
}

// UIState holds UI-related state.
type UIState struct {
	AppMode          AppMode
	CommandBuffer    string
	StatusMessage    string
	ExitPromptActive bool
	PendingD         bool
}

// SplashState holds the state of the splash screen.
type SplashState struct {
	RecentFiles   []format.RecentEntry
	SelectedIndex int
}

// AppState is the root state of the application.
type AppState struct {
	Screen   Screen
	Splash   SplashState
	Notebook NotebookState
	Vim      vim.VimState
	Kernel   KernelState
	UI       UIState
	TermRows int
	TermCols int
}

// EffectType identifies the kind of side effect a reducer produces.
type EffectType int

const (
	EffectNone EffectType = iota
	EffectExit
	EffectKernelExecute
	EffectKernelInterrupt
	EffectSave
	EffectLoad
)

// Effect describes a side effect to execute after a state transition.
type Effect struct {
	Type     EffectType
	FilePath string
	CellID   string
	Code     string
}

// ReducerResult holds the new state and any side effects.
type ReducerResult struct {
	State   AppState
	Effects []Effect
}
