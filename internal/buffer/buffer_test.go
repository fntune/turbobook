package buffer

import (
	"testing"
)

func TestNewBuffer(t *testing.T) {
	t.Run("creates empty buffer with one empty line", func(t *testing.T) {
		buf := NewBuffer("")
		if len(buf.Lines) != 1 || buf.Lines[0] != "" {
			t.Fatalf("expected [\"\"], got %v", buf.Lines)
		}
		if buf.Cursor.Line != 0 || buf.Cursor.Col != 0 {
			t.Fatalf("expected cursor {0,0}, got %v", buf.Cursor)
		}
	})

	t.Run("creates buffer from text", func(t *testing.T) {
		buf := NewBuffer("hello\nworld")
		if len(buf.Lines) != 2 || buf.Lines[0] != "hello" || buf.Lines[1] != "world" {
			t.Fatalf("expected [hello, world], got %v", buf.Lines)
		}
		if buf.Cursor.Line != 0 || buf.Cursor.Col != 0 {
			t.Fatalf("expected cursor {0,0}, got %v", buf.Cursor)
		}
	})

	t.Run("handles single line", func(t *testing.T) {
		buf := NewBuffer("hello")
		if len(buf.Lines) != 1 || buf.Lines[0] != "hello" {
			t.Fatalf("expected [hello], got %v", buf.Lines)
		}
	})
}

func TestText(t *testing.T) {
	t.Run("round-trips text", func(t *testing.T) {
		text := "hello\nworld\nfoo"
		got := NewBuffer(text).Text()
		if got != text {
			t.Fatalf("expected %q, got %q", text, got)
		}
	})
}

func TestLineCount(t *testing.T) {
	t.Run("returns number of lines", func(t *testing.T) {
		got := NewBuffer("a\nb\nc").LineCount()
		if got != 3 {
			t.Fatalf("expected 3, got %d", got)
		}
	})
}

func TestCurrentLine(t *testing.T) {
	t.Run("returns current line text", func(t *testing.T) {
		buf := NewBuffer("hello\nworld").MoveTo(1, 0, false)
		got := buf.CurrentLine()
		if got != "world" {
			t.Fatalf("expected \"world\", got %q", got)
		}
	})
}

func TestClampCursor(t *testing.T) {
	t.Run("clamps col past end of line in normal mode", func(t *testing.T) {
		buf := &Buffer{Lines: []string{"abc"}, Cursor: Cursor{Line: 0, Col: 10}}
		clamped := buf.ClampCursor(false)
		if clamped.Cursor.Col != 2 {
			t.Fatalf("expected col 2, got %d", clamped.Cursor.Col)
		}
	})

	t.Run("allows col at end in insert mode", func(t *testing.T) {
		buf := &Buffer{Lines: []string{"abc"}, Cursor: Cursor{Line: 0, Col: 10}}
		clamped := buf.ClampCursor(true)
		if clamped.Cursor.Col != 3 {
			t.Fatalf("expected col 3, got %d", clamped.Cursor.Col)
		}
	})

	t.Run("clamps line past end", func(t *testing.T) {
		buf := &Buffer{Lines: []string{"a", "b"}, Cursor: Cursor{Line: 5, Col: 0}}
		clamped := buf.ClampCursor(false)
		if clamped.Cursor.Line != 1 {
			t.Fatalf("expected line 1, got %d", clamped.Cursor.Line)
		}
	})

	t.Run("returns same ref if already valid", func(t *testing.T) {
		buf := &Buffer{Lines: []string{"abc"}, Cursor: Cursor{Line: 0, Col: 1}}
		clamped := buf.ClampCursor(false)
		if clamped != buf {
			t.Fatal("expected same pointer for already-valid cursor")
		}
	})
}

