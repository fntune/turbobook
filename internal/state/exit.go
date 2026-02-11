package state

func reduceExit(state AppState, ki keyInfo) ReducerResult {
	k := ki.key

	// y: save and exit
	if k == "y" && ki.char != "" {
		filePath := state.Notebook.FilePath
		if filePath == "" {
			s := state
			s.UI.StatusMessage = "No file name -- use :w filename first"
			return ReducerResult{State: s, Effects: []Effect{effectNone}}
		}
		s := state
		s.UI.ExitPromptActive = false
		return ReducerResult{
			State:   s,
			Effects: []Effect{{Type: EffectSave, FilePath: filePath}, {Type: EffectExit}},
		}
	}

	// n: exit without saving
	if k == "n" && ki.char != "" {
		s := state
		s.UI.ExitPromptActive = false
		return ReducerResult{State: s, Effects: []Effect{{Type: EffectExit}}}
	}

	// c/Escape: cancel
	if (k == "c" && ki.char != "") || k == "escape" {
		s := state
		s.UI.ExitPromptActive = false
		s.UI.StatusMessage = ""
		return ReducerResult{State: s, Effects: []Effect{effectNone}}
	}

	return ReducerResult{State: state, Effects: []Effect{effectNone}}
}
