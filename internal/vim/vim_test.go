package vim

import (
	"testing"

	"github.com/sour4bh/turbobook/internal/buffer"
)

// --- Test helpers ---

// key creates a KeyEvent for a printable character.
func key(k string) KeyEvent {
	char := ""
	if len(k) == 1 {
		char = k
	}
	return KeyEvent{Key: k, Char: char}
}

// ctrl creates a KeyEvent for a Ctrl+key combination.
func ctrl(k string) KeyEvent {
	return KeyEvent{Key: k, Ctrl: true}
}

type vimTestResult struct {
	vim    VimState
	buf    *buffer.Buffer
	text   string
	action VimAction
	cursor buffer.Cursor
}

// vimTest runs a sequence of keys through the vim layer.
func vimTest(t *testing.T, text string, keys []KeyEvent, opts ...vimTestOpt) vimTestResult {
	t.Helper()
	var o vimTestOpts
	for _, opt := range opts {
		opt(&o)
	}
	buf := buffer.NewBuffer(text)
	if o.cursorLine != 0 || o.cursorCol != 0 {
		buf = buf.MoveTo(o.cursorLine, o.cursorCol, false)
	}
	v := NewVimState()
	if o.startVim != nil {
		v = *o.startVim
	}
	var lastAction VimAction
	for _, k := range keys {
		result := HandleVimKey(v, k, buf)
		v = result.Vim
		buf = result.Buffer
		lastAction = result.Action
	}
	return vimTestResult{
		vim:    v,
		buf:    buf,
		text:   buf.Text(),
		action: lastAction,
		cursor: buf.Cursor,
	}
}

type vimTestOpts struct {
	startVim   *VimState
	cursorLine int
	cursorCol  int
}

type vimTestOpt func(*vimTestOpts)

func withCursor(line, col int) vimTestOpt {
	return func(o *vimTestOpts) {
		o.cursorLine = line
		o.cursorCol = col
	}
}

func withVim(v VimState) vimTestOpt {
	return func(o *vimTestOpts) {
		o.startVim = &v
	}
}

// --- Tests ---

func TestNormalModeMotions(t *testing.T) {
	t.Run("hjkl movement", func(t *testing.T) {
		r := vimTest(t, "hello\nworld", []KeyEvent{key("j"), key("l"), key("l")})
		if r.cursor.Line != 1 || r.cursor.Col != 2 {
			t.Fatalf("expected {1,2}, got {%d,%d}", r.cursor.Line, r.cursor.Col)
		}
	})

	t.Run("w moves to next word", func(t *testing.T) {
		r := vimTest(t, "hello world foo", []KeyEvent{key("w")})
		if r.cursor.Col != 6 {
			t.Fatalf("expected col 6, got %d", r.cursor.Col)
		}
	})

	t.Run("b moves back a word", func(t *testing.T) {
		r := vimTest(t, "hello world", []KeyEvent{key("b")}, withCursor(0, 8))
		if r.cursor.Col != 6 {
			t.Fatalf("expected col 6, got %d", r.cursor.Col)
		}
	})

	t.Run("e moves to end of word", func(t *testing.T) {
		r := vimTest(t, "hello world", []KeyEvent{key("e")})
		if r.cursor.Col != 4 {
			t.Fatalf("expected col 4, got %d", r.cursor.Col)
		}
	})

	t.Run("0 moves to line start", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{key("0")}, withCursor(0, 3))
		if r.cursor.Col != 0 {
			t.Fatalf("expected col 0, got %d", r.cursor.Col)
		}
	})

	t.Run("$ moves to line end", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{key("$")})
		if r.cursor.Col != 4 {
			t.Fatalf("expected col 4, got %d", r.cursor.Col)
		}
	})

	t.Run("^ moves to first non-blank", func(t *testing.T) {
		r := vimTest(t, "  hello", []KeyEvent{key("^")})
		if r.cursor.Col != 2 {
			t.Fatalf("expected col 2, got %d", r.cursor.Col)
		}
	})

	t.Run("G moves to last line", func(t *testing.T) {
		r := vimTest(t, "a\nb\nc", []KeyEvent{key("G")})
		if r.cursor.Line != 2 {
			t.Fatalf("expected line 2, got %d", r.cursor.Line)
		}
	})

	t.Run("3G moves to line 3", func(t *testing.T) {
		r := vimTest(t, "a\nb\nc\nd", []KeyEvent{key("3"), key("G")})
		if r.cursor.Line != 2 {
			t.Fatalf("expected line 2, got %d", r.cursor.Line)
		}
	})

	t.Run("{ moves paragraph backward", func(t *testing.T) {
		r := vimTest(t, "a\nb\n\nc\nd", []KeyEvent{key("{")}, withCursor(4, 0))
		if r.cursor.Line != 3 {
			t.Fatalf("expected line 3, got %d", r.cursor.Line)
		}
	})

	t.Run("} moves paragraph forward", func(t *testing.T) {
		r := vimTest(t, "a\nb\n\nc\nd", []KeyEvent{key("}")})
		if r.cursor.Line != 3 {
			t.Fatalf("expected line 3, got %d", r.cursor.Line)
		}
	})

	t.Run("gg moves to top", func(t *testing.T) {
		r := vimTest(t, "a\nb\nc", []KeyEvent{key("g"), key("g")}, withCursor(2, 0))
		if r.cursor.Line != 0 || r.cursor.Col != 0 {
			t.Fatalf("expected {0,0}, got {%d,%d}", r.cursor.Line, r.cursor.Col)
		}
	})

	t.Run("3gg moves to line 3", func(t *testing.T) {
		r := vimTest(t, "a\nb\nc\nd", []KeyEvent{key("3"), key("g"), key("g")})
		if r.cursor.Line != 2 {
			t.Fatalf("expected line 2, got %d", r.cursor.Line)
		}
	})
}

