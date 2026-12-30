//! User decisions and private experiments belong to the notebook server.
use super::*;
use crate::branches::BranchRequest;
use crate::guided::{
    Action, BranchProposal, Candidate, Decision, ExploreOp, Mode, Review, Submission,
};

const REVIEW_LIFETIME: Duration = Duration::from_secs(30 * 60);
const EXPLORE_RPC_TIMEOUT: Duration = Duration::from_secs(15);
// Allow the 30s kernel request, 20s channel connection, 5s chart setup and 11s per cleanup pass.
const COLAB_EXPLORE_KERNEL_TIMEOUT: Duration = Duration::from_secs(85);
pub(super) const EXPLORE_REQUEST_TIMEOUT: Duration = Duration::from_secs(95);
const MAX_REVIEWS: usize = 128;
const MAX_RETAINED_REVIEWS: usize = 1024;
const MAX_REQUEST_SIZE: usize = 4 * 1024 * 1024;

struct Entry {
    review: Review,
    revision: u64,
    variables: u64,
    deletion: Option<Result<branches::DeletionTarget>>,
    expires: Instant,
    turn_closed: bool,
    resolving: Option<Decision>,
}

struct IdempotencyOutcome {
    id: String,
    input_hash: String,
    decision: Decision,
    runs: Vec<String>,
    cells: Vec<(String, u64)>,
    expires: Instant,
}

struct DataReceipt {
    actor: String,
    turn: String,
    expires: Instant,
    payload: Option<Reply>,
}

fn submission_hash(item: &Submission) -> String {
    storage::digest(&serde_json::to_vec(item).expect("submission serializes"))
}

#[derive(Default)]
pub(super) struct AgentState {
    reviews: VecDeque<Entry>,
    outcomes: HashMap<(String, String, String), IdempotencyOutcome>,
    data_receipts: HashMap<String, DataReceipt>,
    pub(super) owners: HashMap<String, String>,
    pub(super) colab_kernel_requests: HashSet<String>,
    pub(super) experiments: HashMap<String, experiments::Queued>,
    pub(super) imports: HashMap<String, Vec<String>>,
}

impl AgentState {
    pub(super) fn check_owner(&self, id: &str, actor: &str) -> Result<(), Fault> {
        if self.owners.get(id).is_none_or(|owner| owner != actor) {
            return Err(Fault::conflict("No active exploration for this turn."));
        }
        Ok(())
    }

    fn prune_expired(&mut self, now: Instant) {
        self.reviews
            .retain(|entry| entry.expires > now || entry.resolving.is_some());
        self.outcomes.retain(|_, outcome| outcome.expires > now);
        self.data_receipts
            .retain(|_, receipt| receipt.expires > now);
    }

    fn review_entry(&self, id: &str) -> Result<&Entry, Fault> {
        let entry = self
            .reviews
            .iter()
            .find(|e| e.review.id == id)
            .ok_or_else(|| Fault::missing("The review has expired or the kernel changed."))?;
        if entry.review.decision.is_none()
            && entry.resolving.is_none()
            && entry.expires <= Instant::now()
        {
            return Err(Fault::conflict("This request expired. Ask again."));
        }
        Ok(entry)
    }

    pub(super) fn review(&self, id: &str) -> Result<&Review, Fault> {
        Ok(&self.review_entry(id)?.review)
    }

    pub(super) fn reviewed_data(&self, id: &str, actor: &str) -> Response {
        if let Some(receipt) = self.data_receipts.get(id) {
            if receipt.actor != actor {
                return Err(Fault::conflict(
                    "This data receipt belongs to another agent turn.",
                ));
            }
            if receipt.expires <= Instant::now() {
                return Err(Fault::conflict("This data receipt has expired."));
            }
            return Ok(receipt.payload.clone().unwrap_or(Reply::ReviewDataPending));
        }
        let entry = self.review_entry(id)?;
        if entry.review.actor != actor {
            return Err(Fault::conflict(
                "This data receipt belongs to another agent turn.",
            ));
        }
        if entry.turn_closed || entry.expires <= Instant::now() {
            return Err(Fault::conflict("This data receipt has expired."));
        }
        Err(Fault::invalid(
            "There is no approved data operation for this review.",
        ))
    }

