package vim

import "github.com/sour4bh/turbobook/internal/buffer"

// HandleVimKey is the main dispatch for the vim emulation layer. Pure function, zero side effects.
func HandleVimKey(vim VimState, key KeyEvent, buf *buffer.Buffer) VimResult {
	// Ctrl+Enter: execute cell from any mode
	if key.Key == "enter" && key.Ctrl {
		return VimResult{Vim: vim, Buffer: buf, Action: VimAction{Type: ActionExecuteCell}}
	}

	switch vim.Mode {
	case ModeNormal:
		return handleNormal(vim, key, buf)
	case ModeInsert:
		return handleInsert(vim, key, buf)
	case ModeVisual, ModeVisualLine:
		return handleVisual(vim, key, buf)
	case ModeOperatorPending:
		return handleOperatorPending(vim, key, buf)
	case ModeSearch:
		return handleSearch(vim, key, buf)
	case ModeReplaceChar:
		return handleReplaceChar(vim, key, buf)
	default:
		return VimResult{Vim: vim, Buffer: buf, Action: actionNone}
	}
}

func handleReplaceChar(vim VimState, key KeyEvent, buf *buffer.Buffer) VimResult {
	if key.Key == "escape" {
		vim.Mode = ModeNormal
		return VimResult{Vim: vim, Buffer: buf, Action: actionNone}
	}
	if key.Char != "" && len(key.Char) == 1 {
		count := maxInt(1, vim.Count)
		b := buf
		for i := 0; i < count; i++ {
			b = b.ReplaceChar(rune(key.Char[0]))
			if i < count-1 {
				b = b.MoveRight(false)
			}
		}
		vim.Mode = ModeNormal
		vim.Count = 0
		return VimResult{Vim: vim, Buffer: b, Action: actionNone}
	}
	vim.Mode = ModeNormal
	vim.Count = 0
	return VimResult{Vim: vim, Buffer: buf, Action: actionNone}
}

func maxInt(a, b int) int {
	if a > b {
		return a
	}
	return b
}

func minInt(a, b int) int {
	if a < b {
		return a
	}
	return b
}
