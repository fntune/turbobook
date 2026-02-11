package vim

import (
	"unicode"

	"github.com/sour4bh/turbobook/internal/buffer"
)

func handleInsert(vim VimState, key KeyEvent, buf *buffer.Buffer) VimResult {
	k := key.Key

	// Escape or Ctrl+[: back to normal
	if k == "escape" || (k == "[" && key.Ctrl) {
		// Move cursor left one (vim behavior on exit insert), then clamp to normal mode bounds
		col := maxInt(0, buf.Cursor.Col-1)
		line := buf.Cursor.Line
		lineLen := len(buf.Lines[line])
		maxCol := maxInt(0, lineLen-1)
		if col > maxCol {
			col = maxCol
		}
		vim.Mode = ModeNormal
		b := &buffer.Buffer{Lines: buf.Lines, Cursor: buffer.Cursor{Line: line, Col: col}}
		return VimResult{Vim: vim, Buffer: b, Action: VimAction{Type: ActionModeChange, Mode: ModeNormal}}
	}

	// Backspace
	if k == "backspace" {
		return VimResult{Vim: vim, Buffer: buf.DeleteCharBefore(), Action: actionNone}
	}

	// Enter
	if k == "enter" && !key.Ctrl {
		return VimResult{Vim: vim, Buffer: buf.SplitLine(), Action: actionNone}
	}

	// Tab -> 4 spaces
	if k == "tab" {
		b := buf
		for _, ch := range "    " {
			b = b.InsertChar(ch)
		}
		return VimResult{Vim: vim, Buffer: b, Action: actionNone}
	}

	// Ctrl+W: delete word backward
	if k == "w" && key.Ctrl {
		return VimResult{Vim: vim, Buffer: deleteWordBackward(buf), Action: actionNone}
	}

	// Ctrl+U: delete to line start
	if k == "u" && key.Ctrl {
		line := buf.Cursor.Line
		col := buf.Cursor.Col
		if col == 0 {
			return VimResult{Vim: vim, Buffer: buf, Action: actionNone}
		}
		l := buf.Lines[line]
		lines := make([]string, len(buf.Lines))
		copy(lines, buf.Lines)
		lines[line] = l[col:]
		b := &buffer.Buffer{Lines: lines, Cursor: buffer.Cursor{Line: line, Col: 0}}
		return VimResult{Vim: vim, Buffer: b, Action: actionNone}
	}

	// Printable character
	if key.Char != "" && len(key.Char) == 1 && !key.Ctrl {
		return VimResult{Vim: vim, Buffer: buf.InsertChar(rune(key.Char[0])), Action: actionNone}
	}

	return VimResult{Vim: vim, Buffer: buf, Action: actionNone}
}

func deleteWordBackward(buf *buffer.Buffer) *buffer.Buffer {
	line := buf.Cursor.Line
	col := buf.Cursor.Col
	if col == 0 {
		return buf
	}
	l := buf.Lines[line]
	c := col - 1
	// Skip spaces
	for c > 0 && l[c] == ' ' {
		c--
	}
	// Skip word chars or non-word non-space chars
	if c >= 0 && isWordChar(l[c]) {
		for c > 0 && isWordChar(l[c-1]) {
			c--
		}
	} else if c >= 0 {
		for c > 0 && !isWordChar(l[c-1]) && l[c-1] != ' ' {
			c--
		}
	}
	newLine := l[:c] + l[col:]
	lines := make([]string, len(buf.Lines))
	copy(lines, buf.Lines)
	lines[line] = newLine
	return &buffer.Buffer{Lines: lines, Cursor: buffer.Cursor{Line: line, Col: c}}
}

func isWordChar(ch byte) bool {
	r := rune(ch)
	return unicode.IsLetter(r) || unicode.IsDigit(r) || r == '_'
}
