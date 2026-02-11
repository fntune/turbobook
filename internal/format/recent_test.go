package format

import (
	"fmt"
	"path/filepath"
	"testing"
)

func TestLoadRecent_ReturnsEmptyWhenFileMissing(t *testing.T) {
	tmpDir := t.TempDir()
	path := filepath.Join(tmpDir, ".turbobook", "recent.json")
	result := LoadRecent(path)
	if len(result) != 0 {
		t.Fatalf("expected empty slice, got %d entries", len(result))
	}
}

func TestAddRecent_CreatesFileAndEntryIsFound(t *testing.T) {
	tmpDir := t.TempDir()
	recentPath := filepath.Join(tmpDir, ".turbobook", "recent.json")

	if err := AddRecent(recentPath, "/tmp/foo.tb", "Foo"); err != nil {
		t.Fatalf("addRecent: %v", err)
	}

	entries := LoadRecent(recentPath)
	if len(entries) != 1 {
		t.Fatalf("expected 1 entry, got %d", len(entries))
	}
	if entries[0].Path != "/tmp/foo.tb" {
		t.Fatalf("expected path /tmp/foo.tb, got %q", entries[0].Path)
	}
	if entries[0].Title != "Foo" {
		t.Fatalf("expected title \"Foo\", got %q", entries[0].Title)
	}
	if entries[0].OpenedAt == "" {
		t.Fatal("expected openedAt to be set")
	}
}

func TestAddRecent_MovesExistingToTop(t *testing.T) {
	tmpDir := t.TempDir()
	recentPath := filepath.Join(tmpDir, ".turbobook", "recent.json")

	if err := AddRecent(recentPath, "/tmp/a.tb", ""); err != nil {
		t.Fatalf("addRecent a: %v", err)
	}
	if err := AddRecent(recentPath, "/tmp/b.tb", ""); err != nil {
		t.Fatalf("addRecent b: %v", err)
	}
	if err := AddRecent(recentPath, "/tmp/a.tb", ""); err != nil {
		t.Fatalf("addRecent a again: %v", err)
	}

	entries := LoadRecent(recentPath)
	if len(entries) != 2 {
		t.Fatalf("expected 2 entries, got %d", len(entries))
	}
	if entries[0].Path != "/tmp/a.tb" {
		t.Fatalf("expected first entry /tmp/a.tb, got %q", entries[0].Path)
	}
	if entries[1].Path != "/tmp/b.tb" {
		t.Fatalf("expected second entry /tmp/b.tb, got %q", entries[1].Path)
	}
}

func TestAddRecent_CapsAtMaxRecent(t *testing.T) {
	tmpDir := t.TempDir()
	recentPath := filepath.Join(tmpDir, ".turbobook", "recent.json")

	for i := 0; i < MaxRecent+5; i++ {
		if err := AddRecent(recentPath, fmt.Sprintf("/tmp/file-%d.tb", i), ""); err != nil {
			t.Fatalf("addRecent %d: %v", i, err)
		}
	}

	entries := LoadRecent(recentPath)
	if len(entries) != MaxRecent {
		t.Fatalf("expected %d entries, got %d", MaxRecent, len(entries))
	}
	expected := fmt.Sprintf("/tmp/file-%d.tb", MaxRecent+4)
	if entries[0].Path != expected {
		t.Fatalf("expected first entry %q, got %q", expected, entries[0].Path)
	}
}
