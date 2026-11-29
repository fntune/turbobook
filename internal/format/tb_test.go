package format

import (
	"encoding/json"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"testing"
	"time"
)

func TestNewCell_GeneratesUniqueIDs(t *testing.T) {
	a := NewCell("")
	b := NewCell("")
	if a.ID == b.ID {
		t.Fatalf("expected unique IDs, got %s and %s", a.ID, b.ID)
	}
	re := regexp.MustCompile(`^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$`)
	if !re.MatchString(a.ID) {
		t.Fatalf("ID %q does not match UUID v4 pattern", a.ID)
	}
}

func TestNewCell_DefaultsToEmptySource(t *testing.T) {
	cell := NewCell("")
	if cell.Source != "" {
		t.Fatalf("expected empty source, got %q", cell.Source)
	}
	if cell.Type != "code" {
		t.Fatalf("expected type \"code\", got %q", cell.Type)
	}
	if len(cell.Outputs) != 0 {
		t.Fatalf("expected 0 outputs, got %d", len(cell.Outputs))
	}
	if cell.Meta.ExecCount != nil || cell.Meta.ExecMs != nil || cell.Meta.Collapsed != nil {
		t.Fatal("expected empty meta")
	}
}

func TestNewCell_AcceptsSourceArgument(t *testing.T) {
	cell := NewCell("print('hi')")
	if cell.Source != "print('hi')" {
		t.Fatalf("expected source %q, got %q", "print('hi')", cell.Source)
	}
}

func TestNewNotebook_CreatesWithOneDefaultCellAndTimestamps(t *testing.T) {
	nb := NewNotebook(nil)
	if nb.Version != FormatVersion {
		t.Fatalf("expected version %d, got %d", FormatVersion, nb.Version)
	}
	if len(nb.Cells) != 1 {
		t.Fatalf("expected 1 cell, got %d", len(nb.Cells))
	}
	if nb.Metadata.Created == "" {
		t.Fatal("expected created timestamp")
	}
	if nb.Metadata.Modified == "" {
		t.Fatal("expected modified timestamp")
	}
}

func TestNewNotebook_AcceptsCustomCells(t *testing.T) {
	cells := []TbCell{NewCell("a"), NewCell("b")}
	nb := NewNotebook(cells)
	if len(nb.Cells) != 2 {
		t.Fatalf("expected 2 cells, got %d", len(nb.Cells))
	}
	if nb.Cells[0].Source != "a" {
		t.Fatalf("expected source \"a\", got %q", nb.Cells[0].Source)
	}
	if nb.Cells[1].Source != "b" {
		t.Fatalf("expected source \"b\", got %q", nb.Cells[1].Source)
	}
}

func TestSaveLoadTbFile_RoundTrip(t *testing.T) {
	tmpDir := t.TempDir()
	nb := NewNotebook([]TbCell{NewCell("x = 1")})
	filePath := filepath.Join(tmpDir, "test.tb")

	if err := SaveTbFile(filePath, nb); err != nil {
		t.Fatalf("save: %v", err)
	}

	raw, err := os.ReadFile(filePath)
	if err != nil {
		t.Fatalf("read: %v", err)
	}
	if !strings.HasSuffix(string(raw), "\n") {
		t.Fatal("expected file to end with newline")
	}

	loaded, err := LoadTbFile(filePath)
	if err != nil {
		t.Fatalf("load: %v", err)
	}
	if loaded.Version != 1 {
		t.Fatalf("expected version 1, got %d", loaded.Version)
	}
	if len(loaded.Cells) != 1 {
		t.Fatalf("expected 1 cell, got %d", len(loaded.Cells))
	}
	if loaded.Cells[0].Source != "x = 1" {
		t.Fatalf("expected source \"x = 1\", got %q", loaded.Cells[0].Source)
	}
	if loaded.Cells[0].ID != nb.Cells[0].ID {
		t.Fatalf("expected ID %q, got %q", nb.Cells[0].ID, loaded.Cells[0].ID)
	}
}

func TestSaveTbFile_DoesNotMutateInput(t *testing.T) {
	tmpDir := t.TempDir()
	nb := NewNotebook(nil)
	originalModified := nb.Metadata.Modified
	filePath := filepath.Join(tmpDir, "mod.tb")

	time.Sleep(10 * time.Millisecond)
	if err := SaveTbFile(filePath, nb); err != nil {
		t.Fatalf("save: %v", err)
	}

	if nb.Metadata.Modified != originalModified {
		t.Fatalf("input was mutated: modified changed from %q to %q", originalModified, nb.Metadata.Modified)
	}

	loaded, err := LoadTbFile(filePath)
	if err != nil {
		t.Fatalf("load: %v", err)
	}
	if loaded.Metadata.Modified == originalModified {
		t.Fatal("saved file should have updated modified timestamp")
	}
}

func TestLoadTbFile_MissingFile(t *testing.T) {
	tmpDir := t.TempDir()
	filePath := filepath.Join(tmpDir, "nope.tb")
	_, err := LoadTbFile(filePath)
	if err == nil {
		t.Fatal("expected error for missing file")
	}
}

