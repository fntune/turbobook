package buffer

import (
	"regexp"
	"strings"
	"unicode"
)

// Cursor represents a position in the buffer.
type Cursor struct {
	Line int
	Col  int
}

// Buffer is an immutable text buffer with a cursor.
type Buffer struct {
	Lines  []string
	Cursor Cursor
}

// DeleteResult holds a buffer and the deleted text from an operation.
type DeleteResult struct {
	Buf     *Buffer
	Deleted string
}

// NewBuffer creates a buffer from text. Empty string produces one empty line.
func NewBuffer(text string) *Buffer {
	var lines []string
	if text == "" {
		lines = []string{""}
	} else {
		lines = strings.Split(text, "\n")
	}
	return &Buffer{Lines: lines, Cursor: Cursor{Line: 0, Col: 0}}
}

// Text returns the buffer contents as a single string.
func (b *Buffer) Text() string {
	return strings.Join(b.Lines, "\n")
}

// LineCount returns the number of lines.
func (b *Buffer) LineCount() int {
	return len(b.Lines)
}

// CurrentLine returns the text of the line under the cursor.
func (b *Buffer) CurrentLine() string {
	return b.Lines[b.Cursor.Line]
}

// LastLine returns the index of the last line.
func (b *Buffer) LastLine() int {
	return len(b.Lines) - 1
}

// --- internal helpers ---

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

func clampCol(line string, col int, allowEnd bool) int {
	mx := len(line)
	if !allowEnd {
		mx = maxInt(0, len(line)-1)
	}
	return maxInt(0, minInt(col, mx))
}

func clampLine(b *Buffer, line int) int {
	return maxInt(0, minInt(line, b.LastLine()))
}

func copyLines(lines []string) []string {
	cp := make([]string, len(lines))
	copy(cp, lines)
	return cp
}

func isWordChar(ch byte) bool {
	r := rune(ch)
	return unicode.IsLetter(r) || unicode.IsDigit(r) || r == '_'
}

func isBlank(ch byte) bool {
	return ch == ' ' || ch == '\t'
}

// --- Cursor clamping ---

// ClampCursor clamps the cursor to a valid position.
// allowEnd=true lets the cursor sit past the last char (insert mode).
func (b *Buffer) ClampCursor(allowEnd bool) *Buffer {
	line := clampLine(b, b.Cursor.Line)
	col := clampCol(b.Lines[line], b.Cursor.Col, allowEnd)
	if line == b.Cursor.Line && col == b.Cursor.Col {
		return b
	}
	return &Buffer{Lines: b.Lines, Cursor: Cursor{Line: line, Col: col}}
}

// --- Cursor movement ---

// MoveTo moves the cursor to the given line and col, clamping to valid bounds.
func (b *Buffer) MoveTo(line, col int, allowEnd bool) *Buffer {
	l := clampLine(b, line)
	c := clampCol(b.Lines[l], col, allowEnd)
	return &Buffer{Lines: b.Lines, Cursor: Cursor{Line: l, Col: c}}
}

// MoveLeft moves the cursor one column left.
func (b *Buffer) MoveLeft() *Buffer {
	return b.MoveTo(b.Cursor.Line, b.Cursor.Col-1, false)
}

// MoveRight moves the cursor one column right.
func (b *Buffer) MoveRight(allowEnd bool) *Buffer {
	return b.MoveTo(b.Cursor.Line, b.Cursor.Col+1, allowEnd)
}

// MoveUp moves the cursor one line up.
func (b *Buffer) MoveUp() *Buffer {
	return b.MoveTo(b.Cursor.Line-1, b.Cursor.Col, false)
}

// MoveDown moves the cursor one line down.
func (b *Buffer) MoveDown() *Buffer {
	return b.MoveTo(b.Cursor.Line+1, b.Cursor.Col, false)
}

// MoveToLineStart moves the cursor to column 0.
func (b *Buffer) MoveToLineStart() *Buffer {
	return b.MoveTo(b.Cursor.Line, 0, false)
}

