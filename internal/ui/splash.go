package ui

import (
	"fmt"
	"strings"
	"time"

	"github.com/charmbracelet/lipgloss"

	"github.com/sour4bh/turbobook/internal/state"
)

const logo = `
 ████████╗██╗   ██╗██████╗ ██████╗  ██████╗ ██████╗  ██████╗  ██████╗ ██╗  ██╗
 ╚══██╔══╝██║   ██║██╔══██╗██╔══██╗██╔═══██╗██╔══██╗██╔═══██╗██╔═══██╗██║ ██╔╝
    ██║   ██║   ██║██████╔╝██████╔╝██║   ██║██████╔╝██║   ██║██║   ██║█████╔╝
    ██║   ██║   ██║██╔══██╗██╔══██╗██║   ██║██╔══██╗██║   ██║██║   ██║██╔═██╗
    ██║   ╚██████╔╝██║  ██║██████╔╝╚██████╔╝██████╔╝╚██████╔╝╚██████╔╝██║  ██╗
    ╚═╝    ╚═════╝ ╚═╝  ╚═╝╚═════╝  ╚═════╝ ╚═════╝  ╚═════╝  ╚═════╝ ╚═╝  ╚═╝`

const tagline = "A vim-native terminal notebook for Python"
const version = "v0.1.0"

func renderSplash(s state.AppState, rows, cols int) string {
	var lines []string

	// Logo
	logoLines := strings.Split(strings.TrimPrefix(logo, "\n"), "\n")
	for _, l := range logoLines {
		lines = append(lines, logoStyle.Render(l))
	}
	lines = append(lines, "")

	// Tagline + version
	lines = append(lines, lipgloss.JoinHorizontal(lipgloss.Center,
		taglineStyle.Render(tagline),
		versionStyle.Render("  "+version),
	))
	lines = append(lines, "")
	lines = append(lines, "")

	// Recent files
	if len(s.Splash.RecentFiles) > 0 {
		lines = append(lines, lipgloss.NewStyle().Bold(true).Foreground(colorWhite).Render("Recent Notebooks"))
		lines = append(lines, "")
		for i, entry := range s.Splash.RecentFiles {
			prefix := "  "
			style := recentNormalStyle
			if i == s.Splash.SelectedIndex {
				prefix = "▸ "
				style = recentSelectedStyle
			}
			name := entry.Path
			if entry.Title != "" {
				name = entry.Title
			}
			ts := relativeTime(entry.OpenedAt)
			line := prefix + style.Render(name) + "  " + recentDimStyle.Render(ts)
			lines = append(lines, line)
		}
		lines = append(lines, "")
	}

	// Key hints
	lines = append(lines, "")
	lines = append(lines, splashKeyStyle.Render("n")+" "+splashDescStyle.Render("New notebook"))
	if len(s.Splash.RecentFiles) > 0 {
		lines = append(lines, splashKeyStyle.Render("↵")+" "+splashDescStyle.Render("Open selected"))
		lines = append(lines, splashKeyStyle.Render("j/k")+" "+splashDescStyle.Render("Navigate"))
	}
	lines = append(lines, splashKeyStyle.Render("q")+" "+splashDescStyle.Render("Quit"))

	content := strings.Join(lines, "\n")

	// Vertically center
	contentHeight := len(lines)
	pad := (rows - contentHeight) / 2
	if pad < 0 {
		pad = 0
	}
	topPad := strings.Repeat("\n", pad)

	// Horizontally center each line
	var centered []string
	for _, line := range strings.Split(content, "\n") {
		centered = append(centered, lipgloss.PlaceHorizontal(cols, lipgloss.Center, line))
	}

	return topPad + strings.Join(centered, "\n")
}

func relativeTime(isoTime string) string {
	t, err := time.Parse(time.RFC3339Nano, isoTime)
	if err != nil {
		return ""
	}
	d := time.Since(t)
	switch {
	case d < time.Minute:
		return "just now"
	case d < time.Hour:
		m := int(d.Minutes())
		if m == 1 {
			return "1 min ago"
		}
		return fmt.Sprintf("%d mins ago", m)
	case d < 24*time.Hour:
		h := int(d.Hours())
		if h == 1 {
			return "1 hour ago"
		}
		return fmt.Sprintf("%d hours ago", h)
	case d < 7*24*time.Hour:
		days := int(d.Hours() / 24)
		if days == 1 {
			return "yesterday"
		}
		return fmt.Sprintf("%d days ago", days)
	default:
		return t.Format("Jan 2, 2006")
	}
}