func TestLoadTbFile_InvalidJSON(t *testing.T) {
	tmpDir := t.TempDir()
	filePath := filepath.Join(tmpDir, "bad.tb")
	if err := os.WriteFile(filePath, []byte("not json{{{"), 0644); err != nil {
		t.Fatalf("write: %v", err)
	}
	_, err := LoadTbFile(filePath)
	if err == nil {
		t.Fatal("expected error for invalid JSON")
	}
	if !strings.Contains(err.Error(), "invalid JSON") {
		t.Fatalf("expected error containing \"invalid JSON\", got %q", err.Error())
	}
}

func TestLoadTbFile_WrongVersion(t *testing.T) {
	tmpDir := t.TempDir()
	filePath := filepath.Join(tmpDir, "v99.tb")
	data, _ := json.Marshal(map[string]interface{}{"version": 99, "cells": []interface{}{}})
	if err := os.WriteFile(filePath, data, 0644); err != nil {
		t.Fatalf("write: %v", err)
	}
	_, err := LoadTbFile(filePath)
	if err == nil {
		t.Fatal("expected error for wrong version")
	}
	if !strings.Contains(err.Error(), "invalid .tb file") {
		t.Fatalf("expected error containing \"invalid .tb file\", got %q", err.Error())
	}
}

func TestValidateTbFile_PassesValidData(t *testing.T) {
	nb := NewNotebook(nil)
	data, err := json.Marshal(nb)
	if err != nil {
		t.Fatalf("marshal: %v", err)
	}
	var generic map[string]interface{}
	if err := json.Unmarshal(data, &generic); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	if err := ValidateTbFile(generic); err != nil {
		t.Fatalf("expected valid, got error: %v", err)
	}
}

func TestValidateTbFile_FailsMissingVersion(t *testing.T) {
	data := map[string]interface{}{"cells": []interface{}{}}
	if err := ValidateTbFile(data); err == nil {
		t.Fatal("expected error for missing version")
	}
}

func TestValidateTbFile_FailsBadCells(t *testing.T) {
	data := map[string]interface{}{
		"version": float64(1),
		"cells":   []interface{}{map[string]interface{}{"bad": true}},
	}
	if err := ValidateTbFile(data); err == nil {
		t.Fatal("expected error for bad cells")
	}
}

func TestValidateTbFile_FailsNil(t *testing.T) {
	if err := ValidateTbFile(nil); err == nil {
		t.Fatal("expected error for nil")
	}
}

func TestSaveTbFile_FileWithoutCellTypeLoadsAgain(t *testing.T) {
	path := filepath.Join(t.TempDir(), "nb.tb")
	in := TbFile{
		Metadata: TbMetadata{Title: "demo"},
		Cells: []TbCell{
			{ID: "a", Source: "x = 1"},
			{ID: "b", Source: "x", Outputs: []TbOutput{{Type: "stream", Name: "stdout", Text: "1\n"}}},
		},
	}

	if err := SaveTbFile(path, in); err != nil {
		t.Fatalf("save: %v", err)
	}
	got, err := LoadTbFile(path)
	if err != nil {
		t.Fatalf("a saved file must load again: %v", err)
	}

	if got.Version != FormatVersion {
		t.Fatalf("version = %d, want %d", got.Version, FormatVersion)
	}
	if got.Metadata.Created == "" || got.Metadata.Modified == "" {
		t.Fatalf("expected created and modified timestamps, got %+v", got.Metadata)
	}
	if len(got.Cells) != 2 {
		t.Fatalf("got %d cells, want 2", len(got.Cells))
	}
	for i, c := range got.Cells {
		if c.Type != "code" {
			t.Fatalf("cell %d type = %q, want \"code\"", i, c.Type)
		}
		if c.Outputs == nil {
			t.Fatalf("cell %d outputs is nil, want an array", i)
		}
	}
	if got.Cells[1].Outputs[0].Text != "1\n" {
		t.Fatalf("outputs not kept: %+v", got.Cells[1].Outputs)
	}

	// The caller's notebook is not changed.
	if in.Cells[0].Type != "" || in.Cells[0].Outputs != nil || in.Metadata.Created != "" {
		t.Fatal("SaveTbFile changed its input")
	}
}

func TestSaveTbFile_KeepsCreatedAcrossSaves(t *testing.T) {
	path := filepath.Join(t.TempDir(), "nb.tb")
	created := "2026-01-02T03:04:05Z"
	nb := NewNotebook(nil)
	nb.Metadata.Created = created

	for i := 0; i < 2; i++ {
		if err := SaveTbFile(path, nb); err != nil {
			t.Fatalf("save %d: %v", i, err)
		}
		loaded, err := LoadTbFile(path)
		if err != nil {
			t.Fatalf("load %d: %v", i, err)
		}
		if loaded.Metadata.Created != created {
			t.Fatalf("save %d: created = %q, want %q", i, loaded.Metadata.Created, created)
		}
		nb = loaded
	}
}