// MoveToLineEnd moves the cursor to the end of the current line.
func (b *Buffer) MoveToLineEnd(allowEnd bool) *Buffer {
	line := b.Lines[b.Cursor.Line]
	return b.MoveTo(b.Cursor.Line, len(line), allowEnd)
}

// MoveToFirstNonBlank moves the cursor to the first non-whitespace character.
func (b *Buffer) MoveToFirstNonBlank() *Buffer {
	line := b.Lines[b.Cursor.Line]
	col := 0
	for i := 0; i < len(line); i++ {
		if !unicode.IsSpace(rune(line[i])) {
			col = i
			break
		}
	}
	return b.MoveTo(b.Cursor.Line, col, false)
}

// MoveToTop moves the cursor to line 0, col 0.
func (b *Buffer) MoveToTop() *Buffer {
	return b.MoveTo(0, 0, false)
}

// MoveToBottom moves the cursor to the last line, col 0.
func (b *Buffer) MoveToBottom() *Buffer {
	return b.MoveTo(b.LastLine(), 0, false)
}

// MoveToLine moves the cursor to the given line, col 0.
func (b *Buffer) MoveToLine(line int) *Buffer {
	return b.MoveTo(line, 0, false)
}

// --- Word movement ---

// MoveWordForward moves to the start of the next word.
func (b *Buffer) MoveWordForward() *Buffer {
	line := b.Cursor.Line
	col := b.Cursor.Col
	total := len(b.Lines)

	for line < total {
		l := b.Lines[line]
		if col >= len(l) {
			line++
			col = 0
			continue
		}
		ch := l[col]
		if isWordChar(ch) {
			for col < len(l) && isWordChar(l[col]) {
				col++
			}
		} else if !isBlank(ch) {
			for col < len(l) && !isWordChar(l[col]) && !isBlank(l[col]) {
				col++
			}
		}
		for col < len(l) && isBlank(l[col]) {
			col++
		}
		if col < len(l) {
			break
		}
		line++
		col = 0
		if line < total {
			break
		}
	}
	return b.MoveTo(minInt(line, b.LastLine()), col, false)
}

// MoveWordBackward moves to the start of the current/previous word.
func (b *Buffer) MoveWordBackward() *Buffer {
	line := b.Cursor.Line
	col := b.Cursor.Col

	if col == 0 && line > 0 {
		line--
		col = len(b.Lines[line]) - 1
		if col < 0 {
			col = 0
		}
	} else {
		col--
	}

	for line >= 0 {
		l := b.Lines[line]
		if col < 0 || len(l) == 0 {
			line--
			if line >= 0 {
				col = len(b.Lines[line]) - 1
			}
			continue
		}
		for col >= 0 && isBlank(l[col]) {
			col--
		}
		if col < 0 {
			line--
			if line >= 0 {
				col = len(b.Lines[line]) - 1
			}
			continue
		}
		ch := l[col]
		if isWordChar(ch) {
			for col > 0 && isWordChar(l[col-1]) {
				col--
			}
		} else {
			for col > 0 && !isWordChar(l[col-1]) && !isBlank(l[col-1]) {
				col--
			}
		}
		break
	}

	return b.MoveTo(maxInt(0, line), maxInt(0, col), false)
}

// MoveWordEnd moves to the end of the current/next word.
func (b *Buffer) MoveWordEnd() *Buffer {
	line := b.Cursor.Line
	col := b.Cursor.Col
	total := len(b.Lines)

	col++
	for line < total {
		l := b.Lines[line]
		if col >= len(l) {
			line++
			col = 0
			continue
		}
		for col < len(l) && isBlank(l[col]) {
			col++
		}
		if col >= len(l) {
			line++
			col = 0
			continue
		}
		ch := l[col]
		if isWordChar(ch) {
			for col+1 < len(l) && isWordChar(l[col+1]) {
				col++
			}
		} else {
			for col+1 < len(l) && !isWordChar(l[col+1]) && !isBlank(l[col+1]) {
				col++
			}
		}
		break
	}

	return b.MoveTo(minInt(line, b.LastLine()), col, false)
}

