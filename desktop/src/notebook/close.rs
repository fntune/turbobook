use turbobook::protocol::{Lifetime, Snapshot};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum CloseState {
    #[default]
    Idle,
    /// Modal close confirmation dialog or deferred close check is open.
    Prompting,
    /// "Save and Close" or pre-`CloseEditor` check is in progress.
    /// `awaiting_draft_clear == true` once save succeeded and we are waiting for
    /// `draft_saved.is_none() && !sending_draft`.
    SavingBeforeClose {
        attempt_id: u64,
        awaiting_draft_clear: bool,
    },
    /// Irreversible `Request::CloseEditor` RPC is in flight; editors MUST be read-only.
    ClosingEditor { attempt_id: u64 },
}

#[derive(Default)]
pub(crate) struct CloseWorkflow {
    next_attempt: u64,
    state: CloseState,
    agent_guard_active: bool,
}

impl CloseWorkflow {
    pub(crate) fn set_prompting(&mut self, active: bool) {
        if active {
            match self.state {
                CloseState::Idle => self.state = CloseState::Prompting,
                CloseState::Prompting => {}
                CloseState::SavingBeforeClose { .. } | CloseState::ClosingEditor { .. } => {
                    self.agent_guard_active = true;
                }
            }
        } else {
            self.agent_guard_active = false;
            if matches!(self.state, CloseState::Prompting) {
                self.state = CloseState::Idle;
            }
        }
    }

    pub(crate) fn is_prompting(&self) -> bool {
        matches!(self.state, CloseState::Prompting) || self.agent_guard_active
    }

    pub(crate) fn begin_attempt(&mut self) -> u64 {
        self.next_attempt = self.next_attempt.wrapping_add(1).max(1);
        let attempt_id = self.next_attempt;
        self.state = CloseState::SavingBeforeClose {
            attempt_id,
            awaiting_draft_clear: false,
        };
        attempt_id
    }

    pub(crate) fn is_attempt_active(&self, attempt_id: u64) -> bool {
        matches!(
            self.state,
            CloseState::SavingBeforeClose { attempt_id: id, .. }
                | CloseState::ClosingEditor { attempt_id: id }
                if id == attempt_id
        )
    }

    pub(crate) fn active_attempt_id(&self) -> Option<u64> {
        match self.state {
            CloseState::SavingBeforeClose { attempt_id, .. }
            | CloseState::ClosingEditor { attempt_id } => Some(attempt_id),
            CloseState::Idle | CloseState::Prompting => None,
        }
    }

    pub(crate) fn has_pending_close(&self) -> bool {
        matches!(
            self.state,
            CloseState::SavingBeforeClose { .. } | CloseState::ClosingEditor { .. }
        )
    }

    pub(crate) fn is_awaiting_draft_clear(&self) -> bool {
        matches!(
            self.state,
            CloseState::SavingBeforeClose {
                awaiting_draft_clear: true,
                ..
            }
        )
    }

    pub(crate) fn mark_awaiting_draft_clear(&mut self, attempt_id: u64) {
        if let CloseState::SavingBeforeClose {
            attempt_id: id,
            awaiting_draft_clear,
        } = &mut self.state
            && *id == attempt_id
        {
            *awaiting_draft_clear = true;
        }
    }

    pub(crate) fn clear_awaiting_draft_clear(&mut self) {
        if let CloseState::SavingBeforeClose {
            awaiting_draft_clear,
            ..
        } = &mut self.state
        {
            *awaiting_draft_clear = false;
        }
    }

    pub(crate) fn begin_closing_editor(&mut self, attempt_id: u64) {
        if self.is_attempt_active(attempt_id) {
            self.state = CloseState::ClosingEditor { attempt_id };
        }
    }

    pub(crate) fn finish_closing_editor(&mut self, attempt_id: u64) {
        if matches!(self.state, CloseState::ClosingEditor { attempt_id: id } if id == attempt_id) {
            self.state = CloseState::SavingBeforeClose {
                attempt_id,
                awaiting_draft_clear: false,
            };
        }
    }

    pub(crate) fn is_closing_editor(&self) -> bool {
        matches!(self.state, CloseState::ClosingEditor { .. })
    }

    pub(crate) fn is_busy_for_ask_close(&self) -> bool {
        self.agent_guard_active
            || matches!(
                self.state,
                CloseState::Prompting
                    | CloseState::SavingBeforeClose {
                        awaiting_draft_clear: true,
                        ..
                    }
                    | CloseState::ClosingEditor { .. }
            )
    }

    /// Cancel any pending save-and-close or close-editor attempt. Returns `true` if editors were
    /// previously locked read-only (`ClosingEditor`) so callers can notify GPUI.
    pub(crate) fn cancel(&mut self) -> bool {
        let was_readonly = self.is_closing_editor();
        if matches!(
            self.state,
            CloseState::SavingBeforeClose { .. } | CloseState::ClosingEditor { .. }
        ) {
            self.state = CloseState::Idle;
        }
        self.next_attempt = self.next_attempt.wrapping_add(1);
        was_readonly
    }

