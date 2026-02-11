package vim

import "github.com/sour4bh/turbobook/internal/buffer"

func handleOperatorPending(vim VimState, key KeyEvent, buf *buffer.Buffer) VimResult {
	k := key.Key
	op := vim.Op
	opCount := maxInt(1, vim.OpCount)

	// Escape: cancel
	if k == "escape" {
		vim.Mode = ModeNormal
		vim.Op = ""
		vim.OpCount = 0
		vim.Count = 0
		return VimResult{Vim: vim, Buffer: buf, Action: actionNone}
	}

	// Count prefix accumulation
	if k >= "1" && k <= "9" && key.Char != "" {
		vim.Count = vim.Count*10 + int(k[0]-'0')
		return VimResult{Vim: vim, Buffer: buf, Action: actionNone}
	}
	if k == "0" && key.Char != "" && vim.Count > 0 {
		vim.Count = vim.Count * 10
		return VimResult{Vim: vim, Buffer: buf, Action: actionNone}
	}

	motionCount := maxInt(1, vim.Count) * opCount

	// Double operator key (dd, cc, yy) -- line-wise operation
	if k == string(op) && key.Char != "" {
		endLine := minInt(buf.Cursor.Line+motionCount-1, buf.LastLine())
		return applyOperator(vim, op, buf, buf.Cursor, buffer.Cursor{Line: endLine, Col: 0}, true, true)
	}

	// Try motion
	motionResult := applyMotion(vim, key, buf, motionCount)
	if motionResult != nil {
		return applyOperator(vim, op, buf, motionResult.From, motionResult.To, motionResult.Linewise, motionResult.Inclusive)
	}

	// Cancel on unrecognized (including i/a text objects -- not implemented)
	vim.Mode = ModeNormal
	vim.Op = ""
	vim.OpCount = 0
	vim.Count = 0
	return VimResult{Vim: vim, Buffer: buf, Action: actionNone}
}

func applyOperator(
	vim VimState,
	op Operator,
	buf *buffer.Buffer,
	from, to buffer.Cursor,
	linewise bool,
	inclusive bool,
) VimResult {
	resetVim := vim
	resetVim.Mode = ModeNormal
	resetVim.Op = ""
	resetVim.OpCount = 0
	resetVim.Count = 0

	if linewise {
		startLine := minInt(from.Line, to.Line)
		endLine := maxInt(from.Line, to.Line)

		if op == OpYank {
			text := buf.LinesInRange(startLine, endLine)
			rv := setRegister(resetVim, text, true)
			return VimResult{Vim: rv, Buffer: buf.MoveTo(startLine, 0, false), Action: actionNone}
		}

		res := buf.DeleteLines(startLine, endLine)
		rv := setRegister(resetVim, res.Deleted, true)
		if op == OpChange {
			rv.Mode = ModeInsert
			// Open a line for editing
			lines := make([]string, 0, len(res.Buf.Lines)+1)
			insertAt := res.Buf.Cursor.Line
			lines = append(lines, res.Buf.Lines[:insertAt]...)
			lines = append(lines, "")
			lines = append(lines, res.Buf.Lines[insertAt:]...)
			openBuf := &buffer.Buffer{Lines: lines, Cursor: buffer.Cursor{Line: insertAt, Col: 0}}
			return VimResult{Vim: rv, Buffer: openBuf, Action: VimAction{Type: ActionModeChange, Mode: ModeInsert}}
		}
		return VimResult{Vim: rv, Buffer: res.Buf, Action: actionNone}
	}

	// Character-wise
	f, t := from, to
	if f.Line > t.Line || (f.Line == t.Line && f.Col > t.Col) {
		f, t = t, f
	}
	// Inclusive motions (e, $): include char at 'to'. Exclusive (w, b): range is [from, to).
	endCol := t.Col
	if inclusive {
		endCol = minInt(t.Col+1, len(buf.Lines[t.Line]))
	}

	if op == OpYank {
		text := buf.TextInRange(f, buffer.Cursor{Line: t.Line, Col: endCol})
		rv := setRegister(resetVim, text, false)
		return VimResult{Vim: rv, Buffer: buf.MoveTo(f.Line, f.Col, false), Action: actionNone}
	}

	res := buf.DeleteRange(f, buffer.Cursor{Line: t.Line, Col: endCol})
	rv := setRegister(resetVim, res.Deleted, false)
	if op == OpChange {
		rv.Mode = ModeInsert
		return VimResult{Vim: rv, Buffer: res.Buf, Action: VimAction{Type: ActionModeChange, Mode: ModeInsert}}
	}
	return VimResult{Vim: rv, Buffer: res.Buf, Action: actionNone}
}