func TestNormalModeCountPrefix(t *testing.T) {
	t.Run("3j moves down 3 lines", func(t *testing.T) {
		r := vimTest(t, "a\nb\nc\nd\ne", []KeyEvent{key("3"), key("j")})
		if r.cursor.Line != 3 {
			t.Fatalf("expected line 3, got %d", r.cursor.Line)
		}
	})

	t.Run("2w moves 2 words forward", func(t *testing.T) {
		r := vimTest(t, "one two three four", []KeyEvent{key("2"), key("w")})
		if r.cursor.Col != 8 {
			t.Fatalf("expected col 8, got %d", r.cursor.Col)
		}
	})
}

func TestNormalModeInsertTransitions(t *testing.T) {
	t.Run("i enters insert mode", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{key("i")})
		if r.vim.Mode != ModeInsert {
			t.Fatalf("expected insert mode, got %s", r.vim.Mode)
		}
	})

	t.Run("a enters insert after cursor", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{key("a")})
		if r.vim.Mode != ModeInsert {
			t.Fatalf("expected insert mode, got %s", r.vim.Mode)
		}
		if r.cursor.Col != 1 {
			t.Fatalf("expected col 1, got %d", r.cursor.Col)
		}
	})

	t.Run("A enters insert at end of line", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{key("A")})
		if r.vim.Mode != ModeInsert {
			t.Fatalf("expected insert mode, got %s", r.vim.Mode)
		}
		if r.cursor.Col != 5 {
			t.Fatalf("expected col 5, got %d", r.cursor.Col)
		}
	})

	t.Run("I enters insert at first non-blank", func(t *testing.T) {
		r := vimTest(t, "  hello", []KeyEvent{key("I")})
		if r.vim.Mode != ModeInsert {
			t.Fatalf("expected insert mode, got %s", r.vim.Mode)
		}
		if r.cursor.Col != 2 {
			t.Fatalf("expected col 2, got %d", r.cursor.Col)
		}
	})

	t.Run("o opens line below", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{key("o")})
		if r.vim.Mode != ModeInsert {
			t.Fatalf("expected insert mode, got %s", r.vim.Mode)
		}
		if r.text != "hello\n" {
			t.Fatalf("expected %q, got %q", "hello\n", r.text)
		}
		if r.cursor.Line != 1 || r.cursor.Col != 0 {
			t.Fatalf("expected {1,0}, got {%d,%d}", r.cursor.Line, r.cursor.Col)
		}
	})

	t.Run("O opens line above", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{key("O")})
		if r.vim.Mode != ModeInsert {
			t.Fatalf("expected insert mode, got %s", r.vim.Mode)
		}
		if r.text != "\nhello" {
			t.Fatalf("expected %q, got %q", "\nhello", r.text)
		}
		if r.cursor.Line != 0 || r.cursor.Col != 0 {
			t.Fatalf("expected {0,0}, got {%d,%d}", r.cursor.Line, r.cursor.Col)
		}
	})
}