    pub(super) fn pending(&self) -> Vec<Review> {
        let now = Instant::now();
        self.reviews
            .iter()
            .filter(|e| e.review.decision.is_none() && e.resolving.is_none() && e.expires > now)
            .map(|e| e.review.clone())
            .collect()
    }
}

pub(super) fn check_names(names: &[String]) -> Result<(), Fault> {
    if names.is_empty()
        || names.len() > 32
        || names
            .iter()
            .any(|n| n.is_empty() || n.len() > 128 || n.contains('\0'))
    {
        return Err(Fault::invalid("Select 1 to 32 variable names."));
    }
    Ok(())
}

impl Session {
    pub(super) fn explore(
        &mut self,
        action: &ExploreOp,
        actor: &str,
    ) -> Result<DeferredWorkerRpc, Fault> {
        if actor.starts_with("agent:")
            && matches!(
                action,
                ExploreOp::ImportVariables { .. } | ExploreOp::InspectVariable { .. }
            )
        {
            return Err(Fault::invalid(
                "Agent data access requires a notebook review.",
            ));
        }
        let (request_id, kind) = self.dispatch_exploration(action, actor)?;
        let timeout = if self.guided.colab_kernel_requests.contains(&request_id) {
            COLAB_EXPLORE_KERNEL_TIMEOUT
        } else {
            EXPLORE_RPC_TIMEOUT
        };
        Ok(DeferredWorkerRpc::Pending {
            request_id,
            kind,
            timeout,
        })
    }

    fn dispatch_exploration(
        &mut self,
        action: &ExploreOp,
        actor: &str,
    ) -> Result<(String, WorkerRpcKind), Fault> {
        if self.recovery.is_some() || self.active.is_some() {
            return Err(Fault::conflict(
                "Resolve recovery or wait for the current run before inspecting the runtime.",
            ));
        }
        match action {
            ExploreOp::CreateExploration { id, .. } => {
                if !self.guided.colab_kernel_requests.is_empty() {
                    return Err(Fault::conflict(
                        "Wait for the previous Colab Explore kernel to finish starting or closing.",
                    ));
                }
                if uuid::Uuid::parse_str(id).is_err()
                    || self.guided.owners.contains_key(id)
                    || self.guided.owners.len() >= 4
                {
                    return Err(Fault::invalid(
                        "Use a unique exploration ID and close unused explorations.",
                    ));
                }
            }
            ExploreOp::ImportVariables { id, names } => {
                self.guided.check_owner(id, actor)?;
                check_names(names)?;
            }
            ExploreOp::CloseExploration { id } => self.guided.check_owner(id, actor)?,
            ExploreOp::InspectVariable { name } => check_names(std::slice::from_ref(name))?,
            ExploreOp::InspectRuntime => {}
        }
        self.ensure_worker()?;
        let request_id = new_id();
        let mut payload = serde_json::to_value(action).context("encode exploration operation")?;
        if matches!(self.backend, crate::colab::KernelBackend::Sandbox)
            && matches!(action, ExploreOp::CreateExploration { .. })
        {
            payload["sandbox"] = false.into(); // The parent is already in a restricted container.
        }
        self.worker
            .as_mut()
            .context("No Python worker")?
            .exploration_request(&request_id, &payload)?;
        let creation = match action {
            ExploreOp::CreateExploration { id, .. } => {
                self.track_colab_kernel_request(&request_id);
                // Reserve the slot before the worker responds so Stop can close an in-flight creation.
                self.guided.owners.insert(id.clone(), actor.to_owned());
                Some(id.clone())
            }
            ExploreOp::CloseExploration { id } => {
                self.track_colab_kernel_request(&request_id);
                self.guided.owners.remove(id);
                None
            }
            _ => None,
        };
        Ok((request_id, WorkerRpcKind::Exploration { creation }))
    }