func TestCursorMovement(t *testing.T) {
	buf := NewBuffer("hello\nworld\nfoo")

	t.Run("moveLeft clamps at 0", func(t *testing.T) {
		got := buf.MoveLeft().Cursor.Col
		if got != 0 {
			t.Fatalf("expected col 0, got %d", got)
		}
	})

	t.Run("moveRight", func(t *testing.T) {
		got := buf.MoveRight(false).Cursor.Col
		if got != 1 {
			t.Fatalf("expected col 1, got %d", got)
		}
	})

	t.Run("moveRight clamps at end in normal mode", func(t *testing.T) {
		b := buf.MoveTo(0, 4, false)
		got := b.MoveRight(false).Cursor.Col
		if got != 4 {
			t.Fatalf("expected col 4, got %d", got)
		}
	})

	t.Run("moveRight allows end in insert mode", func(t *testing.T) {
		b := buf.MoveTo(0, 4, false)
		got := b.MoveRight(true).Cursor.Col
		if got != 5 {
			t.Fatalf("expected col 5, got %d", got)
		}
	})

	t.Run("moveDown/moveUp", func(t *testing.T) {
		down := buf.MoveDown()
		if down.Cursor.Line != 1 {
			t.Fatalf("expected line 1, got %d", down.Cursor.Line)
		}
		up := down.MoveUp()
		if up.Cursor.Line != 0 {
			t.Fatalf("expected line 0, got %d", up.Cursor.Line)
		}
	})

	t.Run("moveUp clamps at 0", func(t *testing.T) {
		got := buf.MoveUp().Cursor.Line
		if got != 0 {
			t.Fatalf("expected line 0, got %d", got)
		}
	})

	t.Run("moveDown clamps at last line", func(t *testing.T) {
		b := buf.MoveTo(2, 0, false)
		got := b.MoveDown().Cursor.Line
		if got != 2 {
			t.Fatalf("expected line 2, got %d", got)
		}
	})

	t.Run("moveToLineStart", func(t *testing.T) {
		b := buf.MoveTo(0, 3, false)
		got := b.MoveToLineStart().Cursor.Col
		if got != 0 {
			t.Fatalf("expected col 0, got %d", got)
		}
	})

	t.Run("moveToLineEnd", func(t *testing.T) {
		got := buf.MoveToLineEnd(false).Cursor.Col
		if got != 4 {
			t.Fatalf("expected col 4, got %d", got)
		}
	})

	t.Run("moveToFirstNonBlank", func(t *testing.T) {
		b := NewBuffer("  hello")
		got := b.MoveToFirstNonBlank().Cursor.Col
		if got != 2 {
			t.Fatalf("expected col 2, got %d", got)
		}
	})

	t.Run("moveToTop", func(t *testing.T) {
		b := buf.MoveTo(2, 1, false)
		got := b.MoveToTop()
		if got.Cursor.Line != 0 || got.Cursor.Col != 0 {
			t.Fatalf("expected {0,0}, got %v", got.Cursor)
		}
	})

	t.Run("moveToBottom", func(t *testing.T) {
		got := buf.MoveToBottom().Cursor.Line
		if got != 2 {
			t.Fatalf("expected line 2, got %d", got)
		}
	})
}

func TestWordMovement(t *testing.T) {
	t.Run("moveWordForward", func(t *testing.T) {
		buf := NewBuffer("hello world foo")
		b1 := buf.MoveWordForward()
		if b1.Cursor.Col != 6 {
			t.Fatalf("expected col 6, got %d", b1.Cursor.Col)
		}
		b2 := b1.MoveWordForward()
		if b2.Cursor.Col != 12 {
			t.Fatalf("expected col 12, got %d", b2.Cursor.Col)
		}
	})

	t.Run("moveWordForward across lines", func(t *testing.T) {
		buf := NewBuffer("hello\nworld")
		b := buf.MoveWordForward()
		if b.Cursor.Line != 1 || b.Cursor.Col != 0 {
			t.Fatalf("expected {1,0}, got %v", b.Cursor)
		}
	})

	t.Run("moveWordBackward", func(t *testing.T) {
		buf := NewBuffer("hello world").MoveTo(0, 8, false)
		b := buf.MoveWordBackward()
		if b.Cursor.Col != 6 {
			t.Fatalf("expected col 6, got %d", b.Cursor.Col)
		}
	})

	t.Run("moveWordEnd", func(t *testing.T) {
		buf := NewBuffer("hello world")
		b := buf.MoveWordEnd()
		if b.Cursor.Col != 4 {
			t.Fatalf("expected col 4, got %d", b.Cursor.Col)
		}
	})

	t.Run("moveWORDForward skips punctuation", func(t *testing.T) {
		buf := NewBuffer("hello.world foo")
		b := buf.MoveWORDForward()
		if b.Cursor.Col != 12 {
			t.Fatalf("expected col 12, got %d", b.Cursor.Col)
		}
	})

	t.Run("moveWORDBackward", func(t *testing.T) {
		buf := NewBuffer("hello.world foo").MoveTo(0, 14, false)
		b := buf.MoveWORDBackward()
		if b.Cursor.Col != 12 {
			t.Fatalf("expected col 12, got %d", b.Cursor.Col)
		}
	})

	t.Run("moveWORDEnd", func(t *testing.T) {
		buf := NewBuffer("hello.world foo")
		b := buf.MoveWORDEnd()
		if b.Cursor.Col != 10 {
			t.Fatalf("expected col 10, got %d", b.Cursor.Col)
		}
	})
}

