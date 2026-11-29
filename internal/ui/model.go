package ui

import (
	"encoding/json"
	"path/filepath"

	tea "github.com/charmbracelet/bubbletea"

	"github.com/fntune/turbobook/internal/format"
	"github.com/fntune/turbobook/internal/kernel"
	"github.com/fntune/turbobook/internal/state"
	"github.com/fntune/turbobook/internal/vim"
)

// Model is the root Bubble Tea model.
type Model struct {
	state       state.AppState
	kernel      *kernel.Client
	viewportTop int // first visible row for viewport scrolling
}

// saveCompleteMsg signals that a file save completed.
type saveCompleteMsg struct {
	created string
	err     error
}

// loadCompleteMsg signals that a file load completed.
type loadCompleteMsg struct {
	file format.TbFile
	path string
	err  error
}

// NewModel creates the initial Bubble Tea model.
func NewModel(filePath string) Model {
	s := state.NewAppState()

	// Load recent files for splash
	recentPath := format.RecentPath
	s.Splash.RecentFiles = format.LoadRecent(recentPath)

	m := Model{
		state:  s,
		kernel: kernel.NewClient(),
	}

	// If a file was given on CLI, load it and skip splash
	if filePath != "" {
		m.state.Screen = state.ScreenNotebook
		m.state.Notebook.FilePath = filePath
	}

	return m
}

// Init implements tea.Model.
func (m Model) Init() tea.Cmd {
	cmds := []tea.Cmd{}

	// Start kernel
	cmds = append(cmds, m.kernel.Start())

	// If we have a file path, load it
	if m.state.Notebook.FilePath != "" {
		path := m.state.Notebook.FilePath
		cmds = append(cmds, func() tea.Msg {
			f, err := format.LoadTbFile(path)
			return loadCompleteMsg{file: f, path: path, err: err}
		})
	}

	return tea.Batch(cmds...)
}

// Update implements tea.Model.
func (m Model) Update(msg tea.Msg) (tea.Model, tea.Cmd) {
	switch msg := msg.(type) {
	case tea.WindowSizeMsg:
		m.state.TermRows = msg.Height
		m.state.TermCols = msg.Width
		return m, nil

	case tea.KeyMsg:
		result := state.ReduceKey(m.state, msg)
		m.state = result.State
		cmds := effectsToCmds(result.Effects, m.kernel, m.state)
		m.adjustViewport()
		return m, tea.Batch(cmds...)

	case kernel.KernelReadyMsg:
		m.state.Kernel.Status = "ready"
		return m, m.kernel.WaitForMsg()

	case kernel.KernelMsg:
		m.handleKernelMsg(msg)
		return m, m.kernel.WaitForMsg()

	case kernel.KernelErrorMsg:
		m.state.UI.StatusMessage = "Kernel error: " + msg.Error()
		return m, nil

	case kernel.KernelDisconnectMsg:
		m.state.Kernel.Status = "disconnected"
		return m, nil

	case saveCompleteMsg:
		if msg.err != nil {
			m.state.UI.StatusMessage = "Save failed: " + msg.err.Error()
		} else if m.state.Notebook.Created == "" {
			m.state.Notebook.Created = msg.created
		}
		return m, nil

	case loadCompleteMsg:
		if msg.err != nil {
			m.state.UI.StatusMessage = "Load failed: " + msg.err.Error()
		} else {
			m.loadFile(&msg.file, msg.path)
		}
		return m, nil
	}

	return m, nil
}

// View implements tea.Model.
func (m Model) View() string {
	switch m.state.Screen {
	case state.ScreenSplash:
		return renderSplash(m.state, m.state.TermRows, m.state.TermCols)
	case state.ScreenNotebook:
		return renderNotebook(m.state, m.viewportTop)
	default:
		return ""
	}
}

