package vim

import "github.com/sour4bh/turbobook/internal/buffer"

func handleNormal(vim VimState, key KeyEvent, buf *buffer.Buffer) VimResult {
	k := key.Key

	// Handle pending f/F/t/T char
	if vim.PendingChar != "" {
		return handlePendingChar(vim, key, buf)
	}

	// Handle pending g prefix (gg)
	if vim.PendingG {
		return handlePendingG(vim, key, buf)
	}

	// Escape: reset any partial state
	if k == "escape" {
		vim.Count = 0
		vim.Op = ""
		vim.OpCount = 0
		vim.PendingG = false
		return VimResult{Vim: vim, Buffer: buf, Action: actionNone}
	}

	// Count prefix
	if k >= "1" && k <= "9" && key.Char != "" {
		vim.Count = vim.Count*10 + int(k[0]-'0')
		return VimResult{Vim: vim, Buffer: buf, Action: actionNone}
	}
	if k == "0" && key.Char != "" && vim.Count > 0 {
		vim.Count = vim.Count * 10
		return VimResult{Vim: vim, Buffer: buf, Action: actionNone}
	}

	count := maxInt(1, vim.Count)
	resetCount := vim
	resetCount.Count = 0

	// --- Mode transitions ---

	if k == "i" && !key.Ctrl {
		rc := resetCount
		rc.Mode = ModeInsert
		return VimResult{Vim: rc, Buffer: buf, Action: VimAction{Type: ActionModeChange, Mode: ModeInsert}}
	}
	if k == "I" && key.Char != "" {
		rc := resetCount
		rc.Mode = ModeInsert
		b := buf.MoveToFirstNonBlank()
		return VimResult{Vim: rc, Buffer: b, Action: VimAction{Type: ActionModeChange, Mode: ModeInsert}}
	}
	if k == "a" && !key.Ctrl {
		rc := resetCount
		rc.Mode = ModeInsert
		b := buf.MoveRight(true)
		return VimResult{Vim: rc, Buffer: b, Action: VimAction{Type: ActionModeChange, Mode: ModeInsert}}
	}
	if k == "A" && key.Char != "" {
		rc := resetCount
		rc.Mode = ModeInsert
		b := buf.MoveToLineEnd(true)
		return VimResult{Vim: rc, Buffer: b, Action: VimAction{Type: ActionModeChange, Mode: ModeInsert}}
	}
	if k == "o" && !key.Ctrl {
		rc := resetCount
		rc.Mode = ModeInsert
		b := buf.OpenLineBelow()
		return VimResult{Vim: rc, Buffer: b, Action: VimAction{Type: ActionModeChange, Mode: ModeInsert}}
	}
	if k == "O" && key.Char != "" {
		rc := resetCount
		rc.Mode = ModeInsert
		b := buf.OpenLineAbove()
		return VimResult{Vim: rc, Buffer: b, Action: VimAction{Type: ActionModeChange, Mode: ModeInsert}}
	}

	// Visual modes
	if k == "v" && !key.Ctrl {
		rc := resetCount
		rc.Mode = ModeVisual
		anchor := buf.Cursor
		rc.VisualAnchor = &anchor
		return VimResult{Vim: rc, Buffer: buf, Action: VimAction{Type: ActionModeChange, Mode: ModeVisual}}
	}
	if k == "V" && key.Char != "" {
		rc := resetCount
		rc.Mode = ModeVisualLine
		anchor := buf.Cursor
		rc.VisualAnchor = &anchor
		return VimResult{Vim: rc, Buffer: buf, Action: VimAction{Type: ActionModeChange, Mode: ModeVisualLine}}
	}

	// Command line
	if k == ":" && key.Char != "" {
		return VimResult{Vim: resetCount, Buffer: buf, Action: VimAction{Type: ActionEnterCommand}}
	}

	// Search
	if k == "/" && key.Char != "" {
		rc := resetCount
		rc.Mode = ModeSearch
		rc.SearchDir = "forward"
		rc.SearchBuf = ""
		return VimResult{Vim: rc, Buffer: buf, Action: VimAction{Type: ActionSearchUpdate, Query: ""}}
	}
	if k == "?" && key.Char != "" {
		rc := resetCount
		rc.Mode = ModeSearch
		rc.SearchDir = "backward"
		rc.SearchBuf = ""
		return VimResult{Vim: rc, Buffer: buf, Action: VimAction{Type: ActionSearchUpdate, Query: ""}}
	}

	// Replace char
	if k == "r" && !key.Ctrl && key.Char != "" {
		vim.Mode = ModeReplaceChar
		return VimResult{Vim: vim, Buffer: buf, Action: actionNone}
	}

	// --- Operators ---
	if (k == "d" || k == "c" || k == "y") && !key.Ctrl && key.Char != "" {
		op := Operator(k)
		vim.Mode = ModeOperatorPending
		vim.Op = op
		vim.OpCount = vim.Count
		vim.Count = 0
		return VimResult{Vim: vim, Buffer: buf, Action: actionNone}
	}

	// --- Direct commands ---

	// x: delete char
	if k == "x" && !key.Ctrl && key.Char != "" {
		b := buf
		deleted := ""
		for i := 0; i < count; i++ {
			line := b.CurrentLine()
			if b.Cursor.Col < len(line) {
				deleted += string(line[b.Cursor.Col])
			}
			next := b.DeleteCharAt()
			if next == b {
				break
			}
			b = next
		}
		rc := setRegister(resetCount, deleted, false)
		return VimResult{Vim: rc, Buffer: b, Action: actionNone}
	}

	// D: delete to end of line
	if k == "D" && key.Char != "" {
		res := buf.DeleteToEnd()
		rc := setRegister(resetCount, res.Deleted, false)
		return VimResult{Vim: rc, Buffer: res.Buf, Action: actionNone}
	}

	// C: change to end of line (enter insert at deletion point, not col-1)
	if k == "C" && key.Char != "" {
		line := buf.Cursor.Line
		col := buf.Cursor.Col
		l := buf.Lines[line]
		deleted := l[col:]
		lines := make([]string, len(buf.Lines))
		copy(lines, buf.Lines)
		lines[line] = l[:col]
		b := &buffer.Buffer{Lines: lines, Cursor: buffer.Cursor{Line: line, Col: col}}
		rc := resetCount
		rc.Mode = ModeInsert
		rc = setRegister(rc, deleted, false)
		return VimResult{Vim: rc, Buffer: b, Action: VimAction{Type: ActionModeChange, Mode: ModeInsert}}
	}

	// Y: yank line
	if k == "Y" && key.Char != "" {
		text := buf.LinesInRange(buf.Cursor.Line, buf.Cursor.Line+count-1)
		rc := setRegister(resetCount, text, true)
		return VimResult{Vim: rc, Buffer: buf, Action: actionNone}
	}

	// p/P: paste
	if k == "p" && !key.Ctrl && key.Char != "" {
		reg, ok := vim.Registers["\""]
		if ok && reg.Text != "" {
			return VimResult{Vim: resetCount, Buffer: buf.PutAfter(reg.Text), Action: actionNone}
		}
		return VimResult{Vim: resetCount, Buffer: buf, Action: actionNone}
	}
	if k == "P" && key.Char != "" {
		reg, ok := vim.Registers["\""]
		if ok && reg.Text != "" {
			return VimResult{Vim: resetCount, Buffer: buf.PutBefore(reg.Text), Action: actionNone}
		}
		return VimResult{Vim: resetCount, Buffer: buf, Action: actionNone}
	}

	// J: join lines
	if k == "J" && key.Char != "" {
		b := buf
		for i := 0; i < count; i++ {
			b = b.JoinLines()
		}
		return VimResult{Vim: resetCount, Buffer: b, Action: actionNone}
	}

	// ~: toggle case
	if k == "~" && key.Char != "" {
		b := buf
		for i := 0; i < count; i++ {
			b = b.ToggleCase()
		}
		return VimResult{Vim: resetCount, Buffer: b, Action: actionNone}
	}

	// n/N: repeat search
	if k == "n" && !key.Ctrl && key.Char != "" {
		if vim.SearchQuery != "" {
			b := buf
			for i := 0; i < count; i++ {
				if vim.SearchDir == "forward" {
					b, _ = b.SearchForward(vim.SearchQuery)
				} else {
					b, _ = b.SearchBackward(vim.SearchQuery)
				}
			}
			return VimResult{Vim: resetCount, Buffer: b, Action: actionNone}
		}
		return VimResult{Vim: resetCount, Buffer: buf, Action: actionNone}
	}
	if k == "N" && key.Char != "" {
		if vim.SearchQuery != "" {
			b := buf
			for i := 0; i < count; i++ {
				if vim.SearchDir == "forward" {
					b, _ = b.SearchBackward(vim.SearchQuery)
				} else {
					b, _ = b.SearchForward(vim.SearchQuery)
				}
			}
			return VimResult{Vim: resetCount, Buffer: b, Action: actionNone}
		}
		return VimResult{Vim: resetCount, Buffer: buf, Action: actionNone}
	}

	// ;/,: repeat find char
	if k == ";" && key.Char != "" && vim.LastFindChar != nil {
		b := buf
		for i := 0; i < count; i++ {
			b = applyFindChar(b, vim.LastFindChar.Type, vim.LastFindChar.Char)
		}
		return VimResult{Vim: resetCount, Buffer: b, Action: actionNone}
	}
	if k == "," && key.Char != "" && vim.LastFindChar != nil {
		reversed := reverseFind(vim.LastFindChar.Type)
		b := buf
		for i := 0; i < count; i++ {
			b = applyFindChar(b, reversed, vim.LastFindChar.Char)
		}
		return VimResult{Vim: resetCount, Buffer: b, Action: actionNone}
	}

	// f/F/t/T: find char
	if (k == "f" || k == "F" || k == "t" || k == "T") && !key.Ctrl && key.Char != "" {
		vim.PendingChar = k
		return VimResult{Vim: vim, Buffer: buf, Action: actionNone}
	}

	// g: prefix (for gg)
	if k == "g" && !key.Ctrl && key.Char != "" {
		vim.PendingG = true
		return VimResult{Vim: vim, Buffer: buf, Action: actionNone}
	}

	// --- Motions (no operator) ---
	motionResult := applyMotion(vim, key, buf, count)
	if motionResult != nil {
		return VimResult{Vim: resetCount, Buffer: motionResult.Buffer, Action: actionNone}
	}

	// Ctrl+D: exit cell
	if k == "d" && key.Ctrl {
		return VimResult{Vim: resetCount, Buffer: buf, Action: VimAction{Type: ActionExitCell}}
	}

	// Unrecognized key -- no-op
	return VimResult{Vim: resetCount, Buffer: buf, Action: actionNone}
}

