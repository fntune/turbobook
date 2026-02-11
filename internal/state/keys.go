package state

import (
	tea "github.com/charmbracelet/bubbletea"
	"github.com/sour4bh/turbobook/internal/vim"
)

// keyInfo holds parsed key information for reducer dispatch.
type keyInfo struct {
	key  string // canonical name: "a", "enter", "escape", "backspace", "up", "down", etc.
	char string // printable char or ""
	ctrl bool
	alt  bool
}

// parseKey converts a tea.KeyMsg into a keyInfo for reducer use.
func parseKey(msg tea.KeyMsg) keyInfo {
	ki := keyInfo{alt: msg.Alt}

	switch msg.Type {
	case tea.KeyRunes:
		if len(msg.Runes) == 1 {
			r := msg.Runes[0]
			ki.key = string(r)
			ki.char = string(r)
		}
		return ki
	case tea.KeyEnter:
		ki.key = "enter"
		return ki
	case tea.KeyEscape:
		ki.key = "escape"
		return ki
	case tea.KeyBackspace:
		ki.key = "backspace"
		return ki
	case tea.KeyUp:
		ki.key = "up"
		return ki
	case tea.KeyDown:
		ki.key = "down"
		return ki
	case tea.KeyLeft:
		ki.key = "left"
		return ki
	case tea.KeyRight:
		ki.key = "right"
		return ki
	case tea.KeyTab:
		ki.key = "tab"
		return ki
	case tea.KeySpace:
		ki.key = " "
		ki.char = " "
		return ki
	case tea.KeyCtrlC:
		ki.key = "c"
		ki.ctrl = true
		return ki
	case tea.KeyCtrlD:
		ki.key = "d"
		ki.ctrl = true
		return ki
	case tea.KeyCtrlA:
		ki.key = "a"
		ki.ctrl = true
		return ki
	case tea.KeyCtrlE:
		ki.key = "e"
		ki.ctrl = true
		return ki
	case tea.KeyCtrlF:
		ki.key = "f"
		ki.ctrl = true
		return ki
	case tea.KeyCtrlB:
		ki.key = "b"
		ki.ctrl = true
		return ki
	case tea.KeyCtrlU:
		ki.key = "u"
		ki.ctrl = true
		return ki
	case tea.KeyCtrlW:
		ki.key = "w"
		ki.ctrl = true
		return ki
	case tea.KeyCtrlJ:
		// Ctrl+J (LF) -- treat as Ctrl+Enter
		ki.key = "enter"
		ki.ctrl = true
		return ki
	default:
		ki.key = msg.String()
		return ki
	}
}

// toVimKeyEvent converts a keyInfo to vim.KeyEvent for the vim layer.
func toVimKeyEvent(ki keyInfo) vim.KeyEvent {
	return vim.KeyEvent{
		Key:  ki.key,
		Char: ki.char,
		Ctrl: ki.ctrl,
		Alt:  ki.alt,
	}
}
