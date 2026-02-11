package ui

import "github.com/charmbracelet/lipgloss"

var (
	// Colors
	colorCyan      = lipgloss.Color("14") // bright cyan
	colorYellow    = lipgloss.Color("11") // bright yellow
	colorGreen     = lipgloss.Color("10") // bright green
	colorRed       = lipgloss.Color("9")  // bright red
	colorBlue      = lipgloss.Color("12") // bright blue
	colorDim       = lipgloss.Color("8")  // dim gray
	colorWhite     = lipgloss.Color("15") // bright white
	colorBg        = lipgloss.Color("0")  // black bg
	colorStatusBg  = lipgloss.Color("236")
	colorStatusFg  = lipgloss.Color("252")
	colorCursorBg  = lipgloss.Color("236")
	colorSelectBg  = lipgloss.Color("24") // dark blue for visual selection
	colorFocusedBg = lipgloss.Color("235")

	// Logo
	logoStyle = lipgloss.NewStyle().
			Foreground(colorCyan).
			Bold(true)

	// Splash
	taglineStyle = lipgloss.NewStyle().
			Foreground(colorDim).
			Italic(true)

	versionStyle = lipgloss.NewStyle().
			Foreground(colorDim)

	splashKeyStyle = lipgloss.NewStyle().
			Foreground(colorYellow).
			Bold(true)

	splashDescStyle = lipgloss.NewStyle().
			Foreground(colorWhite)

	recentSelectedStyle = lipgloss.NewStyle().
				Foreground(colorYellow).
				Bold(true)

	recentNormalStyle = lipgloss.NewStyle().
				Foreground(colorWhite)

	recentDimStyle = lipgloss.NewStyle().
			Foreground(colorDim)

	// Status bar
	statusBarStyle = lipgloss.NewStyle().
			Background(colorStatusBg).
			Foreground(colorStatusFg)

	statusModeNormal = lipgloss.NewStyle().
				Background(colorBlue).
				Foreground(colorWhite).
				Bold(true).
				Padding(0, 1)

	statusModeInsert = lipgloss.NewStyle().
				Background(colorGreen).
				Foreground(colorBg).
				Bold(true).
				Padding(0, 1)

	statusModeVisual = lipgloss.NewStyle().
				Background(lipgloss.Color("5")). // magenta
				Foreground(colorWhite).
				Bold(true).
				Padding(0, 1)

	statusModeCommand = lipgloss.NewStyle().
				Background(colorYellow).
				Foreground(colorBg).
				Bold(true).
				Padding(0, 1)

	statusModeSearch = lipgloss.NewStyle().
				Background(colorYellow).
				Foreground(colorBg).
				Bold(true).
				Padding(0, 1)

	// Cell
	cellBorderFocused = lipgloss.NewStyle().
				Foreground(colorBlue).
				Bold(true)

	cellBorderNormal = lipgloss.NewStyle().
				Foreground(colorDim)

	cellNumberStyle = lipgloss.NewStyle().
			Foreground(colorDim)

	cellOutputStyle = lipgloss.NewStyle().
			Foreground(colorWhite)

	cellErrorStyle = lipgloss.NewStyle().
			Foreground(colorRed)

	cellBusyStyle = lipgloss.NewStyle().
			Foreground(colorYellow).
			Bold(true)

	// Command line
	commandPromptStyle = lipgloss.NewStyle().
				Foreground(colorWhite).
				Bold(true)

	exitPromptStyle = lipgloss.NewStyle().
			Foreground(colorYellow)
)
