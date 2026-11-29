package format

import (
	"crypto/rand"
	"encoding/json"
	"fmt"
	"os"
	"time"
)

const FormatVersion = 1

type TbFile struct {
	Version  int        `json:"version"`
	Metadata TbMetadata `json:"metadata"`
	Cells    []TbCell   `json:"cells"`
}

type TbMetadata struct {
	Title    string `json:"title,omitempty"`
	Created  string `json:"created,omitempty"`
	Modified string `json:"modified,omitempty"`
}

type TbCell struct {
	ID      string     `json:"id"`
	Type    string     `json:"type"`
	Source  string     `json:"source"`
	Outputs []TbOutput `json:"outputs"`
	Meta    CellMeta   `json:"meta"`
}

type CellMeta struct {
	ExecCount *int  `json:"exec_count,omitempty"`
	ExecMs    *int  `json:"exec_ms,omitempty"`
	Collapsed *bool `json:"collapsed,omitempty"`
}

type TbOutput struct {
	Type      string            `json:"type"`
	Name      string            `json:"name,omitempty"`
	Text      string            `json:"text,omitempty"`
	Data      map[string]string `json:"data,omitempty"`
	Ename     string            `json:"ename,omitempty"`
	Evalue    string            `json:"evalue,omitempty"`
	Traceback []string          `json:"traceback,omitempty"`
}

// NewCell creates a new code cell with a random UUID and the given source.
func NewCell(source string) TbCell {
	return TbCell{
		ID:      newUUID(),
		Type:    "code",
		Source:  source,
		Outputs: []TbOutput{},
		Meta:    CellMeta{},
	}
}

// NewNotebook creates a TbFile with timestamps. If cells is nil, a single empty cell is created.
func NewNotebook(cells []TbCell) TbFile {
	now := time.Now().UTC().Format(time.RFC3339Nano)
	if cells == nil {
		cells = []TbCell{NewCell("")}
	}
	return TbFile{
		Version:  FormatVersion,
		Metadata: TbMetadata{Created: now, Modified: now},
		Cells:    cells,
	}
}

// SaveTbFile writes the notebook to path as pretty JSON with a trailing newline.
// It works on a copy, leaving the input unchanged. The copy gets the modified
// timestamp, a created timestamp if it has none, and the cell defaults that
// LoadTbFile requires (type "code", outputs as an array), so every saved file
// can be loaded again.
func SaveTbFile(path string, nb TbFile) error {
	now := time.Now().UTC().Format(time.RFC3339Nano)
	cp := nb
	if cp.Version == 0 {
		cp.Version = FormatVersion
	}
	if cp.Metadata.Created == "" {
		cp.Metadata.Created = now
	}
	cp.Metadata.Modified = now
	cp.Cells = make([]TbCell, len(nb.Cells))
	for i, c := range nb.Cells {
		if c.Type == "" {
			c.Type = "code"
		}
		if c.Outputs == nil {
			c.Outputs = []TbOutput{}
		}
		cp.Cells[i] = c
	}
	data, err := json.MarshalIndent(cp, "", "  ")
	if err != nil {
		return fmt.Errorf("marshal notebook: %w", err)
	}
	data = append(data, '\n')
	return os.WriteFile(path, data, 0644)
}

// LoadTbFile reads and validates a .tb file from disk.
func LoadTbFile(path string) (TbFile, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return TbFile{}, fmt.Errorf("read %s: %w", path, err)
	}

	var generic map[string]interface{}
	if err := json.Unmarshal(raw, &generic); err != nil {
		return TbFile{}, fmt.Errorf("invalid JSON in %s", path)
	}

	if err := ValidateTbFile(generic); err != nil {
		return TbFile{}, fmt.Errorf("invalid .tb file: %s: %w", path, err)
	}

	var nb TbFile
	if err := json.Unmarshal(raw, &nb); err != nil {
		return TbFile{}, fmt.Errorf("decode %s: %w", path, err)
	}
	return nb, nil
}

// ValidateTbFile checks that data has the correct structure for a .tb file.
func ValidateTbFile(data map[string]interface{}) error {
	if data == nil {
		return fmt.Errorf("data is nil")
	}

	ver, ok := data["version"]
	if !ok {
		return fmt.Errorf("missing version field")
	}
	verNum, ok := ver.(float64)
	if !ok || int(verNum) != FormatVersion {
		return fmt.Errorf("unsupported version: %v", ver)
	}

	cellsRaw, ok := data["cells"]
	if !ok {
		return fmt.Errorf("missing cells field")
	}
	cells, ok := cellsRaw.([]interface{})
	if !ok {
		return fmt.Errorf("cells is not an array")
	}

	for i, cellRaw := range cells {
		cell, ok := cellRaw.(map[string]interface{})
		if !ok {
			return fmt.Errorf("cell %d is not an object", i)
		}
		id, ok := cell["id"].(string)
		if !ok || id == "" {
			return fmt.Errorf("cell %d: invalid or missing id", i)
		}
		typ, ok := cell["type"].(string)
		if !ok || typ != "code" {
			return fmt.Errorf("cell %d: type must be \"code\"", i)
		}
		if _, ok := cell["source"].(string); !ok {
			return fmt.Errorf("cell %d: missing or invalid source", i)
		}
		outputs, ok := cell["outputs"]
		if !ok {
			return fmt.Errorf("cell %d: missing outputs", i)
		}
		if _, ok := outputs.([]interface{}); !ok {
			return fmt.Errorf("cell %d: outputs is not an array", i)
		}
		meta, ok := cell["meta"]
		if !ok {
			return fmt.Errorf("cell %d: missing meta", i)
		}
		if _, ok := meta.(map[string]interface{}); !ok {
			return fmt.Errorf("cell %d: meta is not an object", i)
		}
	}

	return nil
}

// newUUID generates a v4 UUID string.
func newUUID() string {
	var buf [16]byte
	if _, err := rand.Read(buf[:]); err != nil {
		panic(fmt.Sprintf("crypto/rand failed: %v", err))
	}
	buf[6] = (buf[6] & 0x0f) | 0x40 // version 4
	buf[8] = (buf[8] & 0x3f) | 0x80 // variant 10
	return fmt.Sprintf("%08x-%04x-%04x-%04x-%012x",
		buf[0:4], buf[4:6], buf[6:8], buf[8:10], buf[10:16])
}