func handlePendingG(vim VimState, key KeyEvent, buf *buffer.Buffer) VimResult {
	resetVim := vim
	resetVim.PendingG = false
	count := maxInt(1, vim.Count)
	resetVim.Count = 0

	// gg: go to top (or line N with count)
	if key.Key == "g" && key.Char != "" {
		var b *buffer.Buffer
		if vim.Count > 0 {
			b = buf.MoveToLine(count - 1)
		} else {
			b = buf.MoveToTop()
		}
		return VimResult{Vim: resetVim, Buffer: b, Action: actionNone}
	}

	// Unrecognized g-sequence: cancel
	return VimResult{Vim: resetVim, Buffer: buf, Action: actionNone}
}

func handlePendingChar(vim VimState, key KeyEvent, buf *buffer.Buffer) VimResult {
	resetVim := vim
	resetVim.PendingChar = ""
	resetVim.Count = 0

	if key.Key == "escape" || key.Char == "" {
		return VimResult{Vim: resetVim, Buffer: buf, Action: actionNone}
	}

	findType := vim.PendingChar
	char := key.Char
	count := maxInt(1, vim.Count)
	b := buf
	for i := 0; i < count; i++ {
		b = applyFindChar(b, findType, char)
	}
	resetVim.LastFindChar = &FindChar{Type: findType, Char: char}
	return VimResult{Vim: resetVim, Buffer: b, Action: actionNone}
}

func applyFindChar(buf *buffer.Buffer, findType string, char string) *buffer.Buffer {
	switch findType {
	case "f":
		return buf.FindCharForward(char)
	case "F":
		return buf.FindCharBackward(char)
	case "t":
		return buf.TillCharForward(char)
	case "T":
		return buf.TillCharBackward(char)
	}
	return buf
}

func reverseFind(findType string) string {
	switch findType {
	case "f":
		return "F"
	case "F":
		return "f"
	case "t":
		return "T"
	case "T":
		return "t"
	}
	return findType
}
