package state

import (
	"strings"
	"testing"

	tea "github.com/charmbracelet/bubbletea"
	"github.com/sour4bh/turbobook/internal/buffer"
	"github.com/sour4bh/turbobook/internal/format"
	"github.com/sour4bh/turbobook/internal/vim"
)

// notebookState creates a state on the notebook screen with optional overrides.
func notebookState(overrides ...func(*AppState)) AppState {
	s := NewAppState()
	s.Screen = ScreenNotebook
	for _, f := range overrides {
		f(&s)
	}
	return s
}

// key helpers

func runeKey(r rune) tea.KeyMsg {
	return tea.KeyMsg{Type: tea.KeyRunes, Runes: []rune{r}}
}

func enterKey() tea.KeyMsg {
	return tea.KeyMsg{Type: tea.KeyEnter}
}

func escapeKey() tea.KeyMsg {
	return tea.KeyMsg{Type: tea.KeyEscape}
}

func backspaceKey() tea.KeyMsg {
	return tea.KeyMsg{Type: tea.KeyBackspace}
}

func ctrlCKey() tea.KeyMsg {
	return tea.KeyMsg{Type: tea.KeyCtrlC}
}

func ctrlDKey() tea.KeyMsg {
	return tea.KeyMsg{Type: tea.KeyCtrlD}
}

// Ctrl+Enter mapped to Ctrl+J (LF) in our key parser.
func ctrlEnterKey() tea.KeyMsg {
	return tea.KeyMsg{Type: tea.KeyCtrlJ}
}

func downKey() tea.KeyMsg {
	return tea.KeyMsg{Type: tea.KeyDown}
}

func upKey() tea.KeyMsg {
	return tea.KeyMsg{Type: tea.KeyUp}
}

// hasEffect checks if the effects slice contains an effect with the given type.
func hasEffect(effects []Effect, t EffectType) bool {
	for _, e := range effects {
		if e.Type == t {
			return true
		}
	}
	return false
}

// findEffect returns the first effect with the given type, or nil.
func findEffect(effects []Effect, t EffectType) *Effect {
	for i := range effects {
		if effects[i].Type == t {
			return &effects[i]
		}
	}
	return nil
}

// --- Splash screen ---

func TestSplash_NCreatesNewNotebook(t *testing.T) {
	state := NewAppState()
	res := ReduceKey(state, runeKey('n'))
	if res.State.Screen != ScreenNotebook {
		t.Fatalf("expected screen notebook, got %s", res.State.Screen)
	}
	if len(res.State.Notebook.Cells) != 1 {
		t.Fatalf("expected 1 cell, got %d", len(res.State.Notebook.Cells))
	}
}

func TestSplash_QExits(t *testing.T) {
	state := NewAppState()
	res := ReduceKey(state, runeKey('q'))
	if !hasEffect(res.Effects, EffectExit) {
		t.Fatal("expected exit effect")
	}
}

func TestSplash_JKNavigatesRecentFiles(t *testing.T) {
	state := NewAppState()
	state.Splash.RecentFiles = []format.RecentEntry{
		{Path: "/a.tb", OpenedAt: "2024-01-01"},
		{Path: "/b.tb", OpenedAt: "2024-01-02"},
	}
	res := ReduceKey(state, runeKey('j'))
	if res.State.Splash.SelectedIndex != 1 {
		t.Fatalf("expected selectedIndex 1 after j, got %d", res.State.Splash.SelectedIndex)
	}
	res2 := ReduceKey(res.State, runeKey('k'))
	if res2.State.Splash.SelectedIndex != 0 {
		t.Fatalf("expected selectedIndex 0 after k, got %d", res2.State.Splash.SelectedIndex)
	}
}