func TestNormalModeEditingCommands(t *testing.T) {
	t.Run("x deletes char at cursor", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{key("x")})
		if r.text != "ello" {
			t.Fatalf("expected %q, got %q", "ello", r.text)
		}
	})

	t.Run("3x deletes 3 chars", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{key("3"), key("x")})
		if r.text != "lo" {
			t.Fatalf("expected %q, got %q", "lo", r.text)
		}
	})

	t.Run("D deletes to end of line", func(t *testing.T) {
		r := vimTest(t, "hello world", []KeyEvent{key("D")}, withCursor(0, 5))
		if r.text != "hello" {
			t.Fatalf("expected %q, got %q", "hello", r.text)
		}
	})

	t.Run("C changes to end of line", func(t *testing.T) {
		r := vimTest(t, "hello world", []KeyEvent{key("C")}, withCursor(0, 5))
		if r.text != "hello" {
			t.Fatalf("expected %q, got %q", "hello", r.text)
		}
		if r.vim.Mode != ModeInsert {
			t.Fatalf("expected insert mode, got %s", r.vim.Mode)
		}
	})

	t.Run("J joins lines", func(t *testing.T) {
		r := vimTest(t, "hello\n  world", []KeyEvent{key("J")})
		if r.text != "hello world" {
			t.Fatalf("expected %q, got %q", "hello world", r.text)
		}
	})

	t.Run("~ toggles case", func(t *testing.T) {
		r := vimTest(t, "Hello", []KeyEvent{key("~")})
		if r.text != "hello" {
			t.Fatalf("expected %q, got %q", "hello", r.text)
		}
		if r.cursor.Col != 1 {
			t.Fatalf("expected col 1, got %d", r.cursor.Col)
		}
	})

	t.Run("r replaces char", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{key("r"), key("a")})
		if r.text != "aello" {
			t.Fatalf("expected %q, got %q", "aello", r.text)
		}
		if r.vim.Mode != ModeNormal {
			t.Fatalf("expected normal mode, got %s", r.vim.Mode)
		}
	})
}

func TestNormalModeDdYyP(t *testing.T) {
	t.Run("dd deletes current line", func(t *testing.T) {
		r := vimTest(t, "hello\nworld\nfoo", []KeyEvent{key("d"), key("d")})
		if r.text != "world\nfoo" {
			t.Fatalf("expected %q, got %q", "world\nfoo", r.text)
		}
	})

	t.Run("2dd deletes 2 lines", func(t *testing.T) {
		r := vimTest(t, "a\nb\nc\nd", []KeyEvent{key("2"), key("d"), key("d")})
		if r.text != "c\nd" {
			t.Fatalf("expected %q, got %q", "c\nd", r.text)
		}
	})

	t.Run("yy + p yanks and pastes line", func(t *testing.T) {
		r := vimTest(t, "hello\nworld", []KeyEvent{key("y"), key("y"), key("p")})
		if r.text != "hello\nhello\nworld" {
			t.Fatalf("expected %q, got %q", "hello\nhello\nworld", r.text)
		}
	})

	t.Run("Y yanks line", func(t *testing.T) {
		r := vimTest(t, "hello\nworld", []KeyEvent{key("Y"), key("j"), key("p")})
		if r.text != "hello\nworld\nhello" {
			t.Fatalf("expected %q, got %q", "hello\nworld\nhello", r.text)
		}
	})

	t.Run("P pastes before", func(t *testing.T) {
		r := vimTest(t, "hello\nworld", []KeyEvent{key("y"), key("y"), key("j"), key("P")})
		if r.text != "hello\nhello\nworld" {
			t.Fatalf("expected %q, got %q", "hello\nhello\nworld", r.text)
		}
	})
}