// MoveWORDForward moves to the start of the next WORD (whitespace-delimited).
func (b *Buffer) MoveWORDForward() *Buffer {
	line := b.Cursor.Line
	col := b.Cursor.Col
	total := len(b.Lines)

	for line < total {
		l := b.Lines[line]
		for col < len(l) && !isBlank(l[col]) {
			col++
		}
		for col < len(l) && isBlank(l[col]) {
			col++
		}
		if col < len(l) {
			break
		}
		line++
		col = 0
		if line < total {
			break
		}
	}
	return b.MoveTo(minInt(line, b.LastLine()), col, false)
}

// MoveWORDBackward moves to the start of the current/previous WORD.
func (b *Buffer) MoveWORDBackward() *Buffer {
	line := b.Cursor.Line
	col := b.Cursor.Col

	if col == 0 && line > 0 {
		line--
		col = len(b.Lines[line]) - 1
		if col < 0 {
			col = 0
		}
	} else {
		col--
	}

	for line >= 0 {
		l := b.Lines[line]
		if col < 0 || len(l) == 0 {
			line--
			if line >= 0 {
				col = len(b.Lines[line]) - 1
			}
			continue
		}
		for col >= 0 && isBlank(l[col]) {
			col--
		}
		if col < 0 {
			line--
			if line >= 0 {
				col = len(b.Lines[line]) - 1
			}
			continue
		}
		for col > 0 && !isBlank(l[col-1]) {
			col--
		}
		break
	}
	return b.MoveTo(maxInt(0, line), maxInt(0, col), false)
}

// MoveWORDEnd moves to the end of the current/next WORD.
func (b *Buffer) MoveWORDEnd() *Buffer {
	line := b.Cursor.Line
	col := b.Cursor.Col
	total := len(b.Lines)

	col++
	for line < total {
		l := b.Lines[line]
		if col >= len(l) {
			line++
			col = 0
			continue
		}
		for col < len(l) && isBlank(l[col]) {
			col++
		}
		if col >= len(l) {
			line++
			col = 0
			continue
		}
		for col+1 < len(l) && !isBlank(l[col+1]) {
			col++
		}
		break
	}
	return b.MoveTo(minInt(line, b.LastLine()), col, false)
}

// --- Paragraph movement ---

// MoveParagraphForward moves to the first non-blank line after a blank line gap.
func (b *Buffer) MoveParagraphForward() *Buffer {
	line := b.Cursor.Line
	total := len(b.Lines)
	for line < total && strings.TrimSpace(b.Lines[line]) != "" {
		line++
	}
	for line < total && strings.TrimSpace(b.Lines[line]) == "" {
		line++
	}
	if line >= total {
		line = b.LastLine()
	}
	return b.MoveTo(line, 0, false)
}

// MoveParagraphBackward moves to the start of the previous paragraph.
func (b *Buffer) MoveParagraphBackward() *Buffer {
	line := b.Cursor.Line
	if line == 0 {
		return b.MoveTo(0, 0, false)
	}
	line--
	for line > 0 && strings.TrimSpace(b.Lines[line]) == "" {
		line--
	}
	for line > 0 && strings.TrimSpace(b.Lines[line-1]) != "" {
		line--
	}
	return b.MoveTo(line, 0, false)
}

// --- Find char ---

// FindCharForward finds the next occurrence of ch on the current line (after cursor).
func (b *Buffer) FindCharForward(ch string) *Buffer {
	line := b.Lines[b.Cursor.Line]
	idx := strings.Index(line[b.Cursor.Col+1:], ch)
	if idx == -1 {
		return b
	}
	return b.MoveTo(b.Cursor.Line, b.Cursor.Col+1+idx, false)
}

// FindCharBackward finds the previous occurrence of ch on the current line (before cursor).
func (b *Buffer) FindCharBackward(ch string) *Buffer {
	line := b.Lines[b.Cursor.Line]
	idx := strings.LastIndex(line[:b.Cursor.Col], ch)
	if idx == -1 {
		return b
	}
	return b.MoveTo(b.Cursor.Line, idx, false)
}

