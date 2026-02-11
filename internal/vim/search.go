package vim

import "github.com/sour4bh/turbobook/internal/buffer"

func handleSearch(vim VimState, key KeyEvent, buf *buffer.Buffer) VimResult {
	k := key.Key

	// Escape or Ctrl+[: cancel search
	if k == "escape" || (k == "[" && key.Ctrl) {
		vim.Mode = ModeNormal
		vim.SearchBuf = ""
		return VimResult{Vim: vim, Buffer: buf, Action: VimAction{Type: ActionSearchCancel}}
	}

	// Enter: commit search
	if k == "enter" {
		query := vim.SearchBuf
		b := buf
		if query != "" {
			if vim.SearchDir == "forward" {
				b, _ = b.SearchForward(query)
			} else {
				b, _ = b.SearchBackward(query)
			}
		}
		vim.Mode = ModeNormal
		vim.SearchQuery = query
		vim.SearchBuf = ""
		return VimResult{Vim: vim, Buffer: b, Action: VimAction{Type: ActionSearchCommit}}
	}

	// Backspace: delete last char from search buffer
	if k == "backspace" {
		if len(vim.SearchBuf) > 0 {
			vim.SearchBuf = vim.SearchBuf[:len(vim.SearchBuf)-1]
		}
		return VimResult{Vim: vim, Buffer: buf, Action: VimAction{Type: ActionSearchUpdate, Query: vim.SearchBuf}}
	}

	// Printable character: append to search buffer
	if key.Char != "" && len(key.Char) == 1 && !key.Ctrl {
		vim.SearchBuf = vim.SearchBuf + key.Char
		return VimResult{Vim: vim, Buffer: buf, Action: VimAction{Type: ActionSearchUpdate, Query: vim.SearchBuf}}
	}

	return VimResult{Vim: vim, Buffer: buf, Action: actionNone}
}