func TestNormalModeOperatorsWithMotions(t *testing.T) {
	t.Run("dw deletes a word", func(t *testing.T) {
		r := vimTest(t, "hello world", []KeyEvent{key("d"), key("w")})
		if r.text != "world" {
			t.Fatalf("expected %q, got %q", "world", r.text)
		}
	})

	t.Run("d$ deletes to end of line", func(t *testing.T) {
		r := vimTest(t, "hello world", []KeyEvent{key("d"), key("$")}, withCursor(0, 5))
		if r.text != "hello" {
			t.Fatalf("expected %q, got %q", "hello", r.text)
		}
	})

	t.Run("cw changes a word and enters insert", func(t *testing.T) {
		r := vimTest(t, "hello world", []KeyEvent{key("c"), key("w")})
		if r.text != "world" {
			t.Fatalf("expected %q, got %q", "world", r.text)
		}
		if r.vim.Mode != ModeInsert {
			t.Fatalf("expected insert mode, got %s", r.vim.Mode)
		}
	})

	t.Run("yw yanks a word", func(t *testing.T) {
		r := vimTest(t, "hello world", []KeyEvent{key("y"), key("w")})
		reg, ok := r.vim.Registers["\""]
		if !ok || reg.Text != "hello " {
			t.Fatalf("expected register to contain %q, got %q", "hello ", reg.Text)
		}
		if r.text != "hello world" {
			t.Fatalf("expected text unchanged, got %q", r.text)
		}
	})

	t.Run("cc changes entire line", func(t *testing.T) {
		r := vimTest(t, "hello\nworld", []KeyEvent{key("c"), key("c")})
		if r.text != "\nworld" {
			t.Fatalf("expected %q, got %q", "\nworld", r.text)
		}
		if r.vim.Mode != ModeInsert {
			t.Fatalf("expected insert mode, got %s", r.vim.Mode)
		}
	})

	t.Run("dl deletes exactly one char", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{key("d"), key("l")})
		if r.text != "ello" {
			t.Fatalf("expected %q, got %q", "ello", r.text)
		}
	})

	t.Run("de deletes to end of word (inclusive)", func(t *testing.T) {
		r := vimTest(t, "hello world", []KeyEvent{key("d"), key("e")})
		if r.text != " world" {
			t.Fatalf("expected %q, got %q", " world", r.text)
		}
	})

	t.Run("C places cursor at deletion point for insert", func(t *testing.T) {
		r := vimTest(t, "hello world", []KeyEvent{key("C")}, withCursor(0, 5))
		if r.text != "hello" {
			t.Fatalf("expected %q, got %q", "hello", r.text)
		}
		if r.vim.Mode != ModeInsert {
			t.Fatalf("expected insert mode, got %s", r.vim.Mode)
		}
		if r.cursor.Col != 5 {
			t.Fatalf("expected col 5, got %d", r.cursor.Col)
		}
	})

	t.Run("2d3w deletes 6 words worth", func(t *testing.T) {
		r := vimTest(t, "a b c d e f g h", []KeyEvent{key("2"), key("d"), key("3"), key("w")})
		if r.text != "g h" {
			t.Fatalf("expected %q, got %q", "g h", r.text)
		}
	})

	t.Run("diw cancels operator (text objects not implemented)", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{key("d"), key("i"), key("w")})
		// d enters operator-pending, i cancels it, w moves cursor
		if r.text != "hello" {
			t.Fatalf("expected text unchanged, got %q", r.text)
		}
		if r.vim.Mode != ModeNormal {
			t.Fatalf("expected normal mode, got %s", r.vim.Mode)
		}
	})
}

