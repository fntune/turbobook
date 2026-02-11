package state

func reduceSplash(state AppState, ki keyInfo) ReducerResult {
	splash := state.Splash
	k := ki.key

	// n: new notebook
	if k == "n" && ki.char != "" {
		s := state
		s.Screen = ScreenNotebook
		s.Notebook = NotebookState{
			Cells:        []CellState{NewCell()},
			FocusedIndex: 0,
			Modified:     false,
		}
		return ReducerResult{State: s, Effects: []Effect{effectNone}}
	}

	// q: quit
	if k == "q" && ki.char != "" {
		return ReducerResult{State: state, Effects: []Effect{{Type: EffectExit}}}
	}

	// j/down: move selection down
	if k == "j" || k == "down" {
		maxIdx := len(splash.RecentFiles) - 1
		if maxIdx < 0 {
			maxIdx = 0
		}
		idx := splash.SelectedIndex + 1
		if idx > maxIdx {
			idx = maxIdx
		}
		s := state
		s.Splash.SelectedIndex = idx
		return ReducerResult{State: s, Effects: []Effect{effectNone}}
	}

	// k/up: move selection up
	if k == "k" || k == "up" {
		idx := splash.SelectedIndex - 1
		if idx < 0 {
			idx = 0
		}
		s := state
		s.Splash.SelectedIndex = idx
		return ReducerResult{State: s, Effects: []Effect{effectNone}}
	}

	// Enter: open selected recent file
	if k == "enter" && len(splash.RecentFiles) > 0 {
		if splash.SelectedIndex < len(splash.RecentFiles) {
			entry := splash.RecentFiles[splash.SelectedIndex]
			return ReducerResult{State: state, Effects: []Effect{{Type: EffectLoad, FilePath: entry.Path}}}
		}
	}

	// o: open file (same as Enter)
	if k == "o" && ki.char != "" && len(splash.RecentFiles) > 0 {
		if splash.SelectedIndex < len(splash.RecentFiles) {
			entry := splash.RecentFiles[splash.SelectedIndex]
			return ReducerResult{State: state, Effects: []Effect{{Type: EffectLoad, FilePath: entry.Path}}}
		}
	}

	return ReducerResult{State: state, Effects: []Effect{effectNone}}
}
