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
    data: Option<Reply>,
}

#[derive(Default)]
pub(super) struct AgentState {
    reviews: VecDeque<Entry>,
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

    fn review_entry(&self, id: &str) -> Result<&Entry, Fault> {
        let entry = self
            .reviews
            .iter()
            .find(|e| e.review.id == id)
            .ok_or_else(|| Fault::missing("The review has expired or the kernel changed."))?;
        if entry.review.decision.is_none() && entry.expires <= Instant::now() {
            return Err(Fault::conflict("This request expired. Ask again."));
        }
        Ok(entry)
    }

    pub(super) fn review(&self, id: &str) -> Result<&Review, Fault> {
        Ok(&self.review_entry(id)?.review)
    }

    pub(super) fn reviewed_data(&self, id: &str, actor: &str) -> Response {
        let entry = self.review_entry(id)?;
        if entry.review.actor != actor {
            return Err(Fault::conflict(
                "This data receipt belongs to another agent turn.",
            ));
        }
        if entry.turn_closed || entry.expires <= Instant::now() {
            return Err(Fault::conflict("This data receipt has expired."));
        }
        if entry.review.decision != Some(Decision::Allow)
            || !matches!(
                entry.review.item.action,
                Action::Import { .. } | Action::Preview { .. }
            )
        {
            return Err(Fault::invalid(
                "There is no approved data operation for this review.",
            ));
        }
        Ok(entry.data.clone().unwrap_or(Reply::ReviewDataPending))
    }

    pub(super) fn pending(&self) -> Vec<Review> {
        let now = Instant::now();
        self.reviews
            .iter()
            .filter(|e| e.review.decision.is_none() && e.expires > now)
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
        if let Some(entry) = self
            .guided
            .reviews
            .iter_mut()
            .find(|entry| entry.review.id == id)
            && !entry.turn_closed
        {
            entry.data = Some(reply);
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
        let now = Instant::now();
        self.guided.reviews.retain(|entry| entry.expires > now);
        let pending_count = self
            .guided
            .reviews
            .iter()
            .filter(|entry| entry.review.decision.is_none())
            .count();
        if decision.is_none() && pending_count >= MAX_REVIEWS {
            return Err(Fault::conflict(
                "Too many pending requests. Decide or wait until an earlier request expires.",
            ));
        }
        self.prune_retained_reviews(if decision.is_some() {
            MAX_RETAINED_REVIEWS.saturating_sub(1)
        } else {
            MAX_RETAINED_REVIEWS
        });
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
            data: None,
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
        for entry in &mut self.guided.reviews {
            if entry.review.actor == actor && entry.review.item.turn == turn {
                entry.turn_closed = true;
                entry.data = None;
                if entry.review.decision.is_none()
                    && (cancel || !matches!(entry.review.item.action, Action::Cells { .. }))
                {
                    entry.review.decision = Some(Decision::Reject);
                }
            }
        }
        self.emit("review_closed", None, Some(actor), None);
        self.prune_retained_reviews(MAX_RETAINED_REVIEWS);
        Ok(Reply::Ok)
    }

    fn prune_retained_reviews(&mut self, max_retained: usize) {
        let mut decided_count = self
            .guided
            .reviews
            .iter()
            .filter(|entry| entry.review.decision.is_some())
            .count();
        while decided_count > max_retained {
            // Evict closed-turn decided records first, then other decided records without
            // active unread data receipts, and never evict undecided pending proposals.
            let candidate = self
                .guided
                .reviews
                .iter()
                .position(|entry| entry.turn_closed && entry.review.decision.is_some())
                .or_else(|| {
                    self.guided.reviews.iter().position(|entry| {
                        entry.review.decision.is_some()
                            && !(entry.review.decision == Some(Decision::Allow)
                                && !entry.turn_closed
                                && matches!(
                                    entry.review.item.action,
                                    Action::Import { .. } | Action::Preview { .. }
                                ))
                    })
                })
                .or_else(|| {
                    self.guided
                        .reviews
                        .iter()
                        .position(|entry| entry.review.decision.is_some())
                });
            let Some(index) = candidate else {
                break;
            };
            self.guided.reviews.remove(index);
            decided_count -= 1;
        }
    }

    pub(super) fn finalize_deferred_branch_review(
        &mut self,
        id: &str,
        reviewer: &str,
        succeeded: bool,
    ) {
        if let Some(entry) = self
            .guided
            .reviews
            .iter_mut()
            .find(|entry| entry.review.id == id)
        {
            entry.review.decision = Some(if succeeded {
                Decision::Allow
            } else {
                Decision::Reject
            });
            self.emit("review_closed", None, Some(reviewer), None);
            self.prune_retained_reviews(MAX_RETAINED_REVIEWS);
        }
    }

    pub(super) fn try_defer_resolve_review(
        &mut self,
        id: &str,
        decision: Decision,
        reviewer: &str,
    ) -> Result<Option<branches::DeferredBranchOp>, Fault> {
        if decision != Decision::Allow {
            return Ok(None);
        }
        let review = self.guided.review(id)?.clone();
        if review.decision.is_some() {
            return Ok(None);
        }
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
        let entry = self
            .guided
            .reviews
            .iter()
            .find(|e| e.review.id == id)
            .expect("review exists");
        if entry.revision != self.revision || entry.variables != self.vars_generation {
            return Err(Fault::conflict(
                "The notebook or runtime changed. Reject this request and ask again.",
            ));
        }
        self.validate_action(&review.item, &review.actor)?;
        self.start_async_capture(names, Some((id.to_owned(), reviewer.to_owned())))
            .map(Some)
    }

    pub(super) fn resolve_review(
        &mut self,
        id: &str,
        decision: Decision,
        reviewer: &str,
    ) -> Response {
        let mut review = self.guided.review(id)?.clone();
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
        if let Some(action) = data_operation
            && let Err(error) = self.start_review_data(id, &action, &review.actor)
        {
            self.finish_review_data(
                id,
                Reply::Error {
                    code: error.code.into(),
                    message: error.message,
                    cause: error.cause,
                },
            );
        }
        self.emit("review_closed", None, Some(reviewer), None);
        self.prune_retained_reviews(MAX_RETAINED_REVIEWS);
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