func TestNormalModeFindChar(t *testing.T) {
	t.Run("f finds char forward", func(t *testing.T) {
		r := vimTest(t, "hello world", []KeyEvent{key("f"), key("w")})
		if r.cursor.Col != 6 {
			t.Fatalf("expected col 6, got %d", r.cursor.Col)
		}
	})

	t.Run("F finds char backward", func(t *testing.T) {
		r := vimTest(t, "hello world", []KeyEvent{key("F"), key("l")}, withCursor(0, 10))
		if r.cursor.Col != 9 {
			t.Fatalf("expected col 9, got %d", r.cursor.Col)
		}
	})

	t.Run("t goes till char", func(t *testing.T) {
		r := vimTest(t, "hello world", []KeyEvent{key("t"), key("w")})
		if r.cursor.Col != 5 {
			t.Fatalf("expected col 5, got %d", r.cursor.Col)
		}
	})

	t.Run("; repeats last find", func(t *testing.T) {
		r := vimTest(t, "abcabc", []KeyEvent{key("f"), key("b"), key(";")})
		if r.cursor.Col != 4 {
			t.Fatalf("expected col 4, got %d", r.cursor.Col)
		}
	})

	t.Run(", repeats last find reversed", func(t *testing.T) {
		r := vimTest(t, "abcabc", []KeyEvent{key("f"), key("b"), key(";"), key(",")})
		if r.cursor.Col != 1 {
			t.Fatalf("expected col 1, got %d", r.cursor.Col)
		}
	})
}

func TestNormalModeSearch(t *testing.T) {
	t.Run("n repeats forward search", func(t *testing.T) {
		v := NewVimState()
		v.SearchQuery = "foo"
		v.SearchDir = "forward"
		r := vimTest(t, "foo bar foo baz", []KeyEvent{key("n")}, withVim(v))
		if r.cursor.Col != 8 {
			t.Fatalf("expected col 8, got %d", r.cursor.Col)
		}
	})

	t.Run("N repeats backward search", func(t *testing.T) {
		v := NewVimState()
		v.SearchQuery = "foo"
		v.SearchDir = "forward"
		r := vimTest(t, "foo bar foo baz", []KeyEvent{key("N")}, withVim(v), withCursor(0, 8))
		if r.cursor.Col != 0 {
			t.Fatalf("expected col 0, got %d", r.cursor.Col)
		}
	})
}

func TestNormalModeCommandExecuteActions(t *testing.T) {
	t.Run(": enters command mode", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{key(":")})
		if r.action.Type != ActionEnterCommand {
			t.Fatalf("expected ActionEnterCommand, got %d", r.action.Type)
		}
	})

	t.Run("Ctrl+Enter triggers execute", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{ctrl("enter")})
		if r.action.Type != ActionExecuteCell {
			t.Fatalf("expected ActionExecuteCell, got %d", r.action.Type)
		}
	})

	t.Run("Ctrl+D exits cell", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{ctrl("d")})
		if r.action.Type != ActionExitCell {
			t.Fatalf("expected ActionExitCell, got %d", r.action.Type)
		}
	})
}

