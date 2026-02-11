package format

import (
	"encoding/json"
	"os"
	"path/filepath"
	"time"
)

var RecentPath = filepath.Join(homeDir(), ".turbobook", "recent.json")

const MaxRecent = 20

type RecentEntry struct {
	Path     string `json:"path"`
	Title    string `json:"title,omitempty"`
	OpenedAt string `json:"openedAt"`
}

// LoadRecent reads recent entries from the given path. Returns empty slice on any error.
func LoadRecent(path string) []RecentEntry {
	raw, err := os.ReadFile(path)
	if err != nil {
		return []RecentEntry{}
	}
	var data []interface{}
	if err := json.Unmarshal(raw, &data); err != nil {
		return []RecentEntry{}
	}

	var entries []RecentEntry
	for _, item := range data {
		obj, ok := item.(map[string]interface{})
		if !ok {
			continue
		}
		p, ok := obj["path"].(string)
		if !ok {
			continue
		}
		entry := RecentEntry{Path: p}
		if t, ok := obj["title"].(string); ok {
			entry.Title = t
		}
		if o, ok := obj["openedAt"].(string); ok {
			entry.OpenedAt = o
		}
		entries = append(entries, entry)
	}
	if entries == nil {
		return []RecentEntry{}
	}
	return entries
}

// AddRecent adds or moves a file to the top of the recent list at the given path.
// Creates the parent directory if needed. Caps the list at MaxRecent.
func AddRecent(recentPath string, filePath string, title string) error {
	entries := LoadRecent(recentPath)

	filtered := make([]RecentEntry, 0, len(entries))
	for _, e := range entries {
		if e.Path != filePath {
			filtered = append(filtered, e)
		}
	}

	entry := RecentEntry{
		Path:     filePath,
		Title:    title,
		OpenedAt: time.Now().UTC().Format(time.RFC3339Nano),
	}
	filtered = append([]RecentEntry{entry}, filtered...)

	if len(filtered) > MaxRecent {
		filtered = filtered[:MaxRecent]
	}

	if err := os.MkdirAll(filepath.Dir(recentPath), 0755); err != nil {
		return err
	}

	data, err := json.MarshalIndent(filtered, "", "  ")
	if err != nil {
		return err
	}
	data = append(data, '\n')
	return os.WriteFile(recentPath, data, 0644)
}

func homeDir() string {
	home, err := os.UserHomeDir()
	if err != nil {
		return ""
	}
	return home
}
