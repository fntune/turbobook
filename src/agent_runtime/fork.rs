//! Copy only visible conversation text. A new provider session starts on first send.
use super::{
    AdapterConfig, AgentThread, ThreadStore, TurnContext, TurnRecord, TurnStatus, UserError,
    host::AgentCall,
};
use crate::{
    branches::BranchRequest,
    client::Client,
    protocol::{Reply, Request},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::Path;
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
pub struct ConversationFork {
    pub thread: String,
    pub through_turn: String,
    pub branch: String,
    pub agent: AdapterConfig,
    pub confirm_provider_change: bool,
}

impl ThreadStore {
    pub fn fork(&self, request: ConversationFork) -> Result<AgentThread> {
        if let Some(transport) = &self.transport {
            return transport.call(&self.project, AgentCall::Fork(request));
        }
        let ConversationFork {
            thread,
            through_turn,
            branch,
            agent,
            confirm_provider_change,
        } = request;
        ensure!(
            !branch.trim().is_empty(),
            UserError("Open a notebook branch first.")
        );
        let source = self.read_latest(&thread)?;
        ensure!(
            source.agent == agent || confirm_provider_change,
            UserError("Confirm that the new agent can receive the earlier questions and replies.")
        );
        let index = source
            .turns
            .iter()
            .position(|turn| turn.id == through_turn && turn.status == TurnStatus::Complete)
            .context(UserError("Select a completed reply."))?;
        let mut child =
            AgentThread::empty(Uuid::new_v4().to_string(), "Branch conversation", agent);
        child.turns = source.turns[..=index]
            .iter()
            .filter(|turn| turn.status == TurnStatus::Complete)
            .map(|turn| TurnRecord {
                id: Uuid::new_v4().to_string(),
                actor: String::new(),
                prompt: turn.prompt.clone(),
                response: turn.response.clone(),
                activity: Vec::new(),
                links: Vec::new(),
                context: TurnContext::default(),
                inline: false,
                status: TurnStatus::Complete,
                session: None,
                scope: None,
                pending_cancel: false,
                notebook_branch: Some(branch.clone()),
                inherited: true,
            })
            .collect();
        self.save(&child)?;
        Ok(child)
    }
}

impl AgentThread {
    pub fn notebook_branch(&self) -> Option<&str> {
        self.turns.first()?.notebook_branch.as_deref()
    }
}

impl TurnContext {
    /// Check the host session before granting managed tools access to a branch.
    pub(super) fn validate_branch(&self, project: &Path) -> Result<String> {
        let denied = UserError("Open the correct notebook branch before sending a message.");
        let session = self.session.as_deref().context(denied)?;
        ensure!(
            self.policy.is_some(),
            UserError("Choose a managed notebook policy.")
        );
        let Reply::Branch(state) = Client::connect(None, Some(session))?
            .call(Request::Branch {
                action: BranchRequest::ListBranches,
            })?
            .checked()?
        else {
            anyhow::bail!("Expected notebook branches")
        };
        let root = state
            .branches
            .iter()
            .find(|b| b.parent.is_none())
            .context(UserError(
                "Open the original notebook before sending a message.",
            ))?;
        let in_project = match root.path.as_ref() {
            Some(path) => path.starts_with(project),
            None => {
                let id = root
                    .session
                    .as_deref()
                    .context(UserError("Reopen the original notebook."))?;
                Client::connect(None, Some(id))?
                    .directory()?
                    .canonicalize()?
                    .starts_with(project)
            }
        };
        ensure!(
            in_project
                && state.branches.iter().any(|b| b.id == state.current
                    && b.parent.is_some()
                    && b.path == self.notebook),
            UserError("Open the correct notebook branch before sending a message.")
        );
        Ok(state.current)
    }
}