func TestParagraphMovement(t *testing.T) {
	t.Run("moveParagraphForward", func(t *testing.T) {
		buf := NewBuffer("hello\nworld\n\nfoo\nbar")
		b := buf.MoveParagraphForward()
		if b.Cursor.Line != 3 {
			t.Fatalf("expected line 3, got %d", b.Cursor.Line)
		}
	})

	t.Run("moveParagraphBackward", func(t *testing.T) {
		buf := NewBuffer("hello\nworld\n\nfoo\nbar").MoveTo(4, 0, false)
		b := buf.MoveParagraphBackward()
		if b.Cursor.Line != 3 {
			t.Fatalf("expected line 3, got %d", b.Cursor.Line)
		}
	})
}

func TestFindChar(t *testing.T) {
	buf := NewBuffer("hello world")

	t.Run("findCharForward", func(t *testing.T) {
		got := buf.FindCharForward("o").Cursor.Col
		if got != 4 {
			t.Fatalf("expected col 4, got %d", got)
		}
	})

	t.Run("findCharBackward", func(t *testing.T) {
		b := buf.MoveTo(0, 10, false)
		got := b.FindCharBackward("o").Cursor.Col
		if got != 7 {
			t.Fatalf("expected col 7, got %d", got)
		}
	})

	t.Run("tillCharForward", func(t *testing.T) {
		got := buf.TillCharForward("o").Cursor.Col
		if got != 3 {
			t.Fatalf("expected col 3, got %d", got)
		}
	})

	t.Run("tillCharBackward", func(t *testing.T) {
		b := buf.MoveTo(0, 10, false)
		got := b.TillCharBackward("o").Cursor.Col
		if got != 8 {
			t.Fatalf("expected col 8, got %d", got)
		}
	})

	t.Run("returns same buffer if not found", func(t *testing.T) {
		got := buf.FindCharForward("z")
		if got != buf {
			t.Fatal("expected same pointer when char not found")
		}
	})
}

func TestSearch(t *testing.T) {
	t.Run("searchForward finds pattern", func(t *testing.T) {
		buf := NewBuffer("hello world\nfoo bar")
		b, found := buf.SearchForward("foo")
		if !found {
			t.Fatal("expected found=true")
		}
		if b.Cursor.Line != 1 || b.Cursor.Col != 0 {
			t.Fatalf("expected {1,0}, got %v", b.Cursor)
		}
	})

	t.Run("searchForward wraps around", func(t *testing.T) {
		buf := NewBuffer("foo\nbar\nfoo").MoveTo(2, 0, false)
		b, found := buf.SearchForward("foo")
		if !found {
			t.Fatal("expected found=true")
		}
		if b.Cursor.Line != 0 || b.Cursor.Col != 0 {
			t.Fatalf("expected {0,0}, got %v", b.Cursor)
		}
	})

	t.Run("searchBackward finds pattern", func(t *testing.T) {
		buf := NewBuffer("hello world\nfoo bar").MoveTo(1, 3, false)
		b, found := buf.SearchBackward("foo")
		if !found {
			t.Fatal("expected found=true")
		}
		if b.Cursor.Line != 1 || b.Cursor.Col != 0 {
			t.Fatalf("expected {1,0}, got %v", b.Cursor)
		}
	})
}