func TestSplash_EnterOpensRecentFile(t *testing.T) {
	state := NewAppState()
	state.Splash.RecentFiles = []format.RecentEntry{
		{Path: "/test.tb", OpenedAt: "2024-01-01"},
	}
	res := ReduceKey(state, enterKey())
	e := findEffect(res.Effects, EffectLoad)
	if e == nil {
		t.Fatal("expected load effect")
	}
	if e.FilePath != "/test.tb" {
		t.Fatalf("expected filePath /test.tb, got %s", e.FilePath)
	}
}

// --- Navigation mode ---

func TestNavigation_JKNavigatesCells(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.Notebook = NotebookState{
			Cells:        []CellState{NewCell(), NewCell(), NewCell()},
			FocusedIndex: 0,
		}
		s.UI = UIState{AppMode: ModeNavigation}
	})
	res := ReduceKey(state, runeKey('j'))
	if res.State.Notebook.FocusedIndex != 1 {
		t.Fatalf("expected focusedIndex 1, got %d", res.State.Notebook.FocusedIndex)
	}
	res2 := ReduceKey(res.State, runeKey('j'))
	if res2.State.Notebook.FocusedIndex != 2 {
		t.Fatalf("expected focusedIndex 2, got %d", res2.State.Notebook.FocusedIndex)
	}
	res3 := ReduceKey(res2.State, runeKey('k'))
	if res3.State.Notebook.FocusedIndex != 1 {
		t.Fatalf("expected focusedIndex 1, got %d", res3.State.Notebook.FocusedIndex)
	}
}

func TestNavigation_EnterEntersEditorMode(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.UI = UIState{AppMode: ModeNavigation}
	})
	res := ReduceKey(state, enterKey())
	if res.State.UI.AppMode != ModeEditor {
		t.Fatalf("expected editor mode, got %s", res.State.UI.AppMode)
	}
}

func TestNavigation_AAddsCellBelow(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.UI = UIState{AppMode: ModeNavigation}
	})
	res := ReduceKey(state, runeKey('a'))
	if len(res.State.Notebook.Cells) != 2 {
		t.Fatalf("expected 2 cells, got %d", len(res.State.Notebook.Cells))
	}
	if res.State.Notebook.FocusedIndex != 1 {
		t.Fatalf("expected focusedIndex 1, got %d", res.State.Notebook.FocusedIndex)
	}
	if res.State.UI.AppMode != ModeEditor {
		t.Fatalf("expected editor mode, got %s", res.State.UI.AppMode)
	}
	if !res.State.Notebook.Modified {
		t.Fatal("expected modified=true")
	}
}

func TestNavigation_BAddsCellAbove(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.UI = UIState{AppMode: ModeNavigation}
	})
	res := ReduceKey(state, runeKey('b'))
	if len(res.State.Notebook.Cells) != 2 {
		t.Fatalf("expected 2 cells, got %d", len(res.State.Notebook.Cells))
	}
	if res.State.Notebook.FocusedIndex != 0 {
		t.Fatalf("expected focusedIndex 0, got %d", res.State.Notebook.FocusedIndex)
	}
	if res.State.UI.AppMode != ModeEditor {
		t.Fatalf("expected editor mode, got %s", res.State.UI.AppMode)
	}
}

func TestNavigation_ColonEntersCommandMode(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.UI = UIState{AppMode: ModeNavigation}
	})
	res := ReduceKey(state, runeKey(':'))
	if res.State.UI.AppMode != ModeCommand {
		t.Fatalf("expected command mode, got %s", res.State.UI.AppMode)
	}
}

// --- Command mode ---

func TestCommand_BuildsBuffer(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.UI = UIState{AppMode: ModeCommand}
	})
	res := ReduceKey(state, runeKey('w'))
	if res.State.UI.CommandBuffer != "w" {
		t.Fatalf("expected 'w', got %q", res.State.UI.CommandBuffer)
	}
	res2 := ReduceKey(res.State, runeKey('q'))
	if res2.State.UI.CommandBuffer != "wq" {
		t.Fatalf("expected 'wq', got %q", res2.State.UI.CommandBuffer)
	}
}

