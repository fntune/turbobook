package vim

import "github.com/sour4bh/turbobook/internal/buffer"

// MotionResult describes the result of a motion.
type MotionResult struct {
	Buffer    *buffer.Buffer
	From      buffer.Cursor
	To        buffer.Cursor
	Linewise  bool
	Inclusive bool
}

// applyMotion applies a motion key to the buffer. Returns nil if the key is not a recognized motion.
func applyMotion(vim VimState, key KeyEvent, buf *buffer.Buffer, count int) *MotionResult {
	k := key.Key
	from := buf.Cursor

	// h/left
	if k == "h" || k == "left" {
		b := buf
		for i := 0; i < count; i++ {
			b = b.MoveLeft()
		}
		return &MotionResult{Buffer: b, From: from, To: b.Cursor, Linewise: false, Inclusive: false}
	}

	// l/right (exclusive -- dl deletes 1 char, not 2)
	if k == "l" || k == "right" {
		b := buf
		for i := 0; i < count; i++ {
			b = b.MoveRight(false)
		}
		return &MotionResult{Buffer: b, From: from, To: b.Cursor, Linewise: false, Inclusive: false}
	}

	// j/down
	if k == "j" || k == "down" {
		b := buf
		for i := 0; i < count; i++ {
			b = b.MoveDown()
		}
		return &MotionResult{Buffer: b, From: from, To: b.Cursor, Linewise: true, Inclusive: false}
	}

	// k/up
	if k == "k" || k == "up" {
		b := buf
		for i := 0; i < count; i++ {
			b = b.MoveUp()
		}
		return &MotionResult{Buffer: b, From: from, To: b.Cursor, Linewise: true, Inclusive: false}
	}

	// 0: line start
	if k == "0" && key.Char != "" {
		b := buf.MoveToLineStart()
		return &MotionResult{Buffer: b, From: from, To: b.Cursor, Linewise: false, Inclusive: false}
	}

	// $: line end (inclusive)
	if k == "$" && key.Char != "" {
		b := buf.MoveToLineEnd(false)
		return &MotionResult{Buffer: b, From: from, To: b.Cursor, Linewise: false, Inclusive: true}
	}

	// ^: first non-blank
	if k == "^" && key.Char != "" {
		b := buf.MoveToFirstNonBlank()
		return &MotionResult{Buffer: b, From: from, To: b.Cursor, Linewise: false, Inclusive: false}
	}

	// w: word forward (exclusive)
	if k == "w" && !key.Ctrl && key.Char != "" {
		b := buf
		for i := 0; i < count; i++ {
			b = b.MoveWordForward()
		}
		return &MotionResult{Buffer: b, From: from, To: b.Cursor, Linewise: false, Inclusive: false}
	}

	// b: word backward (exclusive)
	if k == "b" && !key.Ctrl && key.Char != "" {
		b := buf
		for i := 0; i < count; i++ {
			b = b.MoveWordBackward()
		}
		return &MotionResult{Buffer: b, From: from, To: b.Cursor, Linewise: false, Inclusive: false}
	}

	// e: word end (inclusive)
	if k == "e" && !key.Ctrl && key.Char != "" {
		b := buf
		for i := 0; i < count; i++ {
			b = b.MoveWordEnd()
		}
		return &MotionResult{Buffer: b, From: from, To: b.Cursor, Linewise: false, Inclusive: true}
	}

	// W: WORD forward (exclusive)
	if k == "W" && key.Char != "" {
		b := buf
		for i := 0; i < count; i++ {
			b = b.MoveWORDForward()
		}
		return &MotionResult{Buffer: b, From: from, To: b.Cursor, Linewise: false, Inclusive: false}
	}

	// B: WORD backward (exclusive)
	if k == "B" && key.Char != "" {
		b := buf
		for i := 0; i < count; i++ {
			b = b.MoveWORDBackward()
		}
		return &MotionResult{Buffer: b, From: from, To: b.Cursor, Linewise: false, Inclusive: false}
	}

	// E: WORD end (inclusive)
	if k == "E" && key.Char != "" {
		b := buf
		for i := 0; i < count; i++ {
			b = b.MoveWORDEnd()
		}
		return &MotionResult{Buffer: b, From: from, To: b.Cursor, Linewise: false, Inclusive: true}
	}

	// G: go to line or bottom (linewise)
	if k == "G" && key.Char != "" {
		var b *buffer.Buffer
		if vim.Count > 0 {
			b = buf.MoveToLine(count - 1)
		} else {
			b = buf.MoveToBottom()
		}
		return &MotionResult{Buffer: b, From: from, To: b.Cursor, Linewise: true, Inclusive: false}
	}

	// {: paragraph backward (exclusive)
	if k == "{" && key.Char != "" {
		b := buf
		for i := 0; i < count; i++ {
			b = b.MoveParagraphBackward()
		}
		return &MotionResult{Buffer: b, From: from, To: b.Cursor, Linewise: false, Inclusive: false}
	}

	// }: paragraph forward (exclusive)
	if k == "}" && key.Char != "" {
		b := buf
		for i := 0; i < count; i++ {
			b = b.MoveParagraphForward()
		}
		return &MotionResult{Buffer: b, From: from, To: b.Cursor, Linewise: false, Inclusive: false}
	}

	return nil
}