func TestEditing(t *testing.T) {
	t.Run("insertChar", func(t *testing.T) {
		buf := NewBuffer("hllo").MoveTo(0, 1, true)
		b := buf.InsertChar('e')
		if b.Text() != "hello" {
			t.Fatalf("expected \"hello\", got %q", b.Text())
		}
		if b.Cursor.Col != 2 {
			t.Fatalf("expected col 2, got %d", b.Cursor.Col)
		}
	})

	t.Run("insertText single line", func(t *testing.T) {
		buf := NewBuffer("hd").MoveTo(0, 1, true)
		b := buf.InsertText("ello worl")
		if b.Text() != "hello world" {
			t.Fatalf("expected \"hello world\", got %q", b.Text())
		}
	})

	t.Run("insertText multi-line", func(t *testing.T) {
		buf := NewBuffer("ac").MoveTo(0, 1, true)
		b := buf.InsertText("b\nd\ne")
		if b.Text() != "ab\nd\nec" {
			t.Fatalf("expected \"ab\\nd\\nec\", got %q", b.Text())
		}
	})

	t.Run("deleteCharAt", func(t *testing.T) {
		buf := NewBuffer("hello")
		b := buf.DeleteCharAt()
		if b.Text() != "ello" {
			t.Fatalf("expected \"ello\", got %q", b.Text())
		}
	})

	t.Run("deleteCharAt on empty line is no-op", func(t *testing.T) {
		buf := NewBuffer("")
		got := buf.DeleteCharAt()
		if got != buf {
			t.Fatal("expected same pointer for no-op")
		}
	})

	t.Run("deleteCharBefore (backspace)", func(t *testing.T) {
		buf := NewBuffer("hello").MoveTo(0, 2, true)
		b := buf.DeleteCharBefore()
		if b.Text() != "hllo" {
			t.Fatalf("expected \"hllo\", got %q", b.Text())
		}
		if b.Cursor.Col != 1 {
			t.Fatalf("expected col 1, got %d", b.Cursor.Col)
		}
	})

	t.Run("deleteCharBefore joins lines", func(t *testing.T) {
		buf := NewBuffer("hello\nworld").MoveTo(1, 0, true)
		b := buf.DeleteCharBefore()
		if b.Text() != "helloworld" {
			t.Fatalf("expected \"helloworld\", got %q", b.Text())
		}
		if b.Cursor.Line != 0 || b.Cursor.Col != 5 {
			t.Fatalf("expected {0,5}, got %v", b.Cursor)
		}
	})

	t.Run("splitLine", func(t *testing.T) {
		buf := NewBuffer("hello world").MoveTo(0, 5, true)
		b := buf.SplitLine()
		if b.Text() != "hello\n world" {
			t.Fatalf("expected \"hello\\n world\", got %q", b.Text())
		}
		if b.Cursor.Line != 1 || b.Cursor.Col != 0 {
			t.Fatalf("expected {1,0}, got %v", b.Cursor)
		}
	})

	t.Run("openLineBelow", func(t *testing.T) {
		buf := NewBuffer("hello")
		b := buf.OpenLineBelow()
		if b.Text() != "hello\n" {
			t.Fatalf("expected \"hello\\n\", got %q", b.Text())
		}
		if b.Cursor.Line != 1 || b.Cursor.Col != 0 {
			t.Fatalf("expected {1,0}, got %v", b.Cursor)
		}
	})

	t.Run("openLineAbove", func(t *testing.T) {
		buf := NewBuffer("hello")
		b := buf.OpenLineAbove()
		if b.Text() != "\nhello" {
			t.Fatalf("expected \"\\nhello\", got %q", b.Text())
		}
		if b.Cursor.Line != 0 || b.Cursor.Col != 0 {
			t.Fatalf("expected {0,0}, got %v", b.Cursor)
		}
	})

	t.Run("deleteLine", func(t *testing.T) {
		buf := NewBuffer("hello\nworld\nfoo").MoveTo(1, 0, false)
		res := buf.DeleteLine()
		if res.Buf.Text() != "hello\nfoo" {
			t.Fatalf("expected \"hello\\nfoo\", got %q", res.Buf.Text())
		}
		if res.Deleted != "world\n" {
			t.Fatalf("expected \"world\\n\", got %q", res.Deleted)
		}
		if res.Buf.Cursor.Line != 1 {
			t.Fatalf("expected line 1, got %d", res.Buf.Cursor.Line)
		}
	})

	t.Run("deleteLine on single line leaves empty", func(t *testing.T) {
		res := NewBuffer("hello").DeleteLine()
		if res.Buf.Text() != "" {
			t.Fatalf("expected \"\", got %q", res.Buf.Text())
		}
	})

	t.Run("deleteToEnd", func(t *testing.T) {
		buf := NewBuffer("hello world").MoveTo(0, 5, false)
		res := buf.DeleteToEnd()
		if res.Buf.Text() != "hello" {
			t.Fatalf("expected \"hello\", got %q", res.Buf.Text())
		}
		if res.Deleted != " world" {
			t.Fatalf("expected \" world\", got %q", res.Deleted)
		}
	})

	t.Run("deleteRange same line", func(t *testing.T) {
		buf := NewBuffer("hello world")
		res := buf.DeleteRange(Cursor{Line: 0, Col: 2}, Cursor{Line: 0, Col: 7})
		if res.Buf.Text() != "heorld" {
			t.Fatalf("expected \"heorld\", got %q", res.Buf.Text())
		}
		if res.Deleted != "llo w" {
			t.Fatalf("expected \"llo w\", got %q", res.Deleted)
		}
	})

	t.Run("deleteRange multi-line", func(t *testing.T) {
		buf := NewBuffer("hello\nworld\nfoo")
		res := buf.DeleteRange(Cursor{Line: 0, Col: 3}, Cursor{Line: 2, Col: 1})
		if res.Buf.Text() != "heloo" {
			t.Fatalf("expected \"heloo\", got %q", res.Buf.Text())
		}
		if res.Deleted != "lo\nworld\nf" {
			t.Fatalf("expected \"lo\\nworld\\nf\", got %q", res.Deleted)
		}
	})

	t.Run("deleteLines", func(t *testing.T) {
		buf := NewBuffer("a\nb\nc\nd")
		res := buf.DeleteLines(1, 2)
		if res.Buf.Text() != "a\nd" {
			t.Fatalf("expected \"a\\nd\", got %q", res.Buf.Text())
		}
		if res.Deleted != "b\nc\n" {
			t.Fatalf("expected \"b\\nc\\n\", got %q", res.Deleted)
		}
	})

	t.Run("joinLines", func(t *testing.T) {
		buf := NewBuffer("hello\n  world")
		b := buf.JoinLines()
		if b.Text() != "hello world" {
			t.Fatalf("expected \"hello world\", got %q", b.Text())
		}
		if b.Cursor.Col != 5 {
			t.Fatalf("expected col 5, got %d", b.Cursor.Col)
		}
	})

	t.Run("replaceChar", func(t *testing.T) {
		buf := NewBuffer("hello")
		b := buf.ReplaceChar('a')
		if b.Text() != "aello" {
			t.Fatalf("expected \"aello\", got %q", b.Text())
		}
	})

	t.Run("toggleCase", func(t *testing.T) {
		buf := NewBuffer("Hello")
		b := buf.ToggleCase()
		if b.Text() != "hello" {
			t.Fatalf("expected \"hello\", got %q", b.Text())
		}
		if b.Cursor.Col != 1 {
			t.Fatalf("expected col 1, got %d", b.Cursor.Col)
		}
	})
}