// TillCharForward finds the next ch and lands one before it.
func (b *Buffer) TillCharForward(ch string) *Buffer {
	line := b.Lines[b.Cursor.Line]
	idx := strings.Index(line[b.Cursor.Col+1:], ch)
	if idx == -1 {
		return b
	}
	target := b.Cursor.Col + 1 + idx
	if target == 0 {
		return b
	}
	return b.MoveTo(b.Cursor.Line, target-1, false)
}

// TillCharBackward finds the previous ch and lands one after it.
func (b *Buffer) TillCharBackward(ch string) *Buffer {
	line := b.Lines[b.Cursor.Line]
	idx := strings.LastIndex(line[:b.Cursor.Col], ch)
	if idx == -1 {
		return b
	}
	return b.MoveTo(b.Cursor.Line, idx+1, false)
}

// --- Search ---

// SearchForward searches forward for pattern (wrapping around). Returns the buffer and whether a match was found.
func (b *Buffer) SearchForward(pattern string) (*Buffer, bool) {
	if pattern == "" {
		return b, false
	}
	re, err := regexp.Compile(pattern)
	if err != nil {
		return b, false
	}

	startLine := b.Cursor.Line
	startCol := b.Cursor.Col

	for i := 0; i < len(b.Lines); i++ {
		lineIdx := (startLine + i) % len(b.Lines)
		l := b.Lines[lineIdx]
		searchFrom := 0
		if i == 0 {
			searchFrom = startCol + 1
		}
		if searchFrom > len(l) {
			continue
		}
		loc := re.FindStringIndex(l[searchFrom:])
		if loc != nil {
			return b.MoveTo(lineIdx, searchFrom+loc[0], false), true
		}
	}
	return b, false
}

// SearchBackward searches backward for pattern (wrapping around). Returns the buffer and whether a match was found.
func (b *Buffer) SearchBackward(pattern string) (*Buffer, bool) {
	if pattern == "" {
		return b, false
	}
	re, err := regexp.Compile(pattern)
	if err != nil {
		return b, false
	}

	startLine := b.Cursor.Line
	startCol := b.Cursor.Col

	for i := 0; i < len(b.Lines); i++ {
		lineIdx := (startLine - i + len(b.Lines)) % len(b.Lines)
		l := b.Lines[lineIdx]
		limit := len(l)
		if i == 0 {
			limit = startCol
		}

		// Find last match before limit
		var lastMatch []int
		all := re.FindAllStringIndex(l, -1)
		for _, m := range all {
			if m[0] >= limit {
				break
			}
			lastMatch = m
		}
		if lastMatch != nil {
			return b.MoveTo(lineIdx, lastMatch[0], false), true
		}
	}
	return b, false
}

// --- Editing ---

// InsertChar inserts a single rune at the cursor position.
func (b *Buffer) InsertChar(ch rune) *Buffer {
	line := b.Cursor.Line
	col := b.Cursor.Col
	l := b.Lines[line]
	s := string(ch)
	newLine := l[:col] + s + l[col:]
	lines := copyLines(b.Lines)
	lines[line] = newLine
	return &Buffer{Lines: lines, Cursor: Cursor{Line: line, Col: col + len(s)}}
}