func TestInsertMode(t *testing.T) {
	t.Run("typing inserts characters", func(t *testing.T) {
		r := vimTest(t, "", []KeyEvent{key("i"), key("h"), key("i")})
		if r.text != "hi" {
			t.Fatalf("expected %q, got %q", "hi", r.text)
		}
		if r.vim.Mode != ModeInsert {
			t.Fatalf("expected insert mode, got %s", r.vim.Mode)
		}
	})

	t.Run("backspace deletes char before cursor", func(t *testing.T) {
		r := vimTest(t, "", []KeyEvent{key("i"), key("h"), key("e"), key("backspace")})
		if r.text != "h" {
			t.Fatalf("expected %q, got %q", "h", r.text)
		}
	})

	t.Run("enter splits line", func(t *testing.T) {
		r := vimTest(t, "", []KeyEvent{key("i"), key("a"), key("b"), key("enter"), key("c")})
		if r.text != "ab\nc" {
			t.Fatalf("expected %q, got %q", "ab\nc", r.text)
		}
	})

	t.Run("escape returns to normal mode", func(t *testing.T) {
		r := vimTest(t, "", []KeyEvent{key("i"), key("h"), key("e"), key("l"), key("l"), key("o"), key("escape")})
		if r.text != "hello" {
			t.Fatalf("expected %q, got %q", "hello", r.text)
		}
		if r.vim.Mode != ModeNormal {
			t.Fatalf("expected normal mode, got %s", r.vim.Mode)
		}
		if r.cursor.Col != 4 {
			t.Fatalf("expected col 4, got %d", r.cursor.Col)
		}
	})

	t.Run("Ctrl+[ returns to normal mode", func(t *testing.T) {
		r := vimTest(t, "", []KeyEvent{key("i"), key("a"), ctrl("[")})
		if r.vim.Mode != ModeNormal {
			t.Fatalf("expected normal mode, got %s", r.vim.Mode)
		}
	})

	t.Run("tab inserts 4 spaces", func(t *testing.T) {
		r := vimTest(t, "", []KeyEvent{key("i"), key("tab")})
		if r.text != "    " {
			t.Fatalf("expected %q, got %q", "    ", r.text)
		}
	})

	t.Run("Ctrl+w deletes word backward", func(t *testing.T) {
		r := vimTest(t, "", []KeyEvent{key("i"), key("h"), key("e"), key("l"), key("l"), key("o"), key(" "), key("w"), ctrl("w")})
		if r.text != "hello " {
			t.Fatalf("expected %q, got %q", "hello ", r.text)
		}
	})

	t.Run("Ctrl+u deletes to line start", func(t *testing.T) {
		r := vimTest(t, "", []KeyEvent{key("i"), key("h"), key("e"), key("l"), key("l"), key("o"), ctrl("u")})
		if r.text != "" {
			t.Fatalf("expected %q, got %q", "", r.text)
		}
	})

	t.Run("Ctrl+Enter executes from insert mode", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{key("i"), ctrl("enter")})
		if r.action.Type != ActionExecuteCell {
			t.Fatalf("expected ActionExecuteCell, got %d", r.action.Type)
		}
	})
}

func TestVisualMode(t *testing.T) {
	t.Run("v enters visual mode", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{key("v")})
		if r.vim.Mode != ModeVisual {
			t.Fatalf("expected visual mode, got %s", r.vim.Mode)
		}
		if r.vim.VisualAnchor == nil || r.vim.VisualAnchor.Line != 0 || r.vim.VisualAnchor.Col != 0 {
			t.Fatalf("expected anchor {0,0}, got %v", r.vim.VisualAnchor)
		}
	})

	t.Run("V enters visual-line mode", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{key("V")})
		if r.vim.Mode != ModeVisualLine {
			t.Fatalf("expected visual-line mode, got %s", r.vim.Mode)
		}
	})

	t.Run("escape exits visual mode", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{key("v"), key("escape")})
		if r.vim.Mode != ModeNormal {
			t.Fatalf("expected normal mode, got %s", r.vim.Mode)
		}
	})

	t.Run("d in visual deletes selection", func(t *testing.T) {
		r := vimTest(t, "hello world", []KeyEvent{key("v"), key("l"), key("l"), key("l"), key("l"), key("d")})
		if r.text != " world" {
			t.Fatalf("expected %q, got %q", " world", r.text)
		}
		if r.vim.Mode != ModeNormal {
			t.Fatalf("expected normal mode, got %s", r.vim.Mode)
		}
	})

	t.Run("y in visual yanks selection", func(t *testing.T) {
		r := vimTest(t, "hello world", []KeyEvent{key("v"), key("l"), key("l"), key("l"), key("l"), key("y")})
		reg, ok := r.vim.Registers["\""]
		if !ok || reg.Text != "hello" {
			t.Fatalf("expected register %q, got %q", "hello", reg.Text)
		}
		if r.text != "hello world" {
			t.Fatalf("expected text unchanged, got %q", r.text)
		}
	})

	t.Run("c in visual changes selection", func(t *testing.T) {
		r := vimTest(t, "hello world", []KeyEvent{key("v"), key("l"), key("l"), key("l"), key("l"), key("c")})
		if r.text != " world" {
			t.Fatalf("expected %q, got %q", " world", r.text)
		}
		if r.vim.Mode != ModeInsert {
			t.Fatalf("expected insert mode, got %s", r.vim.Mode)
		}
	})

	t.Run("V + d deletes whole line", func(t *testing.T) {
		r := vimTest(t, "hello\nworld\nfoo", []KeyEvent{key("V"), key("d")})
		if r.text != "world\nfoo" {
			t.Fatalf("expected %q, got %q", "world\nfoo", r.text)
		}
	})

	t.Run("V + j + d deletes two lines", func(t *testing.T) {
		r := vimTest(t, "a\nb\nc\nd", []KeyEvent{key("V"), key("j"), key("d")})
		if r.text != "c\nd" {
			t.Fatalf("expected %q, got %q", "c\nd", r.text)
		}
	})

	t.Run("d in visual backward selection deletes correctly", func(t *testing.T) {
		r := vimTest(t, "hello world", []KeyEvent{key("$"), key("v"), key("h"), key("h"), key("h"), key("d")})
		// At col 10 ($), v enters visual, hhh goes to col 7, d deletes cols 7-10
		if r.text != "hello w" {
			t.Fatalf("expected %q, got %q", "hello w", r.text)
		}
	})
}

