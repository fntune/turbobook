package vim

import "github.com/sour4bh/turbobook/internal/buffer"

func handleVisual(vim VimState, key KeyEvent, buf *buffer.Buffer) VimResult {
	k := key.Key
	isLinewise := vim.Mode == ModeVisualLine
	count := maxInt(1, vim.Count)

	// Escape/v/V: exit visual mode
	if k == "escape" || (k == "v" && !isLinewise && key.Char != "") || (k == "V" && isLinewise && key.Char != "") {
		vim.Mode = ModeNormal
		vim.Count = 0
		vim.VisualAnchor = nil
		return VimResult{Vim: vim, Buffer: buf, Action: VimAction{Type: ActionModeChange, Mode: ModeNormal}}
	}

	// Switch between visual and visual-line
	if k == "V" && !isLinewise && key.Char != "" {
		vim.Mode = ModeVisualLine
		vim.Count = 0
		return VimResult{Vim: vim, Buffer: buf, Action: VimAction{Type: ActionModeChange, Mode: ModeVisualLine}}
	}
	if k == "v" && isLinewise && key.Char != "" {
		vim.Mode = ModeVisual
		vim.Count = 0
		return VimResult{Vim: vim, Buffer: buf, Action: VimAction{Type: ActionModeChange, Mode: ModeVisual}}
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

	anchor := buf.Cursor
	if vim.VisualAnchor != nil {
		anchor = *vim.VisualAnchor
	}

	// Operators: d, c, y
	if (k == "d" || k == "x") && key.Char != "" {
		return applyVisualOp(vim, "d", anchor, buf, isLinewise)
	}
	if k == "c" && key.Char != "" {
		return applyVisualOp(vim, "c", anchor, buf, isLinewise)
	}
	if k == "y" && key.Char != "" {
		return applyVisualYank(vim, anchor, buf, isLinewise)
	}

	// Motions -- move cursor, keep anchor
	motionResult := applyMotion(vim, key, buf, count)
	if motionResult != nil {
		vim.Count = 0
		return VimResult{Vim: vim, Buffer: motionResult.Buffer, Action: actionNone}
	}

	vim.Count = 0
	return VimResult{Vim: vim, Buffer: buf, Action: actionNone}
}

func applyVisualOp(vim VimState, op string, anchor buffer.Cursor, buf *buffer.Buffer, isLinewise bool) VimResult {
	cursor := buf.Cursor
	var deleted string
	var b *buffer.Buffer

	if isLinewise {
		startLine := minInt(anchor.Line, cursor.Line)
		endLine := maxInt(anchor.Line, cursor.Line)
		res := buf.DeleteLines(startLine, endLine)
		b = res.Buf
		deleted = res.Deleted
	} else {
		from, to := normalizeCursors(anchor, cursor)
		// Include the char under the end cursor
		endCol := minInt(to.Col+1, len(buf.Lines[to.Line]))
		res := buf.DeleteRange(from, buffer.Cursor{Line: to.Line, Col: endCol})
		b = res.Buf
		deleted = res.Deleted
	}

	newMode := ModeNormal
	if op == "c" {
		newMode = ModeInsert
	}
	vim.Mode = newMode
	vim.Count = 0
	vim.Op = ""
	vim.OpCount = 0
	vim.VisualAnchor = nil
	vim = setRegister(vim, deleted, isLinewise)

	action := VimAction{Type: ActionModeChange, Mode: ModeNormal}
	if op == "c" {
		action = VimAction{Type: ActionModeChange, Mode: ModeInsert}
	}
	return VimResult{Vim: vim, Buffer: b, Action: action}
}

func applyVisualYank(vim VimState, anchor buffer.Cursor, buf *buffer.Buffer, isLinewise bool) VimResult {
	cursor := buf.Cursor
	var text string

	if isLinewise {
		startLine := minInt(anchor.Line, cursor.Line)
		endLine := maxInt(anchor.Line, cursor.Line)
		text = buf.LinesInRange(startLine, endLine)
	} else {
		from, to := normalizeCursors(anchor, cursor)
		endCol := minInt(to.Col+1, len(buf.Lines[to.Line]))
		text = buf.TextInRange(from, buffer.Cursor{Line: to.Line, Col: endCol})
	}

	vim.Mode = ModeNormal
	vim.Count = 0
	vim.VisualAnchor = nil
	vim = setRegister(vim, text, isLinewise)

	// Move cursor to start of selection
	start, _ := normalizeCursors(anchor, cursor)
	b := buf.MoveTo(start.Line, start.Col, false)
	return VimResult{Vim: vim, Buffer: b, Action: VimAction{Type: ActionModeChange, Mode: ModeNormal}}
}

func normalizeCursors(a, b buffer.Cursor) (buffer.Cursor, buffer.Cursor) {
	if a.Line < b.Line || (a.Line == b.Line && a.Col <= b.Col) {
		return a, b
	}
	return b, a
}