// InsertText inserts a string at the cursor position (may be multi-line).
func (b *Buffer) InsertText(text string) *Buffer {
	parts := strings.Split(text, "\n")
	line := b.Cursor.Line
	col := b.Cursor.Col
	l := b.Lines[line]
	before := l[:col]
	after := l[col:]

	if len(parts) == 1 {
		lines := copyLines(b.Lines)
		lines[line] = before + parts[0] + after
		return &Buffer{Lines: lines, Cursor: Cursor{Line: line, Col: col + len(parts[0])}}
	}

	newLines := copyLines(b.Lines)
	// Remove the current line
	newLines = append(newLines[:line], newLines[line+1:]...)
	// Build insert lines
	insertLines := make([]string, 0, len(parts))
	insertLines = append(insertLines, before+parts[0])
	for i := 1; i < len(parts)-1; i++ {
		insertLines = append(insertLines, parts[i])
	}
	lastPart := parts[len(parts)-1]
	insertLines = append(insertLines, lastPart+after)
	// Splice in
	result := make([]string, 0, len(newLines)+len(insertLines))
	result = append(result, newLines[:line]...)
	result = append(result, insertLines...)
	result = append(result, newLines[line:]...)

	return &Buffer{Lines: result, Cursor: Cursor{Line: line + len(parts) - 1, Col: len(lastPart)}}
}

// DeleteCharAt deletes the character at the cursor (x command).
func (b *Buffer) DeleteCharAt() *Buffer {
	line := b.Cursor.Line
	col := b.Cursor.Col
	l := b.Lines[line]
	if len(l) == 0 {
		return b
	}
	newLine := l[:col] + l[col+1:]
	lines := copyLines(b.Lines)
	lines[line] = newLine
	newCol := clampCol(newLine, col, false)
	return &Buffer{Lines: lines, Cursor: Cursor{Line: line, Col: newCol}}
}

// DeleteCharBefore deletes the character before the cursor (backspace).
func (b *Buffer) DeleteCharBefore() *Buffer {
	line := b.Cursor.Line
	col := b.Cursor.Col
	if col > 0 {
		l := b.Lines[line]
		newLine := l[:col-1] + l[col:]
		lines := copyLines(b.Lines)
		lines[line] = newLine
		return &Buffer{Lines: lines, Cursor: Cursor{Line: line, Col: col - 1}}
	}
	if line > 0 {
		prevLine := b.Lines[line-1]
		curLine := b.Lines[line]
		newCol := len(prevLine)
		lines := copyLines(b.Lines)
		lines[line-1] = prevLine + curLine
		lines = append(lines[:line], lines[line+1:]...)
		return &Buffer{Lines: lines, Cursor: Cursor{Line: line - 1, Col: newCol}}
	}
	return b
}

// SplitLine splits the current line at the cursor (Enter in insert mode).
func (b *Buffer) SplitLine() *Buffer {
	line := b.Cursor.Line
	col := b.Cursor.Col
	l := b.Lines[line]
	lines := make([]string, 0, len(b.Lines)+1)
	lines = append(lines, b.Lines[:line]...)
	lines = append(lines, l[:col], l[col:])
	lines = append(lines, b.Lines[line+1:]...)
	return &Buffer{Lines: lines, Cursor: Cursor{Line: line + 1, Col: 0}}
}

// OpenLineBelow inserts a new line below the cursor.
func (b *Buffer) OpenLineBelow() *Buffer {
	lines := make([]string, 0, len(b.Lines)+1)
	lines = append(lines, b.Lines[:b.Cursor.Line+1]...)
	lines = append(lines, "")
	lines = append(lines, b.Lines[b.Cursor.Line+1:]...)
	return &Buffer{Lines: lines, Cursor: Cursor{Line: b.Cursor.Line + 1, Col: 0}}
}

// OpenLineAbove inserts a new line above the cursor.
func (b *Buffer) OpenLineAbove() *Buffer {
	lines := make([]string, 0, len(b.Lines)+1)
	lines = append(lines, b.Lines[:b.Cursor.Line]...)
	lines = append(lines, "")
	lines = append(lines, b.Lines[b.Cursor.Line:]...)
	return &Buffer{Lines: lines, Cursor: Cursor{Line: b.Cursor.Line, Col: 0}}
}

// DeleteLine deletes the entire current line and returns the deleted text (with trailing newline).
func (b *Buffer) DeleteLine() DeleteResult {
	deleted := b.Lines[b.Cursor.Line]
	lines := copyLines(b.Lines)
	lines = append(lines[:b.Cursor.Line], lines[b.Cursor.Line+1:]...)
	if len(lines) == 0 {
		lines = []string{""}
	}
	line := minInt(b.Cursor.Line, len(lines)-1)
	return DeleteResult{
		Buf:     &Buffer{Lines: lines, Cursor: Cursor{Line: line, Col: 0}},
		Deleted: deleted + "\n",
	}
}