    fn track_colab_kernel_request(&mut self, request_id: &str) {
        if self.backend.is_colab() {
            self.guided.colab_kernel_requests.insert(request_id.into());
        }
    }

    pub(super) fn request_exploration_close(&mut self, id: &str) -> Result<()> {
        if let Some(worker) = &self.worker {
            let request_id = new_id();
            worker.exploration_request(
                &request_id,
                &serde_json::json!({"op":"close_exploration","id":id}),
            )?;
            self.track_colab_kernel_request(&request_id);
        }
        Ok(())
    }

    fn start_review_data(
        &mut self,
        id: &str,
        action: &ExploreOp,
        actor: &str,
    ) -> Result<(), Fault> {
        let (request_id, kind) = self.dispatch_exploration(action, actor)?;
        self.pending_worker_rpcs.insert(
            request_id,
            PendingWorkerRpc {
                kind,
                recipient: WorkerRpcRecipient::Review(id.into()),
                deadline: Instant::now() + EXPLORE_RPC_TIMEOUT,
            },
        );
        Ok(())
    }

    pub(super) fn finish_review_data(&mut self, id: &str, reply: Reply) {
        if let Some(receipt) = self.guided.data_receipts.get_mut(id)
            && receipt.expires > Instant::now()
        {
            receipt.payload = Some(reply);
            self.emit("review_data_ready", None, None, None);
        }
    }

    fn approved_branch(
        &mut self,
        proposal: BranchProposal,
        reviewer: &str,
        deletion: Option<Result<branches::DeletionTarget>>,
    ) -> Response {
        // Check ownership after approval. The model cannot probe child IDs by submitting a request.
        if let Some(child) = proposal.child() {
            self.require_direct_child(child)?;
        }
        let action = match proposal {
            BranchProposal::CreateCheckpoint { names } => BranchRequest::CreateCheckpoint { names },
            BranchProposal::CreateBranch { checkpoint, name } => {
                BranchRequest::CreateBranch { checkpoint, name }
            }
            BranchProposal::CompareBranches { branch } => BranchRequest::CompareBranches { branch },
            BranchProposal::KeepCells { branch, cells } => {
                BranchRequest::PreviewKeep { branch, cells }
            }
            BranchProposal::CloseBranch { branch } => BranchRequest::CloseBranch { branch },
            BranchProposal::DeleteBranch { branch } => {
                return self.delete_child(&branch, deletion.context("Missing deletion review.")??);
            }
        };
        self.branch_action(action, reviewer)
    }

