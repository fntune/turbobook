//! Messages for interactive clients. The agent CLI returns the original structured error.
use crate::protocol::{ErrorCause, Request, SessionRefusal};

#[derive(Clone, Copy)]
pub enum Action {
    Open,
    Connect,
    ReadOutput,
    Save,
    StoreDraft,
    Recover,
    Edit,
    Delete,
    Close,
    ChooseFile,
    Run,
    ChangeQueue,
    Command,
}

impl Action {
    pub fn for_request(request: &Request) -> Self {
        match request {
            Request::Save { .. } => Self::Save,
            Request::Draft { .. } => Self::StoreDraft,
            Request::Add { .. }
            | Request::Edit { .. }
            | Request::Keep { .. }
            | Request::ClearOutputs { .. }
            | Request::MoveCell { .. }
            | Request::DuplicateCell { .. }
            | Request::SetCellKind { .. }
            | Request::SplitCell { .. }
            | Request::MergeCells { .. }
            | Request::SetCellCollapsed { .. }
            | Request::SetSqlMeta { .. }
            | Request::UndoStructure
            | Request::RedoStructure => Self::Edit,
            Request::Delete { .. } => Self::Delete,
            Request::Recover { .. } => Self::Recover,
            Request::Run { .. }
            | Request::Eval { .. }
            | Request::RunRange { .. }
            | Request::RestartAndRunAll => Self::Run,
            Request::RestartKernel { python: Some(_) } => Self::Connect,
            Request::RestartKernel { python: None }
            | Request::Resume { .. }
            | Request::Resolve { .. }
            | Request::Cancel { .. }
            | Request::Interrupt { .. } => Self::ChangeQueue,
            Request::CloseEditor { .. } => Self::Close,
            _ => Self::Command,
        }
    }

    pub fn message(self, error: &anyhow::Error) -> String {
        let refusal = error.downcast_ref::<SessionRefusal>();
        let cause = refusal
            .and_then(|item| item.cause)
            .or_else(|| ErrorCause::from_error(error));
        let action = match self {
            Self::Open => "Could not open the notebook.",
            Self::Connect => "Could not connect to Python.",
            Self::ReadOutput => "Could not load this output.",
            Self::Save => "Could not save the notebook.",
            Self::StoreDraft => "Could not store these edits for recovery.",
            Self::Recover => "Could not restore the notebook.",
            Self::Edit => "Could not apply the edits.",
            Self::Delete => "Could not delete the cell.",
            Self::Close => "Could not close the notebook.",
            Self::ChooseFile => "Could not select the file.",
            Self::Run => "Could not start the run.",
            Self::ChangeQueue => "Could not change the queue.",
            Self::Command => "Could not complete this action.",
        };
        let reason = match cause {
            Some(ErrorCause::IsDirectory) => "Choose a file instead of a folder.",
            Some(ErrorCause::PermissionDenied) => "Check the file or folder permissions.",
            Some(ErrorCause::DiskFull) => "Free some disk space and try again.",
            Some(ErrorCause::NotFound) if matches!(self, Self::Connect) => {
                "Choose an available Python 3.12 or later interpreter."
            }
            Some(ErrorCause::NotFound) => "The file or folder is no longer available.",
            Some(ErrorCause::Disconnected) => "Reconnect to the notebook and try again.",
            Some(ErrorCause::CellChanged) => "Review the updated cell and try again.",
            Some(ErrorCause::NotebookChanged) => "Review the other edits and save again.",
            Some(ErrorCause::FileChanged) => {
                "The file changed on disk. Use Save As to keep your edits."
            }
            Some(ErrorCause::DestinationExists) => "Choose a new file name.",
            Some(ErrorCause::DestinationOpen) => {
                "Another window has this file open. Choose a different file."
            }
            Some(ErrorCause::DestinationRecovery) => {
                "Open the destination notebook and review its recovered edits first."
            }
            _ => match refusal.map(|item| item.code.as_str()) {
                Some("not_found") => "The selected item is no longer available.",
                Some("conflict") => "Review the latest notebook state and try again.",
                _ if matches!(self, Self::StoreDraft) => "Keep this window open and try saving.",
                _ if matches!(self, Self::Connect) => {
                    "Check the interpreter or choose another one."
                }
                _ => return action.into(),
            },
        };
        format!("{action} {reason}")
    }
}