func TestCommand_QExitsWhenNotModified(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.UI = UIState{AppMode: ModeCommand, CommandBuffer: "q"}
	})
	res := ReduceKey(state, enterKey())
	if !hasEffect(res.Effects, EffectExit) {
		t.Fatal("expected exit effect")
	}
}

func TestCommand_QWarnsWhenModified(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.Notebook = NotebookState{
			Cells:    []CellState{NewCell()},
			Modified: true,
		}
		s.UI = UIState{AppMode: ModeCommand, CommandBuffer: "q"}
	})
	res := ReduceKey(state, enterKey())
	if !strings.Contains(res.State.UI.StatusMessage, "Unsaved") {
		t.Fatalf("expected unsaved warning, got %q", res.State.UI.StatusMessage)
	}
	if hasEffect(res.Effects, EffectExit) {
		t.Fatal("expected no exit effect")
	}
}

func TestCommand_QBangForceExits(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.Notebook = NotebookState{
			Cells:    []CellState{NewCell()},
			Modified: true,
		}
		s.UI = UIState{AppMode: ModeCommand, CommandBuffer: "q!"}
	})
	res := ReduceKey(state, enterKey())
	if !hasEffect(res.Effects, EffectExit) {
		t.Fatal("expected exit effect")
	}
}

func TestCommand_WSavesFile(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.Notebook = NotebookState{
			Cells:    []CellState{NewCell()},
			Modified: true,
			FilePath: "/test.tb",
		}
		s.UI = UIState{AppMode: ModeCommand, CommandBuffer: "w"}
	})
	res := ReduceKey(state, enterKey())
	e := findEffect(res.Effects, EffectSave)
	if e == nil {
		t.Fatal("expected save effect")
	}
	if e.FilePath != "/test.tb" {
		t.Fatalf("expected filePath /test.tb, got %s", e.FilePath)
	}
	if res.State.Notebook.Modified {
		t.Fatal("expected modified=false after save")
	}
}

func TestCommand_WFilenameSavesToNewPath(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.UI = UIState{AppMode: ModeCommand, CommandBuffer: "w /new.tb"}
	})
	res := ReduceKey(state, enterKey())
	e := findEffect(res.Effects, EffectSave)
	if e == nil {
		t.Fatal("expected save effect")
	}
	if e.FilePath != "/new.tb" {
		t.Fatalf("expected filePath /new.tb, got %s", e.FilePath)
	}
}

func TestCommand_WQSavesAndExits(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.Notebook = NotebookState{
			Cells:    []CellState{NewCell()},
			Modified: true,
			FilePath: "/test.tb",
		}
		s.UI = UIState{AppMode: ModeCommand, CommandBuffer: "wq"}
	})
	res := ReduceKey(state, enterKey())
	if !hasEffect(res.Effects, EffectSave) {
		t.Fatal("expected save effect")
	}
	if !hasEffect(res.Effects, EffectExit) {
		t.Fatal("expected exit effect")
	}
}

func TestCommand_ELoadsFile(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.UI = UIState{AppMode: ModeCommand, CommandBuffer: "e /file.tb"}
	})
	res := ReduceKey(state, enterKey())
	e := findEffect(res.Effects, EffectLoad)
	if e == nil {
		t.Fatal("expected load effect")
	}
	if e.FilePath != "/file.tb" {
		t.Fatalf("expected filePath /file.tb, got %s", e.FilePath)
	}
}

func TestCommand_EscapeCancels(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.UI = UIState{AppMode: ModeCommand, CommandBuffer: "wq"}
	})
	res := ReduceKey(state, escapeKey())
	if res.State.UI.AppMode != ModeNavigation {
		t.Fatalf("expected navigation mode, got %s", res.State.UI.AppMode)
	}
	if res.State.UI.CommandBuffer != "" {
		t.Fatalf("expected empty command buffer, got %q", res.State.UI.CommandBuffer)
	}
}