    fn validate_action(&self, item: &Submission, actor: &str) -> Result<(), Fault> {
        if item.turn.is_empty()
            || item.turn.len() > 128
            || item.request_id.is_empty()
            || item.request_id.len() > 256
        {
            return Err(Fault::invalid("A turn and request ID are required."));
        }
        if let Some((id, rev)) = &item.anchor {
            self.require_cell_reference(id, *rev)?;
        }
        match (&item.action, item.policy.mode) {
            (Action::Branch { proposal }, Mode::Explore | Mode::Live) => {
                if proposal.child().is_some_and(|id| !executions::valid_id(id)) {
                    return Err(Fault::invalid("Specify a branch ID."));
                }
                match proposal {
                    BranchProposal::CreateCheckpoint { names } => {
                        check_names(names)?;
                        if names.iter().any(|name| name.chars().any(char::is_control))
                            || names.iter().collect::<HashSet<_>>().len() != names.len()
                        {
                            return Err(Fault::invalid(
                                "Specify distinct variable names on one line.",
                            ));
                        }
                    }
                    BranchProposal::CreateBranch { checkpoint, name }
                        if !executions::valid_id(checkpoint)
                            || name.trim().is_empty()
                            || name.len() > 128
                            || name.chars().any(char::is_control) =>
                    {
                        return Err(Fault::invalid(
                            "Specify a checkpoint ID and a branch name of 1 to 128 bytes.",
                        ));
                    }
                    BranchProposal::KeepCells { cells, .. } => {
                        check_names(cells)
                            .map_err(|_| Fault::invalid("Select 1 to 32 cell IDs."))?;
                        if cells.iter().any(|id| id.chars().any(char::is_control))
                            || cells.iter().collect::<HashSet<_>>().len() != cells.len()
                        {
                            return Err(Fault::invalid("Specify distinct cell IDs."));
                        }
                    }
                    _ => {}
                }
            }
            (Action::Preview { name }, Mode::Explore) => check_names(std::slice::from_ref(name))?,
            (Action::Import { exploration, names }, Mode::Explore) => {
                self.guided.check_owner(exploration, actor)?;
                check_names(names)?;
            }
            (
                Action::Experiment {
                    exploration,
                    source,
                },
                Mode::Explore,
            ) => {
                self.guided.check_owner(exploration, actor)?;
                if source.trim().is_empty() || source.len() > MAX_REQUEST_SIZE {
                    return Err(Fault::invalid("Supply up to 4 MiB of Python code."));
                }
            }
            (Action::Cells { cells, run }, Mode::Explore | Mode::Live) => {
                if cells.is_empty()
                    || cells.len() > 32
                    || cells.iter().map(|c| c.source.len()).sum::<usize>() > MAX_REQUEST_SIZE
                {
                    return Err(Fault::invalid(
                        "Propose 1 to 32 cells with up to 4 MiB of source.",
                    ));
                }
                if item.policy.mode == Mode::Explore && *run {
                    return Err(Fault::invalid(
                        "Only the reviewer can request a live run from Explore.",
                    ));
                }
                let mut targets = HashSet::new();
                for c in cells {
                    match (&c.cell, c.revision) {
                        (Some(id), Some(rev)) => {
                            let i = self.require_cell(id, rev)?;
                            if !targets.insert(id)
                                || self.notebook.cells[i].kind != c.kind
                                || self.draft_ids().contains(id)
                            {
                                return Err(Fault::conflict(
                                    "A proposed edit has a draft, duplicate target or different type.",
                                ));
                            }
                        }
                        (None, None) => {}
                        _ => {
                            return Err(Fault::invalid(
                                "An edit needs both a cell ID and revision.",
                            ));
                        }
                    }
                }
            }
            _ => {
                return Err(Fault::invalid(
                    "This operation is unavailable in the selected agent mode.",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn submit_review(&mut self, item: Submission, actor: &str) -> Response {
        let now = Instant::now();
        self.guided.prune_expired(now);
        if let Some(previous) = self.guided.reviews.iter().find(|entry| {
            entry.review.actor == actor
                && entry.review.item.turn == item.turn
                && entry.review.item.request_id == item.request_id
        }) {
            if previous.review.item != item {
                return Err(Fault::conflict(
                    "Request ID already used with different input.",
                ));
            }
            return Ok(Reply::Review(
                self.guided.review(&previous.review.id)?.clone(),
            ));
        }
        let outcome_key = (actor.to_owned(), item.turn.clone(), item.request_id.clone());
        if let Some(outcome) = self.guided.outcomes.get(&outcome_key) {
            if outcome.input_hash != submission_hash(&item) {
                return Err(Fault::conflict(
                    "Request ID already used with different input.",
                ));
            }
            return Ok(Reply::Review(Review {
                id: outcome.id.clone(),
                actor: actor.to_owned(),
                item,
                decision: Some(outcome.decision),
                runs: outcome.runs.clone(),
                cells: outcome.cells.clone(),
            }));
        }
        self.validate_action(&item, actor)?;
        let decision = match &item.action {
            Action::Cells { run, .. }
                if item.policy.mode == Mode::Live && item.policy.live_turbo =>
            {
                Some(if *run { Decision::Run } else { Decision::Add })
            }
            Action::Cells { .. } | Action::Branch { .. } => None,
            _ => item.policy.turbo().then_some(Decision::Allow),
        };
        let pending_count = self
            .guided
            .reviews
            .iter()
            .filter(|entry| entry.review.decision.is_none() && entry.resolving.is_none())
            .count();
        if decision.is_none() && pending_count >= MAX_REVIEWS {
            return Err(Fault::conflict(
                "Too many pending requests. Decide or wait until an earlier request expires.",
            ));
        }
        let undecided_count = self
            .guided
            .reviews
            .iter()
            .filter(|entry| entry.review.decision.is_none())
            .count();
        // Retain all compact idempotency outcomes for the full REVIEW_LIFETIME; reject new
        // submissions once capacity is exhausted instead of evicting and risking duplicate writes.
        if self.guided.outcomes.len() + undecided_count >= MAX_RETAINED_REVIEWS {
            return Err(Fault::conflict(
                "Too many recent review requests in this window. Wait for earlier requests to expire before submitting more.",
            ));
        }
        // Keep the version and any error private. Submitting a review must not reveal child IDs.
        let deletion = match &item.action {
            Action::Branch {
                proposal: BranchProposal::DeleteBranch { branch },
            } => Some(self.deletion_target(branch)),
            _ => None,
        };
        let id = new_id();
        let review = Review {
            id: id.clone(),
            actor: actor.to_owned(),
            item,
            decision: None,
            runs: vec![],
            cells: vec![],
        };
        self.guided.reviews.push_back(Entry {
            review: review.clone(),
            revision: self.revision,
            variables: self.vars_generation,
            deletion,
            expires: now + REVIEW_LIFETIME,
            turn_closed: false,
            resolving: None,
        });
        if let Some(decision) = decision {
            return self.resolve_review(&id, decision, actor);
        }
        self.emit("review_requested", None, Some(actor), None);
        Ok(Reply::Review(review))
    }

    pub(super) fn end_agent_turn(&mut self, turn: &str, cancel: bool, actor: &str) -> Response {
        if cancel {
            let pending: Vec<_> = self
                .pending
                .iter()
                .filter(|id| self.runs[*id].actor == actor)
                .cloned()
                .collect();
            for id in pending {
                self.cancel(&id, actor)?;
            }
            if let Some(id) = &self.active
                && self.runs[id].actor == actor
                && let Some(worker) = &self.worker
            {
                worker.interrupt()?;
            }
        }
        let owned: Vec<_> = self
            .guided
            .owners
            .iter()
            .filter(|(_, owner)| owner.as_str() == actor)
            .map(|(id, _)| id.clone())
            .collect();
        for id in owned {
            self.guided.owners.remove(&id);
            self.request_exploration_close(&id)?;
        }
        self.guided
            .data_receipts
            .retain(|_, receipt| !(receipt.actor == actor && receipt.turn == turn));
        let mut newly_decided = Vec::new();
        for (idx, entry) in self.guided.reviews.iter_mut().enumerate() {
            if entry.review.actor == actor && entry.review.item.turn == turn {
                entry.turn_closed = true;
                if entry.review.decision.is_none()
                    && entry.resolving.is_none()
                    && (cancel || !matches!(entry.review.item.action, Action::Cells { .. }))
                {
                    entry.review.decision = Some(Decision::Reject);
                    entry.deletion = None;
                    newly_decided.push(idx);
                }
            }
        }
        for idx in newly_decided {
            let key = (
                self.guided.reviews[idx].review.actor.clone(),
                self.guided.reviews[idx].review.item.turn.clone(),
                self.guided.reviews[idx].review.item.request_id.clone(),
            );
            let outcome = IdempotencyOutcome {
                id: self.guided.reviews[idx].review.id.clone(),
                input_hash: submission_hash(&self.guided.reviews[idx].review.item),
                decision: self.guided.reviews[idx]
                    .review
                    .decision
                    .expect("newly decided"),
                runs: self.guided.reviews[idx].review.runs.clone(),
                cells: self.guided.reviews[idx].review.cells.clone(),
                expires: self.guided.reviews[idx].expires,
            };
            self.guided.outcomes.insert(key, outcome);
        }
        self.compact_closed_reviews();
        self.emit("review_closed", None, Some(actor), None);
        Ok(Reply::Ok)
    }

    /// Release heavyweight `Submission` payloads for closed-turn decided reviews once their
    /// compact idempotency outcome is stored in `self.guided.outcomes`. Never touches pending,
    /// in-progress, open-turn reviews, idempotency outcomes, or active `data_receipts`.
    fn compact_closed_reviews(&mut self) {
        self.guided
            .reviews
            .retain(|entry| !(entry.turn_closed && entry.review.decision.is_some()));
    }

    pub(super) fn finalize_deferred_branch_review(
        &mut self,
        id: &str,
        reviewer: &str,
        succeeded: bool,
    ) {
        if let Some(index) = self
            .guided
            .reviews
            .iter()
            .position(|entry| entry.review.id == id)
        {
            if self.guided.reviews[index].review.decision.is_some() {
                // Single final decision invariant: never overwrite an already-decided review.
                self.guided.reviews[index].resolving = None;
                return;
            }
            self.guided.reviews[index].resolving = None;
            self.guided.reviews[index].deletion = None;
            self.guided.reviews[index].review.decision = Some(if succeeded {
                Decision::Allow
            } else {
                Decision::Reject
            });
            let outcome = IdempotencyOutcome {
                id: self.guided.reviews[index].review.id.clone(),
                input_hash: submission_hash(&self.guided.reviews[index].review.item),
                decision: self.guided.reviews[index]
                    .review
                    .decision
                    .expect("just decided"),
                runs: self.guided.reviews[index].review.runs.clone(),
                cells: self.guided.reviews[index].review.cells.clone(),
                expires: self.guided.reviews[index].expires,
            };
            let key = (
                self.guided.reviews[index].review.actor.clone(),
                self.guided.reviews[index].review.item.turn.clone(),
                self.guided.reviews[index].review.item.request_id.clone(),
            );
            self.guided.outcomes.insert(key, outcome);
            self.compact_closed_reviews();
            self.emit("review_closed", None, Some(reviewer), None);
        }
    }

    pub(super) fn try_defer_resolve_review(
        &mut self,
        id: &str,
        decision: Decision,
        reviewer: &str,
    ) -> Result<Option<branches::DeferredBranchOp>, Fault> {
        let entry = self.guided.review_entry(id)?;
        if entry.resolving.is_some() {
            return Err(Fault::conflict("This request is already being resolved."));
        }
        if decision != Decision::Allow || entry.review.decision.is_some() {
            return Ok(None);
        }
        let review = entry.review.clone();
        let entry_revision = entry.revision;
        let entry_variables = entry.variables;
        let Action::Branch {
            proposal: BranchProposal::CreateCheckpoint { names },
        } = &review.item.action
        else {
            return Ok(None);
        };
        if self.recovery.is_some() {
            return Err(Fault::conflict(
                "resolve pending notebook recovery before making changes",
            ));
        }
        if reviewer.starts_with("agent:") || reviewer == review.actor {
            return Err(Fault::invalid("Branch requests require a user decision."));
        }
        if entry_revision != self.revision || entry_variables != self.vars_generation {
            return Err(Fault::conflict(
                "The notebook or runtime changed. Reject this request and ask again.",
            ));
        }
        self.validate_action(&review.item, &review.actor)?;
        // Reserve the review in an explicit in-progress state BEFORE dispatching async capture
        // so concurrent ResolveReview or EndAgentTurn cannot flip or duplicate its decision.
        if let Some(entry) = self.guided.reviews.iter_mut().find(|e| e.review.id == id) {
            entry.resolving = Some(Decision::Allow);
        }
        match self.start_async_capture(names, Some((id.to_owned(), reviewer.to_owned()))) {
            Ok(op) => Ok(Some(op)),
            Err(fault) => {
                // Settle the review immediately so the waiting agent does not hang for 30m.
                self.finalize_deferred_branch_review(id, reviewer, false);
                Err(fault)
            }
        }
    }

    pub(super) fn resolve_review(
        &mut self,
        id: &str,
        decision: Decision,
        reviewer: &str,
    ) -> Response {
        let entry = self.guided.review_entry(id)?;
        if entry.resolving.is_some() {
            return Err(Fault::conflict("This request is already being resolved."));
        }
        let mut review = entry.review.clone();
        if let Some(done) = review.decision {
            return if done == decision {
                Ok(Reply::Review(review))
            } else {
                Err(Fault::conflict("This request has already been decided."))
            };
        }
        if matches!(review.item.action, Action::Branch { .. })
            && (reviewer.starts_with("agent:") || reviewer == review.actor)
        {
            return Err(Fault::invalid("Branch requests require a user decision."));
        }
        if reviewer.starts_with("agent:")
            && (reviewer != review.actor
                || !review.item.policy.turbo()
                || matches!(review.item.action, Action::Cells { .. })
                    && review.item.policy.mode != Mode::Live)
        {
            return Err(Fault::invalid("This request requires a user decision."));
        }
        let index = self
            .guided
            .reviews
            .iter()
            .position(|e| e.review.id == id)
            .expect("review exists");
        let mut data_operation = None;
        if decision != Decision::Reject {
            let entry = &self.guided.reviews[index];
            if entry.revision != self.revision || entry.variables != self.vars_generation {
                return Err(Fault::conflict(
                    "The notebook or runtime changed. Reject this request and ask again.",
                ));
            }
            self.validate_action(&review.item, &review.actor)?;
            match (&review.item.action, decision) {
                (Action::Branch { proposal }, Decision::Allow) => {
                    // Only the reviewer receives the branch response. The agent gets the decision.
                    let deletion = self.guided.reviews[index].deletion.take();
                    let reply = self.approved_branch(proposal.clone(), reviewer, deletion);
                    self.guided.reviews[index].review.decision = Some(if reply.is_ok() {
                        Decision::Allow
                    } else {
                        Decision::Reject
                    });
                    let entry_snapshot = &self.guided.reviews[index];
                    let outcome_key = (
                        entry_snapshot.review.actor.clone(),
                        entry_snapshot.review.item.turn.clone(),
                        entry_snapshot.review.item.request_id.clone(),
                    );
                    let outcome = IdempotencyOutcome {
                        id: entry_snapshot.review.id.clone(),
                        input_hash: submission_hash(&entry_snapshot.review.item),
                        decision: entry_snapshot.review.decision.expect("decided"),
                        runs: entry_snapshot.review.runs.clone(),
                        cells: entry_snapshot.review.cells.clone(),
                        expires: entry_snapshot.expires,
                    };
                    self.guided.outcomes.insert(outcome_key, outcome);
                    self.compact_closed_reviews();
                    self.emit("review_closed", None, Some(reviewer), None);
                    return reply;
                }
                (Action::Cells { cells, .. }, Decision::Add | Decision::Run) => {
                    review.cells =
                        self.apply_candidates(cells, review.item.anchor.as_ref(), &review.actor)?;
                    if decision == Decision::Run {
                        for (id, revision) in &review.cells {
                            let i = self.require_cell(id, *revision)?;
                            let c = &self.notebook.cells[i];
                            if c.kind.is_executable() {
                                let run = self.enqueue(
                                    Some(id.clone()),
                                    Some(*revision),
                                    c.source.clone(),
                                    &review.actor,
                                );
                                review.runs.push(run.id);
                            }
                        }
                    }
                }
                (
                    Action::Experiment {
                        exploration,
                        source,
                    },
                    Decision::Allow,
                ) => {
                    let run = self.enqueue(None, None, source.clone(), &review.actor);
                    self.guided.experiments.insert(
                        run.id.clone(),
                        experiments::Queued {
                            exploration: exploration.clone(),
                            notebook: self.config.path.as_deref().and_then(|path| {
                                experiments::NotebookIdentity::new(
                                    path,
                                    &self.notebook,
                                    self.file_hash.as_deref(),
                                )
                            }),
                        },
                    );
                    review.runs.push(run.id);
                }
                (Action::Import { exploration, names }, Decision::Allow) => {
                    data_operation = Some(ExploreOp::ImportVariables {
                        id: exploration.clone(),
                        names: names.clone(),
                    });
                }
                (Action::Preview { name }, Decision::Allow) => {
                    data_operation = Some(ExploreOp::InspectVariable { name: name.clone() });
                }
                _ => {
                    return Err(Fault::invalid(
                        "This decision does not apply to the proposed operation.",
                    ));
                }
            }
        }
        review.decision = Some(decision);
        self.guided.reviews[index].review = review.clone();
        self.guided.reviews[index].deletion = None;
        let turn_closed = self.guided.reviews[index].turn_closed;
        let expires = self.guided.reviews[index].expires;
        let entry_ref = &self.guided.reviews[index];
        let outcome = IdempotencyOutcome {
            id: entry_ref.review.id.clone(),
            input_hash: submission_hash(&entry_ref.review.item),
            decision,
            runs: entry_ref.review.runs.clone(),
            cells: entry_ref.review.cells.clone(),
            expires,
        };
        let outcome_key = (
            entry_ref.review.actor.clone(),
            entry_ref.review.item.turn.clone(),
            entry_ref.review.item.request_id.clone(),
        );
        self.guided.outcomes.insert(outcome_key, outcome);
        if let Some(action) = data_operation {
            if !turn_closed {
                self.guided.data_receipts.insert(
                    id.to_owned(),
                    DataReceipt {
                        actor: review.actor.clone(),
                        turn: review.item.turn.clone(),
                        expires,
                        payload: None,
                    },
                );
            }
            if let Err(error) = self.start_review_data(id, &action, &review.actor) {
                self.finish_review_data(
                    id,
                    Reply::Error {
                        code: error.code.into(),
                        message: error.message,
                        cause: error.cause,
                    },
                );
            }
        }
        self.compact_closed_reviews();
        self.emit("review_closed", None, Some(reviewer), None);
        Ok(Reply::Review(review))
    }

    fn apply_candidates(
        &mut self,
        cells: &[Candidate],
        anchor: Option<&(String, u64)>,
        actor: &str,
    ) -> Result<Vec<(String, u64)>, Fault> {
        let mut next = match anchor {
            Some((id, revision)) => {
                (self.require_cell_reference(id, *revision)? + 1).max(self.branch.inherited)
            }
            None => self.notebook.cells.len().max(self.branch.inherited),
        };
        let before = self.capture_structure();
        let mut applied = Vec::with_capacity(cells.len());
        let mut changed = false;
        for proposal in cells {
            if let (Some(id), Some(rev)) = (&proposal.cell, proposal.revision) {
                let i = self.require_cell(id, rev)?;
                let cell = &mut self.notebook.cells[i];
                if cell.source != proposal.source {
                    cell.source.clone_from(&proposal.source);
                    cell.set_source_revision(rev + 1);
                    self.revisions.insert(id.clone(), rev + 1);
                    changed = true;
                }
                applied.push((id.clone(), self.revisions[id]));
            } else {
                let cell = self.insert_kind(proposal.kind, proposal.source.clone(), next);
                next += 1;
                applied.push((cell.id, cell.revision));
                changed = true;
            }
        }
        if !changed {
            self.ensure_notebook_saved(actor)?;
            return Ok(applied);
        }
        self.commit_candidates(before, actor)?;
        Ok(applied)
    }

    pub(super) fn commit_candidates(
        &mut self,
        before: StructureSnapshot,
        actor: &str,
    ) -> Result<(), Fault> {
        self.revision += 1;
        let saved = self.ensure_notebook_saved(actor).and_then(|()| {
            if self.config.path.is_none() {
                self.checkpoint()?;
                self.checkpoint_required = false;
            }
            Ok(())
        });
        if let Err(error) = saved {
            self.notebook.cells = before.cells;
            self.revisions = before.revisions;
            self.revision -= 1;
            self.checkpoint_required = self.checkpoint().is_err();
            return Err(error);
        }
        self.push_structure_undo(before, actor);
        self.emit("proposal_applied", None, Some(actor), None);
        self.replay.invalidate();
        Ok(())
    }
}
