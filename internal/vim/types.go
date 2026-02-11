package vim

import "github.com/sour4bh/turbobook/internal/buffer"

// VimMode represents the current editing mode.
type VimMode string

const (
	ModeNormal          VimMode = "normal"
	ModeInsert          VimMode = "insert"
	ModeVisual          VimMode = "visual"
	ModeVisualLine      VimMode = "visual-line"
	ModeOperatorPending VimMode = "operator-pending"
	ModeSearch          VimMode = "search"
	ModeReplaceChar     VimMode = "replace-char"
)

// Operator represents a pending operator (d, c, y).
type Operator string

const (
	OpDelete Operator = "d"
	OpChange Operator = "c"
	OpYank   Operator = "y"
)

// Register holds yanked/deleted text.
type Register struct {
	Text     string
	Linewise bool
}

// VimState holds the complete vim emulation state.
type VimState struct {
	Mode         VimMode
	Count        int
	Op           Operator
	OpCount      int
	Registers    map[string]Register
	SearchQuery  string
	SearchDir    string // "forward" or "backward"
	SearchBuf    string
	VisualAnchor *buffer.Cursor
	PendingChar  string // "f", "F", "t", "T" or ""
	PendingG     bool
	LastFindChar *FindChar
	LastEdit     *VimEdit
}

// FindChar records the last f/F/t/T operation for ; and , repeat.
type FindChar struct {
	Type string // "f", "F", "t", "T"
	Char string
}

// VimEdit records keystrokes for dot-repeat.
type VimEdit struct {
	Keys []string
}

// ActionType represents the kind of action the vim layer bubbles up.
type ActionType int

const (
	ActionNone ActionType = iota
	ActionEnterCommand
	ActionExecuteCell
	ActionExitCell
	ActionModeChange
	ActionSearchUpdate
	ActionSearchCommit
	ActionSearchCancel
)

// VimAction is an action bubbled up to the notebook layer.
type VimAction struct {
	Type  ActionType
	Mode  VimMode
	Query string // for ActionSearchUpdate
}

// VimResult is the return value from HandleVimKey.
type VimResult struct {
	Vim    VimState
	Buffer *buffer.Buffer
	Action VimAction
}

// KeyEvent represents a key press for the vim layer.
type KeyEvent struct {
	Key  string // canonical key name ("a", "escape", "enter", "backspace", "tab", etc.)
	Char string // printable character, or "" for special keys
	Ctrl bool
	Alt  bool
}

// NewVimState creates a default VimState in normal mode.
func NewVimState() VimState {
	return VimState{
		Mode:      ModeNormal,
		Count:     0,
		Op:        "",
		OpCount:   0,
		Registers: map[string]Register{"\"": {Text: "", Linewise: false}},
		SearchDir: "forward",
	}
}

var actionNone = VimAction{Type: ActionNone}

func setRegister(vim VimState, text string, linewise bool) VimState {
	regs := make(map[string]Register, len(vim.Registers))
	for k, v := range vim.Registers {
		regs[k] = v
	}
	regs["\""] = Register{Text: text, Linewise: linewise}
	vim.Registers = regs
	return vim
}