    pub(crate) fn reset_pending(&mut self) {
        if matches!(
            self.state,
            CloseState::SavingBeforeClose { .. } | CloseState::ClosingEditor { .. }
        ) {
            self.state = CloseState::Idle;
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct CloseFacts {
    pub(super) unsaved: bool,
    pub(super) active: bool,
    pub(super) queued: usize,
    pub(super) disconnected: bool,
}

pub(super) enum CloseChoice {
    Save,
    Close { discard: bool },
    Reconnect,
    Cancel,
}

impl CloseChoice {
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::Save => "Save and Close",
            Self::Close { discard: true } => "Close Without Saving",
            Self::Close { discard: false } => "Close Notebook",
            Self::Reconnect => "Reconnect",
            Self::Cancel => "Keep Open",
        }
    }
}

impl CloseFacts {
    pub(super) fn new(state: &Snapshot, local_draft: bool, connected: bool) -> Self {
        let last_editor = state.lifetime == Lifetime::Editor && state.editor_count <= 1;
        Self {
            unsaved: local_draft || last_editor && state.dirty(),
            active: connected && last_editor && state.active.is_some(),
            queued: if connected && last_editor {
                state.pending.len()
            } else {
                0
            },
            disconnected: !connected,
        }
    }

    pub(super) fn needs_prompt(self) -> bool {
        self.unsaved || self.active || self.queued > 0 || self.disconnected
    }

    pub(super) fn choices(self) -> &'static [CloseChoice] {
        use CloseChoice::{Cancel, Close, Reconnect, Save};
        match (self.unsaved, self.disconnected) {
            (true, true) => &[Reconnect, Close { discard: true }, Cancel],
            (true, false) => &[Save, Close { discard: true }, Cancel],
            (false, _) => &[Cancel, Close { discard: false }],
        }
    }

    pub(super) fn detail(self) -> String {
        let mut facts = Vec::new();
        if self.unsaved {
            facts.push("This notebook has unsaved edits.".into());
        }
        if self.disconnected {
            facts.push("Python disconnected. Run status is unknown.".into());
            if self.unsaved {
                facts.push("Reconnect to save your edits before closing.".into());
            }
        }
        if self.active {
            facts.push("Closing stops the active run.".into());
        }
        match self.queued {
            0 => {}
            1 => facts.push("Closing cancels 1 queued run.".into()),
            count => facts.push(format!("Closing cancels {count} queued runs.")),
        }
        facts.join(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_workflow_enforces_attempt_ids_readonly_and_prompting_transitions() {
        let mut wf = CloseWorkflow::default();
        assert!(!wf.has_pending_close());
        assert!(!wf.is_busy_for_ask_close());

        wf.set_prompting(true);
        assert!(wf.is_prompting());
        assert!(wf.is_busy_for_ask_close());
        wf.set_prompting(false);
        assert!(!wf.is_prompting());

        let attempt_1 = wf.begin_attempt();
        assert!(wf.is_attempt_active(attempt_1));
        assert!(wf.has_pending_close());
        assert!(!wf.is_closing_editor());

        // Agent guard during an active attempt must NOT clobber the attempt ID.
        wf.set_prompting(true);
        assert!(wf.is_prompting());
        assert!(wf.is_attempt_active(attempt_1));
        wf.set_prompting(false);
        assert!(wf.is_attempt_active(attempt_1));

        wf.mark_awaiting_draft_clear(attempt_1);
        assert!(wf.is_awaiting_draft_clear());
        assert!(wf.is_busy_for_ask_close());

        wf.begin_closing_editor(attempt_1);
        assert!(wf.is_closing_editor());
        assert!(wf.is_attempt_active(attempt_1));

        assert!(wf.cancel());
        assert!(!wf.is_closing_editor());
        assert!(!wf.has_pending_close());
        assert!(!wf.is_attempt_active(attempt_1));

        let attempt_2 = wf.begin_attempt();
        assert!(attempt_2 > attempt_1);
        wf.begin_closing_editor(attempt_2);
        wf.finish_closing_editor(attempt_2);
        assert!(!wf.is_closing_editor());
        assert!(wf.is_attempt_active(attempt_2));
    }

    #[test]
    fn close_facts_reports_only_work_stopped_by_last_editor_and_choices_match_connection() {
        let mut snap = crate::test_fixtures::sample_snapshot(2, "x = 1");
        snap.saved_revision = 1;
        snap.active = Some("run-1".into());
        snap.pending = vec!["run-2".into(), "run-3".into()];

        // Shared session (2 editors): closing this window stops nothing and skips prompt.
        snap.editor_count = 2;
        let shared = CloseFacts::new(&snap, false, true);
        assert!(!shared.needs_prompt());
        assert!(shared.detail().is_empty());

        // Last editor connected: prompts with Save / Close Without Saving / Keep Open.
        snap.editor_count = 1;
        let connected = CloseFacts::new(&snap, false, true);
        assert!(connected.needs_prompt());
        assert!(connected.detail().contains("unsaved edits"));
        assert!(connected.detail().contains("active run"));
        assert!(connected.detail().contains("2 queued runs"));
        assert_eq!(connected.choices()[0].label(), "Save and Close");

        // Last editor disconnected with local draft: offers Reconnect instead of Save.
        let disconnected = CloseFacts::new(&snap, true, false);
        assert!(disconnected.needs_prompt());
        assert!(disconnected.detail().contains("Python disconnected"));
        assert_eq!(disconnected.choices()[0].label(), "Reconnect");
    }
}