func (m *Model) handleKernelMsg(msg kernel.KernelMsg) {
	switch msg.Method {
	case "stream":
		var p kernel.StreamParams
		if err := unmarshalParams(msg.Params, &p); err != nil {
			return
		}
		m.state.Notebook = state.UpdateCell(m.state.Notebook, p.ID, func(c state.CellState) state.CellState {
			c.Outputs = append(c.Outputs, format.TbOutput{
				Type: p.Name,
				Text: p.Text,
			})
			return c
		})

	case "execute_result":
		var p kernel.ExecuteResultParams
		if err := unmarshalParams(msg.Params, &p); err != nil {
			return
		}
		m.state.Notebook = state.UpdateCell(m.state.Notebook, p.ID, func(c state.CellState) state.CellState {
			text := ""
			if t, ok := p.Data["text/plain"]; ok {
				text = t
			}
			c.Outputs = append(c.Outputs, format.TbOutput{
				Type: "execute_result",
				Text: text,
				Data: p.Data,
			})
			return c
		})

	case "error":
		var p kernel.ErrorParams
		if err := unmarshalParams(msg.Params, &p); err != nil {
			return
		}
		m.state.Notebook = state.UpdateCell(m.state.Notebook, p.ID, func(c state.CellState) state.CellState {
			c.Outputs = append(c.Outputs, format.TbOutput{
				Type:      "error",
				Text:      p.Ename + ": " + p.Evalue,
				Traceback: p.Traceback,
			})
			return c
		})

	case "status":
		var p kernel.StatusParams
		if err := unmarshalParams(msg.Params, &p); err != nil {
			return
		}
		if p.State == "busy" {
			m.state.Kernel.Status = "busy"
			m.state.Kernel.ExecutingCellID = p.ID
		} else {
			m.state.Kernel.Status = "ready"
			m.state.Kernel.ExecutingCellID = ""
		}
	}
}

func (m *Model) loadFile(f *format.TbFile, path string) {
	cells := make([]state.CellState, len(f.Cells))
	for i, tc := range f.Cells {
		cells[i] = state.CellFromTb(tc)
	}
	if len(cells) == 0 {
		cells = []state.CellState{state.NewCell()}
	}
	m.state.Screen = state.ScreenNotebook
	m.state.Notebook = state.NotebookState{
		Cells:        cells,
		FocusedIndex: 0,
		FilePath:     path,
		Title:        f.Metadata.Title,
		Created:      f.Metadata.Created,
	}
	m.state.UI.AppMode = state.ModeNavigation
	m.state.Vim = vim.NewVimState()
	m.viewportTop = 0

	// Update recent files
	absPath, err := filepath.Abs(path)
	if err == nil {
		path = absPath
	}
	_ = format.AddRecent(format.RecentPath, path, f.Metadata.Title)
}

func (m *Model) adjustViewport() {
	if m.state.Screen != state.ScreenNotebook {
		return
	}
	// Simple viewport: ensure focused cell is visible
	// Available height = terminal rows - status bar (1) - command line (1)
	availHeight := m.state.TermRows - 2
	if availHeight < 1 {
		availHeight = 1
	}

	nb := m.state.Notebook
	// Calculate row positions for each cell
	row := 0
	focusedTop := 0
	focusedBottom := 0
	for i, cell := range nb.Cells {
		cellHeight := cellRenderHeight(cell, i == nb.FocusedIndex, m.state)
		if i == nb.FocusedIndex {
			focusedTop = row
			focusedBottom = row + cellHeight
		}
		row += cellHeight
	}

	if focusedTop < m.viewportTop {
		m.viewportTop = focusedTop
	}
	if focusedBottom > m.viewportTop+availHeight {
		m.viewportTop = focusedBottom - availHeight
	}
	if m.viewportTop < 0 {
		m.viewportTop = 0
	}
}

func unmarshalParams(raw []byte, v any) error {
	if raw == nil {
		return nil
	}
	return json.Unmarshal(raw, v)
}

func cellRenderHeight(cell state.CellState, focused bool, s state.AppState) int {
	// Border (1) + source lines + separator (1 if outputs) + output lines
	h := 1 // top border
	sourceLines := len(cell.Buffer.Lines)
	if sourceLines == 0 {
		sourceLines = 1
	}
	h += sourceLines
	if len(cell.Outputs) > 0 {
		h++ // separator
		for _, out := range cell.Outputs {
			lines := countLines(out.Text)
			if lines == 0 {
				lines = 1
			}
			h += lines
		}
	}
	return h
}

func countLines(s string) int {
	if s == "" {
		return 0
	}
	n := 1
	for _, c := range s {
		if c == '\n' {
			n++
		}
	}
	return n
}