// DeleteToEnd deletes from cursor to end of line (D command).
func (b *Buffer) DeleteToEnd() DeleteResult {
	line := b.Cursor.Line
	col := b.Cursor.Col
	l := b.Lines[line]
	deleted := l[col:]
	lines := copyLines(b.Lines)
	lines[line] = l[:col]
	newCol := maxInt(0, col-1)
	return DeleteResult{
		Buf:     &Buffer{Lines: lines, Cursor: Cursor{Line: line, Col: newCol}},
		Deleted: deleted,
	}
}

// DeleteRange deletes text from cursor `from` to cursor `to` (exclusive end).
func (b *Buffer) DeleteRange(from, to Cursor) DeleteResult {
	f, t := from, to
	if f.Line > t.Line || (f.Line == t.Line && f.Col > t.Col) {
		f, t = t, f
	}

	if f.Line == t.Line {
		l := b.Lines[f.Line]
		deleted := l[f.Col:t.Col]
		newLine := l[:f.Col] + l[t.Col:]
		lines := copyLines(b.Lines)
		lines[f.Line] = newLine
		col := clampCol(newLine, f.Col, false)
		return DeleteResult{
			Buf:     &Buffer{Lines: lines, Cursor: Cursor{Line: f.Line, Col: col}},
			Deleted: deleted,
		}
	}

	// Multi-line delete
	firstLine := b.Lines[f.Line]
	lastLinePart := b.Lines[t.Line]
	deletedParts := []string{firstLine[f.Col:]}
	for i := f.Line + 1; i < t.Line; i++ {
		deletedParts = append(deletedParts, b.Lines[i])
	}
	deletedParts = append(deletedParts, lastLinePart[:t.Col])
	deleted := strings.Join(deletedParts, "\n")

	joined := firstLine[:f.Col] + lastLinePart[t.Col:]
	lines := make([]string, 0, len(b.Lines)-(t.Line-f.Line))
	lines = append(lines, b.Lines[:f.Line]...)
	lines = append(lines, joined)
	lines = append(lines, b.Lines[t.Line+1:]...)
	if len(lines) == 0 {
		lines = []string{""}
	}
	col := clampCol(joined, f.Col, false)
	return DeleteResult{
		Buf:     &Buffer{Lines: lines, Cursor: Cursor{Line: f.Line, Col: col}},
		Deleted: deleted,
	}
}

// DeleteLines deletes lines from start to end (inclusive).
func (b *Buffer) DeleteLines(start, end int) DeleteResult {
	s := maxInt(0, minInt(start, end))
	e := minInt(b.LastLine(), maxInt(start, end))
	deletedLines := b.Lines[s : e+1]
	deleted := strings.Join(deletedLines, "\n") + "\n"
	lines := make([]string, 0, len(b.Lines)-(e-s+1))
	lines = append(lines, b.Lines[:s]...)
	lines = append(lines, b.Lines[e+1:]...)
	if len(lines) == 0 {
		lines = []string{""}
	}
	line := minInt(s, len(lines)-1)
	return DeleteResult{
		Buf:     &Buffer{Lines: lines, Cursor: Cursor{Line: line, Col: 0}},
		Deleted: deleted,
	}
}

// JoinLines joins the current line with the next line (J command).
func (b *Buffer) JoinLines() *Buffer {
	line := b.Cursor.Line
	if line >= b.LastLine() {
		return b
	}
	cur := b.Lines[line]
	next := strings.TrimLeft(b.Lines[line+1], " \t")
	joinCol := len(cur)
	var joined string
	if next != "" {
		joined = cur + " " + next
	} else {
		joined = cur
	}
	lines := make([]string, 0, len(b.Lines)-1)
	lines = append(lines, b.Lines[:line]...)
	lines = append(lines, joined)
	lines = append(lines, b.Lines[line+2:]...)
	return &Buffer{Lines: lines, Cursor: Cursor{Line: line, Col: joinCol}}
}