func TestSearchMode(t *testing.T) {
	t.Run("/ enters search mode", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{key("/")})
		if r.vim.Mode != ModeSearch {
			t.Fatalf("expected search mode, got %s", r.vim.Mode)
		}
		if r.vim.SearchDir != "forward" {
			t.Fatalf("expected forward, got %s", r.vim.SearchDir)
		}
	})

	t.Run("? enters backward search", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{key("?")})
		if r.vim.Mode != ModeSearch {
			t.Fatalf("expected search mode, got %s", r.vim.Mode)
		}
		if r.vim.SearchDir != "backward" {
			t.Fatalf("expected backward, got %s", r.vim.SearchDir)
		}
	})

	t.Run("typing builds search query", func(t *testing.T) {
		r := vimTest(t, "hello world", []KeyEvent{key("/"), key("w"), key("o")})
		if r.vim.SearchBuf != "wo" {
			t.Fatalf("expected %q, got %q", "wo", r.vim.SearchBuf)
		}
		if r.action.Type != ActionSearchUpdate || r.action.Query != "wo" {
			t.Fatalf("expected search-update with query 'wo', got %+v", r.action)
		}
	})

	t.Run("enter commits search and finds", func(t *testing.T) {
		r := vimTest(t, "hello world", []KeyEvent{key("/"), key("w"), key("o"), key("r"), key("enter")})
		if r.vim.Mode != ModeNormal {
			t.Fatalf("expected normal mode, got %s", r.vim.Mode)
		}
		if r.vim.SearchQuery != "wor" {
			t.Fatalf("expected query %q, got %q", "wor", r.vim.SearchQuery)
		}
		if r.cursor.Col != 6 {
			t.Fatalf("expected col 6, got %d", r.cursor.Col)
		}
	})

	t.Run("escape cancels search", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{key("/"), key("h"), key("escape")})
		if r.vim.Mode != ModeNormal {
			t.Fatalf("expected normal mode, got %s", r.vim.Mode)
		}
		if r.vim.SearchBuf != "" {
			t.Fatalf("expected empty search buffer, got %q", r.vim.SearchBuf)
		}
	})

	t.Run("backspace deletes from search buffer", func(t *testing.T) {
		r := vimTest(t, "hello", []KeyEvent{key("/"), key("h"), key("e"), key("backspace")})
		if r.vim.SearchBuf != "h" {
			t.Fatalf("expected %q, got %q", "h", r.vim.SearchBuf)
		}
	})
}
