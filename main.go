package main

import (
	"fmt"
	"os"

	tea "github.com/charmbracelet/bubbletea"

	"github.com/sour4bh/turbobook/internal/ui"
)

func main() {
	filePath := ""
	if len(os.Args) > 1 {
		filePath = os.Args[1]
	}

	m := ui.NewModel(filePath)
	p := tea.NewProgram(m, tea.WithAltScreen())
	if _, err := p.Run(); err != nil {
		fmt.Fprintf(os.Stderr, "error: %v\n", err)
		os.Exit(1)
	}
}