// ReplaceChar replaces the character at the cursor with ch (r command).
func (b *Buffer) ReplaceChar(ch rune) *Buffer {
	line := b.Cursor.Line
	col := b.Cursor.Col
	l := b.Lines[line]
	if col >= len(l) {
		return b
	}
	s := string(ch)
	newLine := l[:col] + s + l[col+1:]
	lines := copyLines(b.Lines)
	lines[line] = newLine
	return &Buffer{Lines: lines, Cursor: Cursor{Line: line, Col: col}}
}

// ToggleCase toggles the case of the character at the cursor (~ command).
func (b *Buffer) ToggleCase() *Buffer {
	line := b.Cursor.Line
	col := b.Cursor.Col
	l := b.Lines[line]
	if col >= len(l) {
		return b
	}
	ch := rune(l[col])
	var toggled rune
	if unicode.IsUpper(ch) {
		toggled = unicode.ToLower(ch)
	} else {
		toggled = unicode.ToUpper(ch)
	}
	newLine := l[:col] + string(toggled) + l[col+1:]
	lines := copyLines(b.Lines)
	lines[line] = newLine
	newCol := minInt(col+1, maxInt(0, len(newLine)-1))
	return &Buffer{Lines: lines, Cursor: Cursor{Line: line, Col: newCol}}
}

// PutAfter pastes text after the cursor (p command).
func (b *Buffer) PutAfter(text string) *Buffer {
	if strings.HasSuffix(text, "\n") {
		pasteLines := strings.Split(text[:len(text)-1], "\n")
		lines := make([]string, 0, len(b.Lines)+len(pasteLines))
		lines = append(lines, b.Lines[:b.Cursor.Line+1]...)
		lines = append(lines, pasteLines...)
		lines = append(lines, b.Lines[b.Cursor.Line+1:]...)
		return &Buffer{Lines: lines, Cursor: Cursor{Line: b.Cursor.Line + 1, Col: 0}}
	}
	return b.MoveTo(b.Cursor.Line, b.Cursor.Col+1, true).InsertText(text)
}

// PutBefore pastes text before the cursor (P command).
func (b *Buffer) PutBefore(text string) *Buffer {
	if strings.HasSuffix(text, "\n") {
		pasteLines := strings.Split(text[:len(text)-1], "\n")
		lines := make([]string, 0, len(b.Lines)+len(pasteLines))
		lines = append(lines, b.Lines[:b.Cursor.Line]...)
		lines = append(lines, pasteLines...)
		lines = append(lines, b.Lines[b.Cursor.Line:]...)
		return &Buffer{Lines: lines, Cursor: Cursor{Line: b.Cursor.Line, Col: 0}}
	}
	return b.InsertText(text)
}

// --- Selection helpers ---

// TextInRange returns text from cursor `from` to cursor `to` (exclusive end).
func (b *Buffer) TextInRange(from, to Cursor) string {
	f, t := from, to
	if f.Line > t.Line || (f.Line == t.Line && f.Col > t.Col) {
		f, t = t, f
	}
	if f.Line == t.Line {
		return b.Lines[f.Line][f.Col:t.Col]
	}
	parts := []string{b.Lines[f.Line][f.Col:]}
	for i := f.Line + 1; i < t.Line; i++ {
		parts = append(parts, b.Lines[i])
	}
	parts = append(parts, b.Lines[t.Line][:t.Col])
	return strings.Join(parts, "\n")
}

// LinesInRange returns full lines from start to end (inclusive), with trailing newline.
func (b *Buffer) LinesInRange(start, end int) string {
	s := maxInt(0, minInt(start, end))
	e := minInt(b.LastLine(), maxInt(start, end))
	return strings.Join(b.Lines[s:e+1], "\n") + "\n"
}