func TestPut(t *testing.T) {
	t.Run("putAfter line-wise", func(t *testing.T) {
		buf := NewBuffer("hello\nfoo")
		b := buf.PutAfter("world\n")
		if b.Text() != "hello\nworld\nfoo" {
			t.Fatalf("expected \"hello\\nworld\\nfoo\", got %q", b.Text())
		}
	})

	t.Run("putAfter char-wise", func(t *testing.T) {
		buf := NewBuffer("hllo")
		b := buf.PutAfter("e")
		if b.Text() != "hello" {
			t.Fatalf("expected \"hello\", got %q", b.Text())
		}
	})

	t.Run("putBefore line-wise", func(t *testing.T) {
		buf := NewBuffer("hello\nfoo").MoveTo(1, 0, false)
		b := buf.PutBefore("world\n")
		if b.Text() != "hello\nworld\nfoo" {
			t.Fatalf("expected \"hello\\nworld\\nfoo\", got %q", b.Text())
		}
	})
}

func TestSelectionHelpers(t *testing.T) {
	t.Run("textInRange same line", func(t *testing.T) {
		buf := NewBuffer("hello world")
		got := buf.TextInRange(Cursor{Line: 0, Col: 0}, Cursor{Line: 0, Col: 5})
		if got != "hello" {
			t.Fatalf("expected \"hello\", got %q", got)
		}
	})

	t.Run("textInRange multi-line", func(t *testing.T) {
		buf := NewBuffer("hello\nworld\nfoo")
		got := buf.TextInRange(Cursor{Line: 0, Col: 3}, Cursor{Line: 2, Col: 2})
		if got != "lo\nworld\nfo" {
			t.Fatalf("expected \"lo\\nworld\\nfo\", got %q", got)
		}
	})

	t.Run("linesInRange", func(t *testing.T) {
		buf := NewBuffer("a\nb\nc\nd")
		got := buf.LinesInRange(1, 2)
		if got != "b\nc\n" {
			t.Fatalf("expected \"b\\nc\\n\", got %q", got)
		}
	})
}