func TestCommand_BackspaceOnEmptyExits(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.UI = UIState{AppMode: ModeCommand, CommandBuffer: ""}
	})
	res := ReduceKey(state, backspaceKey())
	if res.State.UI.AppMode != ModeNavigation {
		t.Fatalf("expected navigation mode, got %s", res.State.UI.AppMode)
	}
}

// --- Editor mode ---

func TestEditor_TypingInInsertModeModifiesCell(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.Vim = vim.NewVimState()
		s.Vim.Mode = vim.ModeInsert
		s.UI = UIState{AppMode: ModeEditor}
	})
	res := ReduceKey(state, runeKey('x'))
	if res.State.Notebook.Cells[0].Source != "x" {
		t.Fatalf("expected source 'x', got %q", res.State.Notebook.Cells[0].Source)
	}
	if !res.State.Notebook.Modified {
		t.Fatal("expected modified=true")
	}
}

func TestEditor_ColonFromNormalEntersCommand(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.UI = UIState{AppMode: ModeEditor}
	})
	res := ReduceKey(state, runeKey(':'))
	if res.State.UI.AppMode != ModeCommand {
		t.Fatalf("expected command mode, got %s", res.State.UI.AppMode)
	}
}

func TestEditor_CtrlDExitsToNavigation(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.UI = UIState{AppMode: ModeEditor}
	})
	res := ReduceKey(state, ctrlDKey())
	if res.State.UI.AppMode != ModeNavigation {
		t.Fatalf("expected navigation mode, got %s", res.State.UI.AppMode)
	}
}

func TestEditor_CtrlEnterExecutesCell(t *testing.T) {
	cell := NewCell()
	cell.Source = "print('hi')"
	cell.Buffer = buffer.NewBuffer("print('hi')")
	state := notebookState(func(s *AppState) {
		s.Notebook = NotebookState{
			Cells:        []CellState{cell},
			FocusedIndex: 0,
		}
		s.UI = UIState{AppMode: ModeEditor}
	})
	res := ReduceKey(state, ctrlEnterKey())
	if !hasEffect(res.Effects, EffectKernelExecute) {
		t.Fatal("expected kernel_execute effect")
	}
}

// --- Exit prompt ---

func TestExit_YSavesAndExits(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.Notebook = NotebookState{
			Cells:    []CellState{NewCell()},
			Modified: true,
			FilePath: "/test.tb",
		}
		s.UI = UIState{AppMode: ModeNavigation, ExitPromptActive: true}
	})
	res := ReduceKey(state, runeKey('y'))
	if !hasEffect(res.Effects, EffectSave) {
		t.Fatal("expected save effect")
	}
	if !hasEffect(res.Effects, EffectExit) {
		t.Fatal("expected exit effect")
	}
}

func TestExit_NExitsWithoutSaving(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.UI = UIState{AppMode: ModeNavigation, ExitPromptActive: true}
	})
	res := ReduceKey(state, runeKey('n'))
	if !hasEffect(res.Effects, EffectExit) {
		t.Fatal("expected exit effect")
	}
}

func TestExit_CCancelsExit(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.UI = UIState{AppMode: ModeNavigation, ExitPromptActive: true}
	})
	res := ReduceKey(state, runeKey('c'))
	if res.State.UI.ExitPromptActive {
		t.Fatal("expected exitPromptActive=false")
	}
}

func TestExit_CtrlCOnModifiedShowsPrompt(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.Notebook = NotebookState{
			Cells:    []CellState{NewCell()},
			Modified: true,
		}
		s.UI = UIState{AppMode: ModeNavigation}
	})
	res := ReduceKey(state, ctrlCKey())
	if !res.State.UI.ExitPromptActive {
		t.Fatal("expected exitPromptActive=true")
	}
}

func TestExit_CtrlCOnUnmodifiedExits(t *testing.T) {
	state := notebookState(func(s *AppState) {
		s.UI = UIState{AppMode: ModeNavigation}
	})
	res := ReduceKey(state, ctrlCKey())
	if !hasEffect(res.Effects, EffectExit) {
		t.Fatal("expected exit effect")
	}
}
