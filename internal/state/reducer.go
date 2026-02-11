package state

import tea "github.com/charmbracelet/bubbletea"

var effectNone = Effect{Type: EffectNone}

// ReduceKey is the top-level key reducer with explicit priority dispatch.
func ReduceKey(state AppState, msg tea.KeyMsg) ReducerResult {
	ki := parseKey(msg)

	// 1. Exit prompt (modal, highest priority)
	if state.UI.ExitPromptActive {
		return reduceExit(state, ki)
	}

	// 2. Global: Ctrl+C -- exit or show prompt if modified
	if ki.key == "c" && ki.ctrl {
		if state.Screen == ScreenNotebook && state.Notebook.Modified {
			s := state
			s.UI.ExitPromptActive = true
			return ReducerResult{State: s, Effects: []Effect{effectNone}}
		}
		return ReducerResult{State: state, Effects: []Effect{{Type: EffectExit}}}
	}

	// 3. Splash screen
	if state.Screen == ScreenSplash {
		return reduceSplash(state, ki)
	}

	// 4. Notebook mode-specific dispatch
	switch state.UI.AppMode {
	case ModeCommand:
		return reduceCommand(state, ki)
	case ModeNavigation:
		return reduceNavigation(state, ki)
	case ModeEditor:
		return reduceEditor(state, ki)
	default:
		return ReducerResult{State: state, Effects: []Effect{effectNone}}
	}
}
