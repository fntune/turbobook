//! Managed ACP adapters get only the notebook tools approved for this turn.
use super::*;
use crate::client;
use crate::guided::{
    Action, BranchProposal, Candidate, Decision, ExploreOp, Mode, Review, Submission,
};
use uuid::Uuid;

pub(crate) fn tools() -> Vec<Value> {
    let string = json!({"type":"string","minLength":1});
    let selection =
        json!({"type":"array","items":string,"minItems":1,"maxItems":32,"uniqueItems":true});
    let empty = json!({});
    let id = json!({"exploration":string});
    let tools = [
        (
            "list_branches",
            "Read metadata for the current notebook branch only.",
            empty.clone(),
            vec![],
        ),
        (
            "list_checkpoints",
            "List checkpoint metadata for the current branch only.",
            empty.clone(),
            vec![],
        ),
        (
            "create_checkpoint",
            "Ask to save selected variables from this branch. Always requires user approval.",
            json!({"names":selection,"request_id":string}),
            vec!["names", "request_id"],
        ),
        (
            "create_branch",
            "Ask to open a child from this branch's checkpoint. Only the user receives the new session.",
            json!({"checkpoint":string,"name":string,"request_id":string}),
            vec!["checkpoint", "name", "request_id"],
        ),
        (
            "compare_branches",
            "Ask the user to review a direct child. Only the user receives the comparison.",
            json!({"branch":string,"request_id":string}),
            vec!["branch", "request_id"],
        ),
        (
            "keep_cells",
            "Ask the user to preview selected child cells. This never inserts or runs code.",
            json!({"branch":string,"cells":selection,"request_id":string}),
            vec!["branch", "cells", "request_id"],
        ),
        (
            "close_branch",
            "Ask the user to stop a direct child's session.",
            json!({"branch":string,"request_id":string}),
            vec!["branch", "request_id"],
        ),
        (
            "delete_branch",
            "Ask the user to close and permanently delete a direct child.",
            json!({"branch":string,"request_id":string}),
            vec!["branch", "request_id"],
        ),
        (
            "inspect_runtime",
            "List Python variable metadata and transferable types without values.",
            empty.clone(),
            vec![],
        ),
        (
            "inspect_variable",
            "Request a short preview of one variable. Reuse the request ID for a retry.",
            json!({"name":string,"request_id":string}),
            vec!["name", "request_id"],
        ),
        (
            "create_exploration",
            "Start an empty private Python kernel. Use its returned id as exploration.",
            empty,
            vec![],
        ),
        (
            "import_variables",
            "Copy only listed names into this experiment. Never reruns a cell.",
            json!({"exploration":string,"names":{"type":"array","items":string},"request_id":string}),
            vec!["exploration", "names", "request_id"],
        ),
        (
            "run_experiment",
            "Run Python and return text plus interactive_chart for each run. Chart data stays on the host. Reuse the same id when retrying.",
            json!({"exploration":string,"source":string,"request_id":string}),
            vec!["exploration", "source", "request_id"],
        ),
        (
            "close_exploration",
            "Release the temporary Python kernel.",
            id,
            vec!["exploration"],
        ),
        (
            "schema",
            "Read the SQL table and column schema. Use a cached schema when available.",
            json!({"connection":string}),
            vec!["connection"],
        ),
        (
            "propose_cells",
            "Offer ordered notebook cells. Omit cell and revision for additions. Supply both for an edit. Set run only in Live to ask to execute saved cells.",
            json!({
                "cells":{"type":"array","minItems":1,"maxItems":32,"items":{"type":"object","properties":{"source":string,"type":{"type":"string","enum":["code","markdown","sql"]},"cell":string,"revision":{"type":"integer","minimum":1}},"required":["source"],"additionalProperties":false}},
                "run":{"type":"boolean"},"request_id":string
            }),
            vec!["cells", "request_id"],
        ),
    ];
    tools.into_iter().map(|(name, description, properties, required)| json!({
        "name":name,"description":description,"inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}
    })).collect()
}

#[derive(Deserialize)]
#[serde(
    tag = "name",
    content = "arguments",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum ManagedTool {
    ListBranches {},
    ListCheckpoints {},
    CreateCheckpoint {
        names: Vec<String>,
        request_id: String,
    },
    CreateBranch {
        checkpoint: String,
        name: String,
        request_id: String,
    },
    CompareBranches {
        branch: String,
        request_id: String,
    },
    KeepCells {
        branch: String,
        cells: Vec<String>,
        request_id: String,
    },
    CloseBranch {
        branch: String,
        request_id: String,
    },
    DeleteBranch {
        branch: String,
        request_id: String,
    },
    InspectRuntime {},
    InspectVariable {
        name: String,
        request_id: String,
    },
    CreateExploration {},
    ImportVariables {
        exploration: String,
        names: Vec<String>,
        request_id: String,
    },
    RunExperiment {
        exploration: String,
        source: String,
        request_id: String,
    },
    CloseExploration {
        exploration: String,
    },
    ProposeCells {
        cells: Vec<Candidate>,
        #[serde(default)]
        run: bool,
        request_id: String,
    },
    Schema {
        connection: String,
    },
}

fn branch_metadata(state: &crate::branches::BranchState, checkpoints: bool) -> Value {
    if checkpoints {
        let items: Vec<_> = state
            .checkpoints
            .iter()
            .filter(|item| item.branch == state.current)
            .map(|item| {
                json!({"id":item.id, "cell":item.cell, "run":item.run,
                "names":item.names, "available":item.available, "size_bytes":item.size_bytes})
            })
            .collect();
        json!({"current":state.current, "checkpoints":items})
    } else {
        let items: Vec<_> = state
            .branches
            .iter()
            .filter(|branch| branch.id == state.current)
            .map(|branch| json!({"id":branch.id, "name":branch.name, "inherited":branch.inherited}))
            .collect();
        json!({"current":state.current, "branches":items})
    }
}

fn checked_recoverable(reply: Reply) -> Result<Reply> {
    match reply.checked() {
        Ok(checked) => Ok(checked),
        Err(error) if error.is::<SessionRefusal>() => Err(RecoverableError(error).into()),
        Err(error) => Err(error),
    }
}

fn inspect(client: &Client, action: ExploreOp) -> Result<Value> {
    let checked = checked_recoverable(client.call(Request::Explore { action })?)?;
    let Reply::Exploration(result) = checked else {
        bail!("Unexpected experiment response")
    };
    Ok(result)
}

fn wait_for_decision(client: &Client, path: &Path, review: Review) -> Result<Review> {
    if review.decision.is_some() {
        return Ok(review);
    }
    wait_for_review(client, path, &review, || {
        let Reply::Review(status) = client
            .call(Request::GetReview {
                id: review.id.clone(),
            })?
            .checked()?
        else {
            bail!("Unexpected review status")
        };
        Ok(status.decision.is_some().then_some(status))
    })
}

fn wait_for_data(client: &Client, path: &Path, review: &Review) -> Result<Value> {
    wait_for_review(client, path, review, || {
        match client
            .call(Request::ReviewedData {
                id: review.id.clone(),
            })?
            .checked()?
        {
            Reply::Exploration(data) => Ok(Some(data)),
            Reply::ReviewDataPending => Ok(None),
            _ => bail!("Unexpected reviewed data response"),
        }
    })
}

fn wait_for_review<T>(
    client: &Client,
    path: &Path,
    review: &Review,
    read_result: impl Fn() -> Result<Option<T>>,
) -> Result<T> {
    let mut stream = None;
    loop {
        let current = Scope::read(path)?;
        ensure!(
            current.actor == review.actor
                && current.turn_id.as_ref() == Some(&review.item.turn)
                && current.session.as_deref() == Some(client.id())
                && current.policy == Some(review.item.policy),
            "The turn ended or changed."
        );
        if let Some(result) = read_result()? {
            return Ok(result);
        }
        let Some(subscription) = &mut stream else {
            let subscription = client.subscribe(None)?;
            subscription.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
            stream = Some(subscription);
            continue;
        };
        match subscription.recv() {
            Ok(Some(_)) => {}
            Ok(None) => bail!("The notebook disconnected."),
            Err(e)
                if e.chain().any(|cause| {
                    cause.downcast_ref::<io::Error>().is_some_and(|io| {
                        matches!(
                            io.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        )
                    })
                }) => {}
            Err(e) => return Err(e),
        }
    }
}

// Managed adapters share the same text results. The desktop fetches rich output by run ID.
fn model_outputs(mut previews: Vec<OutputPreview>) -> Vec<OutputPreview> {
    for preview in &mut previews {
        if let OutputPreview::Complete { output } = preview {
            output
                .data
                .retain(|mime, _| matches!(mime.as_str(), "text/plain" | "application/json"));
        }
    }
    previews
}

struct ReviewedRun {
    run: RunState,
    interactive_chart: Option<bool>,
    outputs: Vec<OutputPreview>,
    proceed: bool,
}

// The normal receipt stream contains completed links. Save accepted runs
// separately so Stop and crash recovery can also find an unfinished run.
pub(crate) fn started_runs(scope_file: &Path) -> PathBuf {
    scope_file.with_added_extension("started")
}

fn reviewed_run(client: &Client, id: &str) -> Result<ReviewedRun> {
    let (status, pause) = client::wait_for_run_status(client, id)?;
    let Reply::RunDetails {
        run,
        interactive_chart,
        outputs,
        ..
    } = client
        .call(Request::RunDetails { id: id.into() })?
        .checked()?
    else {
        bail!("Expected run details")
    };
    Ok(ReviewedRun {
        run,
        interactive_chart,
        outputs: model_outputs(outputs),
        proceed: pause.is_none() && status.outcome == Some(Outcome::Succeeded),
    })
}

#[derive(Debug)]
pub(crate) struct UserRejected;

impl std::fmt::Display for UserRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The user rejected this action. Do not retry it.")
    }
}

impl std::error::Error for UserRejected {}

/// Error proven to have occurred before any notebook mutation or execution was applied.
#[derive(Debug)]
pub(crate) struct RecoverableError(anyhow::Error);

impl std::fmt::Display for RecoverableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl std::error::Error for RecoverableError {}

/// Error after submitting a mutating/reviewed request where the server may have
/// already applied the action or started execution.
#[derive(Debug)]
pub(crate) struct UncertainOutcome(anyhow::Error);

impl std::fmt::Display for UncertainOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl std::error::Error for UncertainOutcome {}

fn complete_review(
    client: &Client,
    scope_file: &Path,
    scope: &Scope,
    turn: &str,
    session: &str,
    policy: crate::guided::Policy,
    review: Review,
) -> Result<Value> {
    if policy.mode == Mode::Explore
        && matches!(review.item.action, Action::Cells { .. })
        && review.decision.is_none()
    {
        return Ok(
            json!({"proposal":review.id,"status":"awaiting_user","message":"The cells have been offered for review. Finish your answer now."}),
        );
    }
    let status = wait_for_decision(client, scope_file, review)?;
    ensure!(status.decision != Some(Decision::Reject), UserRejected);
    if matches!(status.item.action, Action::Branch { .. }) {
        return Ok(json!({"decision":status.decision}));
    }
    if matches!(
        status.item.action,
        Action::Preview { .. } | Action::Import { .. }
    ) {
        return wait_for_data(client, scope_file, &status);
    }
    let mut link = json!({"notebook":scope.notebook,"session":session});
    let started = started_runs(scope_file);
    // A single approval can enqueue multiple cells. Stop may interrupt the first.
    for run in &status.runs {
        link["run"] = json!(run);
        append_link(&started, turn, &link)?;
    }
    let mut results = vec![];
    for run in &status.runs {
        let result = reviewed_run(client, run)?;
        let interactive_chart = result.interactive_chart;
        link["run"] = json!(run);
        link["interactive_chart"] = json!(interactive_chart);
        append_link(scope_file, turn, &link)?;
        let run = result.run;
        results.push(json!({
            "run":run.id, "cell":run.cell, "revision":run.revision,
            "detail":{"outcome":run.outcome}, "outputs":result.outputs,
            "interactive_chart":interactive_chart
        }));
        if !result.proceed {
            break;
        }
    }
    Ok(json!({"decision":status.decision,"cells":status.cells,"results":results}))
}

fn lookup_accepted_review(client: &Client, id: &str) -> Result<Review> {
    let Reply::Review(review) = client
        .call(Request::GetReview { id: id.into() })?
        .checked()?
    else {
        bail!("Expected notebook review")
    };
    Ok(review)
}

fn recheck_accepted_review(
    client: &Client,
    scope_file: &Path,
    scope: &Scope,
    turn: &str,
    session: &str,
    policy: crate::guided::Policy,
    accepted: Review,
) -> Result<Value> {
    // Once SubmitReview has returned Ok(Reply::Review), the server already accepted
    // the mutation/request. NEVER call SubmitReview again (which could duplicate the
    // mutation after the 30-minute idempotency window expires); query read-only instead.
    let review = match lookup_accepted_review(client, &accepted.id) {
        Ok(fresh) => fresh,
        Err(_)
            if accepted.decision.is_some()
                && (!accepted.runs.is_empty()
                    || matches!(
                        accepted.item.action,
                        Action::Preview { .. } | Action::Import { .. }
                    )) =>
        {
            accepted
        }
        Err(error) => return Err(error),
    };
    complete_review(client, scope_file, scope, turn, session, policy, review)
}

enum ToolDispatch {
    Immediate(Value),
    Review { action: Action, request_id: String },
}

fn dispatch_tool(
    client: &Client,
    policy: crate::guided::Policy,
    tool: ManagedTool,
) -> Result<ToolDispatch> {
    let (action, request_id) = match tool {
        ManagedTool::ListBranches {} | ManagedTool::ListCheckpoints {} => {
            let checkpoints = matches!(tool, ManagedTool::ListCheckpoints {});
            let action = if checkpoints {
                BranchRequest::ListCheckpoints
            } else {
                BranchRequest::ListBranches
            };
            let checked = checked_recoverable(client.call(Request::Branch { action })?)?;
            let Reply::Branch(state) = checked else {
                bail!("Expected notebook branch metadata")
            };
            return Ok(ToolDispatch::Immediate(branch_metadata(
                &state,
                checkpoints,
            )));
        }
        ManagedTool::CreateCheckpoint { names, request_id } => (
            Action::Branch {
                proposal: BranchProposal::CreateCheckpoint { names },
            },
            request_id,
        ),
        ManagedTool::CreateBranch {
            checkpoint,
            name,
            request_id,
        } => (
            Action::Branch {
                proposal: BranchProposal::CreateBranch { checkpoint, name },
            },
            request_id,
        ),
        ManagedTool::CompareBranches { branch, request_id } => (
            Action::Branch {
                proposal: BranchProposal::CompareBranches { branch },
            },
            request_id,
        ),
        ManagedTool::KeepCells {
            branch,
            cells,
            request_id,
        } => (
            Action::Branch {
                proposal: BranchProposal::KeepCells { branch, cells },
            },
            request_id,
        ),
        ManagedTool::CloseBranch { branch, request_id } => (
            Action::Branch {
                proposal: BranchProposal::CloseBranch { branch },
            },
            request_id,
        ),
        ManagedTool::DeleteBranch { branch, request_id } => (
            Action::Branch {
                proposal: BranchProposal::DeleteBranch { branch },
            },
            request_id,
        ),
        ManagedTool::InspectRuntime {} => {
            return Ok(ToolDispatch::Immediate(inspect(
                client,
                ExploreOp::InspectRuntime,
            )?));
        }
        ManagedTool::Schema { connection } => {
            let checked = checked_recoverable(client.call(Request::IntrospectSchema {
                connection,
                refresh: false,
            })?)?;
            return Ok(ToolDispatch::Immediate(result_for(checked)?));
        }
        ManagedTool::ProposeCells {
            cells,
            run,
            request_id,
        } => (Action::Cells { cells, run }, request_id),
        _ if policy.mode != Mode::Explore => {
            return Err(RecoverableError(anyhow::anyhow!(
                "Only Explore can inspect values or run experiments."
            ))
            .into());
        }
        ManagedTool::InspectVariable { name, request_id } => (Action::Preview { name }, request_id),
        ManagedTool::CreateExploration {} => {
            return Ok(ToolDispatch::Immediate(inspect(
                client,
                ExploreOp::CreateExploration {
                    id: Uuid::new_v4().to_string(),
                    sandbox: false,
                },
            )?));
        }
        ManagedTool::CloseExploration { exploration } => {
            return Ok(ToolDispatch::Immediate(inspect(
                client,
                ExploreOp::CloseExploration { id: exploration },
            )?));
        }
        ManagedTool::ImportVariables {
            exploration,
            names,
            request_id,
        } => (Action::Import { exploration, names }, request_id),
        ManagedTool::RunExperiment {
            exploration,
            source,
            request_id,
        } => (
            Action::Experiment {
                exploration,
                source,
            },
            request_id,
        ),
    };
    Ok(ToolDispatch::Review { action, request_id })
}

fn submit_and_complete_review(
    client: &Client,
    scope_file: &Path,
    scope: &Scope,
    turn: &str,
    session: &str,
    policy: crate::guided::Policy,
    item: Submission,
) -> Result<Value> {
    let mut accepted_review = None;
    let initial = match client.call(Request::SubmitReview { item: item.clone() }) {
        Ok(reply) => match checked_recoverable(reply) {
            Ok(Reply::Review(review)) => {
                accepted_review = Some(review.clone());
                complete_review(client, scope_file, scope, turn, session, policy, review)
            }
            Ok(_) => Err(anyhow::anyhow!("Expected notebook review")),
            // Explicit server refusal on initial SubmitReview proves nothing was applied.
            Err(error) if error.is::<RecoverableError>() => return Err(error),
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    };
    let first_error = match initial {
        Ok(value) => return Ok(value),
        Err(error) if error.is::<UserRejected>() => return Err(error),
        Err(error) => error,
    };
    if Scope::read(scope_file).is_err() {
        return Err(UncertainOutcome(first_error).into());
    }
    let recheck = (|| -> Result<Value> {
        let retry_client = Client::connect(None, Some(session))?.named(scope.actor.clone());
        if let Some(accepted) = accepted_review {
            return recheck_accepted_review(
                &retry_client,
                scope_file,
                scope,
                turn,
                session,
                policy,
                accepted,
            );
        }
        // Only when the initial SubmitReview itself failed before returning any reply
        // (transport error with no acceptance confirmation), perform a strictly read-only
        // lookup using the exact same idempotency request_id — NEVER re-send SubmitReview,
        // because an expired review (>30 min) would otherwise be executed a second time!
        let Reply::Review(review) = retry_client.call(Request::FindReview { item })?.checked()?
        else {
            bail!("Expected notebook review")
        };
        complete_review(
            &retry_client,
            scope_file,
            scope,
            turn,
            session,
            policy,
            review,
        )
    })();
    match recheck {
        Ok(value) => Ok(value),
        Err(error) if error.is::<UserRejected>() => Err(error),
        Err(_) => Err(UncertainOutcome(first_error).into()),
    }
}

pub(crate) fn call(params: &Value, scope_file: &Path) -> Result<Value> {
    let scope = Scope::read(scope_file)?;
    let policy = scope
        .policy
        .context("No managed notebook turn is active.")?;
    ensure!(
        policy.mode != Mode::Ask,
        RecoverableError(anyhow::anyhow!("Ask can only use the supplied context."))
    );
    let turn = scope.turn_id.clone().context("No active turn")?;
    let session = scope.session.clone().context("No session selected")?;
    let client = Client::connect(None, Some(&session))?.named(scope.actor.clone());
    let tool: ManagedTool =
        serde_json::from_value(json!({"name":params["name"],"arguments":params["arguments"]}))
            .map_err(|error| RecoverableError(error.into()))?;
    let (action, request_id) = match dispatch_tool(&client, policy, tool)? {
        ToolDispatch::Immediate(value) => return Ok(value),
        ToolDispatch::Review { action, request_id } => (action, request_id),
    };
    // Preserve inherited cell references as read-only positioning anchors;
    // the session clamps insertions past inherited cells while rejecting edits.
    let anchor = scope.cell.clone().zip(scope.revision);
    let item = Submission {
        turn: turn.clone(),
        request_id,
        policy,
        anchor,
        action,
    };
    submit_and_complete_review(&client, scope_file, &scope, &turn, &session, policy, item)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Envelope;
    use std::{
        io::BufReader,
        os::unix::net::UnixListener,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread,
    };

    #[test]
    fn user_rejected_error_downcasts_cleanly() {
        let err: anyhow::Error = UserRejected.into();
        assert!(err.is::<UserRejected>());
        assert!(err.to_string().contains("rejected"));
    }

    #[test]
    fn guided_call_preserves_inherited_branch_anchor_for_review_submission() -> Result<()> {
        let session_id = Uuid::new_v4().simple().to_string();
        let root = crate::client::root()?;
        let socket = crate::client::session_socket(&root, &session_id);
        let listener = UnixListener::bind(&socket)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let seen_anchor = Arc::new(std::sync::Mutex::new(None::<Option<(String, u64)>>));
        let seen_for_server = seen_anchor.clone();
        let server = thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else { break };
                let mut reader = BufReader::new(match stream.try_clone() {
                    Ok(clone) => clone,
                    Err(_) => continue,
                });
                let Ok(Some(env)) = crate::client::receive::<Envelope>(&mut reader) else {
                    continue;
                };
                let reply = match env.request {
                    Request::SubmitReview { item } => {
                        *seen_for_server.lock().unwrap() = Some(item.anchor.clone());
                        Reply::Review(Review {
                            id: "rev-1".into(),
                            actor: env.actor,
                            item,
                            decision: None,
                            runs: vec![],
                            cells: vec![],
                        })
                    }
                    _ => Reply::Ok,
                };
                let _ = crate::client::send(&mut stream, &reply);
            }
        });

        use std::os::unix::fs::OpenOptionsExt as _;
        let dir = tempfile::tempdir()?;
        let scope_file = dir.path().join("scope");
        let turn_id = Uuid::new_v4().to_string();
        let lock_path = scope_file.with_added_extension(format!("{turn_id}.lock"));
        let _owner = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&lock_path)?;
        _owner.try_lock()?;
        crate::write_atomic(
            &scope_file,
            &serde_json::to_vec(&json!({
                "actor": "agent:test",
                "turn_id": turn_id,
                "notebook": dir.path().join("branch.tb"),
                "policy": {"mode": "explore", "explore_turbo": false, "live_turbo": false},
                "session": session_id,
                "cell": "inh-1",
                "revision": 1
            }))?,
        )?;

        let result = call(
            &json!({
                "name": "propose_cells",
                "arguments": {
                    "request_id": "req-inh",
                    "cells": [{"source": "y = 1"}]
                }
            }),
            &scope_file,
        )?;
        assert_eq!(result["status"], "awaiting_user");
        assert_eq!(
            *seen_anchor.lock().unwrap(),
            Some(Some(("inh-1".into(), 1)))
        );

        stop.store(true, Ordering::SeqCst);
        let _ = std::os::unix::net::UnixStream::connect(&socket);
        let _ = server.join();
        let _ = std::fs::remove_file(&socket);
        Ok(())
    }

    #[test]
    fn managed_previews_retain_text_but_keep_images_and_chart_series_on_host() {
        let previews = vec![
            OutputPreview::Complete {
                output: Output {
                    kind: "display_data".into(),
                    data: [
                        ("text/plain".into(), "loss".into()),
                        ("image/png".into(), "bytes".into()),
                        (
                            "application/vnd.turbobook.chart+json".into(),
                            "series".into(),
                        ),
                    ]
                    .into(),
                    ..Output::default()
                },
            },
            OutputPreview::Reference {
                text: "large result".into(),
            },
        ];
        assert_eq!(
            json!(model_outputs(previews)),
            json!([
                {"kind":"complete","output":{"type":"display_data","data":{"text/plain":"loss"}}},
                {"kind":"reference","text":"large result"}
            ])
        );
    }

    #[test]
    fn live_turbo_post_acceptance_expired_review_and_run_never_resubmits() -> Result<()> {
        use crate::protocol::{
            Actor, ActorKind, Cursor, Lifetime, OutputOwner, OutputRange, Projection, SessionState,
            StreamFrame,
        };
        use std::os::unix::fs::OpenOptionsExt as _;
        use std::sync::atomic::AtomicUsize;

        let make_scope = |dir: &Path, session_id: &str| -> Result<(PathBuf, std::fs::File)> {
            let scope_file = dir.join("scope");
            let turn_id = Uuid::new_v4().to_string();
            let lock_path = scope_file.with_added_extension(format!("{turn_id}.lock"));
            let owner = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&lock_path)?;
            owner.try_lock()?;
            crate::write_atomic(
                &scope_file,
                &serde_json::to_vec(&json!({
                    "actor": "agent:live-turbo",
                    "turn_id": turn_id,
                    "notebook": dir.join("book.tb"),
                    "policy": {"mode": "live", "explore_turbo": false, "live_turbo": true},
                    "session": session_id
                }))?,
            )?;
            Ok((scope_file, owner))
        };

        // Case 1: Both review (>30 min) and run expired after acceptance -> UncertainOutcome,
        // and SubmitReview is sent ONLY ONCE.
        let session_id = Uuid::new_v4().simple().to_string();
        let root = crate::client::root()?;
        let socket = crate::client::session_socket(&root, &session_id);
        let listener = UnixListener::bind(&socket)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let submit_count = Arc::new(AtomicUsize::new(0));
        let submit_s = submit_count.clone();
        let review_status_count = Arc::new(AtomicUsize::new(0));
        let status_s = review_status_count.clone();
        let sid_s = session_id.clone();
        let server = thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else { break };
                let mut reader = BufReader::new(match stream.try_clone() {
                    Ok(clone) => clone,
                    Err(_) => continue,
                });
                let Ok(Some(env)) = crate::client::receive::<Envelope>(&mut reader) else {
                    continue;
                };
                match env.request {
                    Request::SubmitReview { item } => {
                        submit_s.fetch_add(1, Ordering::SeqCst);
                        let _ = crate::client::send(
                            &mut stream,
                            &Reply::Review(Review {
                                id: "rev-expired".into(),
                                actor: env.actor,
                                item,
                                decision: Some(Decision::Run),
                                runs: vec!["run-expired".into()],
                                cells: vec![("c-1".into(), 1)],
                            }),
                        );
                    }
                    Request::GetReview { .. } => {
                        status_s.fetch_add(1, Ordering::SeqCst);
                        let _ = crate::client::send(
                            &mut stream,
                            &Reply::Error {
                                code: "not_found".into(),
                                message: "The review has expired or the kernel changed.".into(),
                                cause: None,
                            },
                        );
                    }
                    Request::Subscribe { .. } => {
                        // Run expired / evicted from projection.
                        let frame = StreamFrame::Projection(Box::new(Projection {
                            cursor: Cursor {
                                session: sid_s.clone(),
                                sequence: 1,
                            },
                            state: SessionState {
                                path: None,
                                lifetime: Lifetime::Headless,
                                python: PathBuf::from("/usr/bin/python3"),
                                revision: 1,
                                saved_revision: 1,
                                active: None,
                                pending: vec![],
                                pause: None,
                                drafts: vec![],
                                editor_count: 0,
                                recovery_available: false,
                                recovered_drafts: vec![],
                                unknown_runs: vec![],
                                stdin_prompt: None,
                                kernel_pid: None,
                                kernel_rss_bytes: None,
                                python_version: None,
                                vars_generation: 0,
                                backend: crate::colab::KernelBackend::Local,
                                drive: None,
                                draft_generation: 0,
                                kernel_generation: 0,
                                drive_sync_in_flight: false,
                                drive_sync_operation_id: None,
                                last_drive_pull_outcome: None,
                            },
                            cells: vec![],
                            runs: vec![],
                        }));
                        let _ = crate::client::send(&mut stream, &frame);
                    }
                    Request::RunDetails { .. } => {
                        let _ = crate::client::send(
                            &mut stream,
                            &Reply::Error {
                                code: "not_found".into(),
                                message: "run not found".into(),
                                cause: None,
                            },
                        );
                    }
                    _ => {
                        let _ = crate::client::send(&mut stream, &Reply::Ok);
                    }
                }
            }
        });

        let dir = tempfile::tempdir()?;
        let (scope_file, _owner) = make_scope(dir.path(), &session_id)?;
        let err = call(
            &json!({
                "name": "propose_cells",
                "arguments": {
                    "request_id": "req-live-expired",
                    "run": true,
                    "cells": [{"source": "expensive_mutation()"}]
                }
            }),
            &scope_file,
        )
        .unwrap_err();
        assert!(
            err.is::<UncertainOutcome>(),
            "expected UncertainOutcome after post-acceptance expiry, got: {err:#}"
        );
        assert!(
            !err.is::<RecoverableError>(),
            "post-acceptance failure must never be RecoverableError"
        );
        assert_eq!(
            submit_count.load(Ordering::SeqCst),
            1,
            "SubmitReview MUST NEVER be sent more than once after acceptance"
        );
        assert_eq!(
            review_status_count.load(Ordering::SeqCst),
            1,
            "recheck should query existing accepted review read-only"
        );

        stop.store(true, Ordering::SeqCst);
        let _ = std::os::unix::net::UnixStream::connect(&socket);
        let _ = server.join();
        let _ = std::fs::remove_file(&socket);

        // Case 2: Review expired (>30 min), first RunDetails fails transiently,
        // reconnect recovers surviving run read-only via RunDetails without re-submitting.
        let session_id_2 = Uuid::new_v4().simple().to_string();
        let socket_2 = crate::client::session_socket(&root, &session_id_2);
        let listener_2 = UnixListener::bind(&socket_2)?;
        let stop_2 = Arc::new(AtomicBool::new(false));
        let stop_2_flag = stop_2.clone();
        let submit_count_2 = Arc::new(AtomicUsize::new(0));
        let submit_2_s = submit_count_2.clone();
        let details_count_2 = Arc::new(AtomicUsize::new(0));
        let details_2_s = details_count_2.clone();
        let sid_2_s = session_id_2.clone();
        let server_2 = thread::spawn(move || {
            for stream in listener_2.incoming() {
                if stop_2_flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else { break };
                let mut reader = BufReader::new(match stream.try_clone() {
                    Ok(clone) => clone,
                    Err(_) => continue,
                });
                let Ok(Some(env)) = crate::client::receive::<Envelope>(&mut reader) else {
                    continue;
                };
                match env.request {
                    Request::SubmitReview { item } => {
                        submit_2_s.fetch_add(1, Ordering::SeqCst);
                        let _ = crate::client::send(
                            &mut stream,
                            &Reply::Review(Review {
                                id: "rev-old".into(),
                                actor: env.actor,
                                item,
                                decision: Some(Decision::Run),
                                runs: vec!["run-surviving".into()],
                                cells: vec![("c-2".into(), 1)],
                            }),
                        );
                    }
                    Request::GetReview { .. } => {
                        let _ = crate::client::send(
                            &mut stream,
                            &Reply::Error {
                                code: "not_found".into(),
                                message: "The review has expired or the kernel changed.".into(),
                                cause: None,
                            },
                        );
                    }
                    Request::Subscribe { .. } => {
                        let frame = StreamFrame::Projection(Box::new(Projection {
                            cursor: Cursor {
                                session: sid_2_s.clone(),
                                sequence: 1,
                            },
                            state: SessionState {
                                path: None,
                                lifetime: Lifetime::Headless,
                                python: PathBuf::from("/usr/bin/python3"),
                                revision: 1,
                                saved_revision: 1,
                                active: None,
                                pending: vec![],
                                pause: None,
                                drafts: vec![],
                                editor_count: 0,
                                recovery_available: false,
                                recovered_drafts: vec![],
                                unknown_runs: vec![],
                                stdin_prompt: None,
                                kernel_pid: None,
                                kernel_rss_bytes: None,
                                python_version: None,
                                vars_generation: 0,
                                backend: crate::colab::KernelBackend::Local,
                                drive: None,
                                draft_generation: 0,
                                kernel_generation: 0,
                                drive_sync_in_flight: false,
                                drive_sync_operation_id: None,
                                last_drive_pull_outcome: None,
                            },
                            cells: vec![],
                            runs: vec![RunState {
                                id: "run-surviving".into(),
                                cell: Some("c-2".into()),
                                revision: Some(1),
                                source: "x = 42".into(),
                                actor: Actor {
                                    id: env.actor.clone(),
                                    kind: ActorKind::Cli,
                                },
                                started: true,
                                outcome: Some(Outcome::Succeeded),
                                outputs: OutputRange {
                                    owner: OutputOwner::Run {
                                        id: "run-surviving".into(),
                                    },
                                    count: 0,
                                },
                                duration_ms: Some(1),
                                kernel_generation: None,
                            }],
                        }));
                        let _ = crate::client::send(&mut stream, &frame);
                    }
                    Request::RunDetails { id } => {
                        let n = details_2_s.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            let _ = crate::client::send(
                                &mut stream,
                                &Reply::Error {
                                    code: "internal".into(),
                                    message: "transient disconnect".into(),
                                    cause: None,
                                },
                            );
                        } else {
                            let _ = crate::client::send(
                                &mut stream,
                                &Reply::RunDetails {
                                    run: RunState {
                                        id: id.clone(),
                                        cell: Some("c-2".into()),
                                        revision: Some(1),
                                        source: "x = 42".into(),
                                        actor: Actor {
                                            id: env.actor,
                                            kind: ActorKind::Cli,
                                        },
                                        started: true,
                                        outcome: Some(Outcome::Succeeded),
                                        outputs: OutputRange {
                                            owner: OutputOwner::Run { id },
                                            count: 0,
                                        },
                                        duration_ms: Some(1),
                                        kernel_generation: None,
                                    },
                                    pause: None,
                                    outputs: vec![],
                                    interactive_chart: None,
                                },
                            );
                        }
                    }
                    _ => {
                        let _ = crate::client::send(&mut stream, &Reply::Ok);
                    }
                }
            }
        });

        let dir_2 = tempfile::tempdir()?;
        let (scope_file_2, _owner_2) = make_scope(dir_2.path(), &session_id_2)?;
        let recovered = call(
            &json!({
                "name": "propose_cells",
                "arguments": {
                    "request_id": "req-live-recover",
                    "run": true,
                    "cells": [{"source": "x = 42"}]
                }
            }),
            &scope_file_2,
        )?;
        assert_eq!(recovered["results"][0]["run"], "run-surviving");
        assert_eq!(
            submit_count_2.load(Ordering::SeqCst),
            1,
            "SubmitReview MUST only be sent once on read-only run recovery"
        );

        stop_2.store(true, Ordering::SeqCst);
        let _ = std::os::unix::net::UnixStream::connect(&socket_2);
        let _ = server_2.join();
        let _ = std::fs::remove_file(&socket_2);
        Ok(())
    }

    #[test]
    fn wait_for_decision_queries_get_review_rather_than_review_status() -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt as _;
        use std::sync::atomic::AtomicUsize;

        let session_id = Uuid::new_v4().simple().to_string();
        let root = crate::client::root()?;
        let socket = crate::client::session_socket(&root, &session_id);
        let listener = UnixListener::bind(&socket)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let get_review_calls = Arc::new(AtomicUsize::new(0));
        let get_review_s = get_review_calls.clone();
        let review_status_calls = Arc::new(AtomicUsize::new(0));
        let review_status_s = review_status_calls.clone();
        let submitted_item = Arc::new(std::sync::Mutex::new(None::<Submission>));
        let submitted_item_s = submitted_item.clone();

        let server = thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else { break };
                let mut reader = BufReader::new(match stream.try_clone() {
                    Ok(clone) => clone,
                    Err(_) => continue,
                });
                let Ok(Some(env)) = crate::client::receive::<Envelope>(&mut reader) else {
                    continue;
                };
                let reply = match env.request {
                    Request::SubmitReview { item } => {
                        *submitted_item_s.lock().unwrap() = Some(item.clone());
                        Reply::Review(Review {
                            id: "rev-decided-after-evict".into(),
                            actor: env.actor,
                            item,
                            decision: None,
                            runs: vec![],
                            cells: vec![],
                        })
                    }
                    Request::ReviewStatus { .. } => {
                        review_status_s.fetch_add(1, Ordering::SeqCst);
                        Reply::Error {
                            code: "not_found".into(),
                            message: "review cleared from active reviews".into(),
                            cause: None,
                        }
                    }
                    Request::GetReview { id } => {
                        get_review_s.fetch_add(1, Ordering::SeqCst);
                        let item = submitted_item_s.lock().unwrap().clone().unwrap();
                        Reply::Review(Review {
                            id,
                            actor: env.actor,
                            item,
                            decision: Some(Decision::Allow),
                            runs: vec![],
                            cells: vec![],
                        })
                    }
                    _ => Reply::Ok,
                };
                let _ = crate::client::send(&mut stream, &reply);
            }
        });

        let dir = tempfile::tempdir()?;
        let scope_file = dir.path().join("scope");
        let turn_id = Uuid::new_v4().to_string();
        let lock_path = scope_file.with_added_extension(format!("{turn_id}.lock"));
        let _owner = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&lock_path)?;
        _owner.try_lock()?;
        crate::write_atomic(
            &scope_file,
            &serde_json::to_vec(&json!({
                "actor": "agent:guided-test",
                "turn_id": turn_id,
                "notebook": dir.path().join("book.tb"),
                "policy": {"mode": "live", "explore_turbo": false, "live_turbo": false},
                "session": session_id
            }))?,
        )?;

        let result = call(
            &json!({
                "name": "create_checkpoint",
                "arguments": {
                    "request_id": "req-cp-get-review",
                    "names": ["x"]
                }
            }),
            &scope_file,
        )?;
        assert_eq!(result["decision"], "allow");
        assert_eq!(
            review_status_calls.load(Ordering::SeqCst),
            0,
            "wait_for_decision must use Request::GetReview, never Request::ReviewStatus"
        );
        assert!(
            get_review_calls.load(Ordering::SeqCst) >= 1,
            "wait_for_decision must query Request::GetReview"
        );

        stop.store(true, Ordering::SeqCst);
        let _ = std::os::unix::net::UnixStream::connect(&socket);
        let _ = server.join();
        let _ = std::fs::remove_file(&socket);
        Ok(())
    }

    #[test]
    fn guided_call_lost_initial_submit_uses_read_only_find_review_across_expiry_and_recovery()
    -> Result<()> {
        use crate::protocol::{
            Actor, ActorKind, Cursor, ErrorCause, Lifetime, OutputOwner, OutputRange, Projection,
            SessionState, StreamFrame,
        };
        use std::os::unix::fs::OpenOptionsExt as _;
        use std::sync::atomic::AtomicUsize;

        let make_scope = |dir: &Path, session_id: &str| -> Result<(PathBuf, std::fs::File)> {
            let scope_file = dir.join("scope");
            let turn_id = Uuid::new_v4().to_string();
            let lock_path = scope_file.with_added_extension(format!("{turn_id}.lock"));
            let owner = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&lock_path)?;
            owner.try_lock()?;
            crate::write_atomic(
                &scope_file,
                &serde_json::to_vec(&json!({
                    "actor": "agent:live-turbo",
                    "turn_id": turn_id,
                    "notebook": dir.join("book.tb"),
                    "policy": {"mode": "live", "explore_turbo": false, "live_turbo": true},
                    "session": session_id
                }))?,
            )?;
            Ok((scope_file, owner))
        };

        let root = crate::client::root()?;

        // Case A: Initial SubmitReview applied on server, response lost, >30 min expires review ->
        // retry sends strictly read-only Request::FindReview, receives NotFound, returns
        // UncertainOutcome, and SubmitReview is sent ONLY ONCE!
        let session_a = Uuid::new_v4().simple().to_string();
        let socket_a = crate::client::session_socket(&root, &session_a);
        let listener_a = UnixListener::bind(&socket_a)?;
        let stop_a = Arc::new(AtomicBool::new(false));
        let stop_a_flag = stop_a.clone();
        let submit_a = Arc::new(AtomicUsize::new(0));
        let submit_a_s = submit_a.clone();
        let find_a = Arc::new(AtomicUsize::new(0));
        let find_a_s = find_a.clone();
        let server_a = thread::spawn(move || {
            for stream in listener_a.incoming() {
                if stop_a_flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else { break };
                let mut reader = BufReader::new(match stream.try_clone() {
                    Ok(clone) => clone,
                    Err(_) => continue,
                });
                let Ok(Some(env)) = crate::client::receive::<Envelope>(&mut reader) else {
                    continue;
                };
                match env.request {
                    Request::SubmitReview { .. } => {
                        submit_a_s.fetch_add(1, Ordering::SeqCst);
                        // Simulate server applying review, then losing the response before reply!
                        drop(stream);
                    }
                    Request::FindReview { .. } => {
                        find_a_s.fetch_add(1, Ordering::SeqCst);
                        let _ = crate::client::send(
                            &mut stream,
                            &Reply::Error {
                                cause: Some(ErrorCause::NotFound),
                                code: "not_found".into(),
                                message: "The review was not found or has expired.".into(),
                            },
                        );
                    }
                    _ => {
                        let _ = crate::client::send(&mut stream, &Reply::Ok);
                    }
                }
            }
        });

        let dir_a = tempfile::tempdir()?;
        let (scope_a, _owner_a) = make_scope(dir_a.path(), &session_a)?;
        let err_a = call(
            &json!({
                "name": "propose_cells",
                "arguments": {
                    "request_id": "req-lost-expired",
                    "run": true,
                    "cells": [{"source": "side_effect_once()"}]
                }
            }),
            &scope_a,
        )
        .unwrap_err();
        assert!(
            err_a.is::<UncertainOutcome>(),
            "expired lost-response SubmitReview must return UncertainOutcome, got: {err_a:#}"
        );
        assert_eq!(
            submit_a.load(Ordering::SeqCst),
            1,
            "SubmitReview MUST be sent only once even when initial response is lost"
        );
        assert_eq!(
            find_a.load(Ordering::SeqCst),
            1,
            "retry after lost initial SubmitReview response MUST query Request::FindReview"
        );

        stop_a.store(true, Ordering::SeqCst);
        let _ = std::os::unix::net::UnixStream::connect(&socket_a);
        let _ = server_a.join();
        let _ = std::fs::remove_file(&socket_a);

        // Case B: Initial SubmitReview applied on server, response lost, BEFORE expiry ->
        // retry sends Request::FindReview, receives existing Review, and succeeds cleanly!
        let session_b = Uuid::new_v4().simple().to_string();
        let socket_b = crate::client::session_socket(&root, &session_b);
        let listener_b = UnixListener::bind(&socket_b)?;
        let stop_b = Arc::new(AtomicBool::new(false));
        let stop_b_flag = stop_b.clone();
        let submit_b = Arc::new(AtomicUsize::new(0));
        let submit_b_s = submit_b.clone();
        let find_b = Arc::new(AtomicUsize::new(0));
        let find_b_s = find_b.clone();
        let stored_review = Arc::new(std::sync::Mutex::new(None::<Review>));
        let stored_review_s = stored_review.clone();
        let sid_b_s = session_b.clone();
        let server_b = thread::spawn(move || {
            for stream in listener_b.incoming() {
                if stop_b_flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else { break };
                let mut reader = BufReader::new(match stream.try_clone() {
                    Ok(clone) => clone,
                    Err(_) => continue,
                });
                let Ok(Some(env)) = crate::client::receive::<Envelope>(&mut reader) else {
                    continue;
                };
                match env.request {
                    Request::SubmitReview { item } => {
                        submit_b_s.fetch_add(1, Ordering::SeqCst);
                        *stored_review_s.lock().unwrap() = Some(Review {
                            id: "rev-found-before-expiry".into(),
                            actor: env.actor,
                            item,
                            decision: Some(Decision::Run),
                            runs: vec!["run-recovered-once".into()],
                            cells: vec![("c-recovered".into(), 1)],
                        });
                        // Lose initial response!
                        drop(stream);
                    }
                    Request::FindReview { .. } => {
                        find_b_s.fetch_add(1, Ordering::SeqCst);
                        let rev = stored_review_s.lock().unwrap().clone().unwrap();
                        let _ = crate::client::send(&mut stream, &Reply::Review(rev));
                    }
                    Request::Subscribe { .. } => {
                        let frame = StreamFrame::Projection(Box::new(Projection {
                            cursor: Cursor {
                                session: sid_b_s.clone(),
                                sequence: 1,
                            },
                            state: SessionState {
                                path: None,
                                lifetime: Lifetime::Headless,
                                python: PathBuf::from("/usr/bin/python3"),
                                revision: 1,
                                saved_revision: 1,
                                active: None,
                                pending: vec![],
                                pause: None,
                                drafts: vec![],
                                editor_count: 0,
                                recovery_available: false,
                                recovered_drafts: vec![],
                                unknown_runs: vec![],
                                stdin_prompt: None,
                                kernel_pid: None,
                                kernel_rss_bytes: None,
                                python_version: None,
                                vars_generation: 0,
                                backend: crate::colab::KernelBackend::Local,
                                drive: None,
                                draft_generation: 0,
                                kernel_generation: 0,
                                drive_sync_in_flight: false,
                                drive_sync_operation_id: None,
                                last_drive_pull_outcome: None,
                            },
                            cells: vec![],
                            runs: vec![RunState {
                                id: "run-recovered-once".into(),
                                cell: Some("c-recovered".into()),
                                revision: Some(1),
                                source: "x = 7".into(),
                                actor: Actor {
                                    id: env.actor.clone(),
                                    kind: ActorKind::Cli,
                                },
                                started: true,
                                outcome: Some(Outcome::Succeeded),
                                outputs: OutputRange {
                                    owner: OutputOwner::Run {
                                        id: "run-recovered-once".into(),
                                    },
                                    count: 0,
                                },
                                duration_ms: Some(1),
                                kernel_generation: None,
                            }],
                        }));
                        let _ = crate::client::send(&mut stream, &frame);
                    }
                    Request::RunDetails { id } => {
                        let _ = crate::client::send(
                            &mut stream,
                            &Reply::RunDetails {
                                run: RunState {
                                    id: id.clone(),
                                    cell: Some("c-recovered".into()),
                                    revision: Some(1),
                                    source: "x = 7".into(),
                                    actor: Actor {
                                        id: env.actor,
                                        kind: ActorKind::Cli,
                                    },
                                    started: true,
                                    outcome: Some(Outcome::Succeeded),
                                    outputs: OutputRange {
                                        owner: OutputOwner::Run { id },
                                        count: 0,
                                    },
                                    duration_ms: Some(1),
                                    kernel_generation: None,
                                },
                                pause: None,
                                outputs: vec![],
                                interactive_chart: None,
                            },
                        );
                    }
                    _ => {
                        let _ = crate::client::send(&mut stream, &Reply::Ok);
                    }
                }
            }
        });

        let dir_b = tempfile::tempdir()?;
        let (scope_b, _owner_b) = make_scope(dir_b.path(), &session_b)?;
        let ok_b = call(
            &json!({
                "name": "propose_cells",
                "arguments": {
                    "request_id": "req-lost-alive",
                    "run": true,
                    "cells": [{"source": "x = 7"}]
                }
            }),
            &scope_b,
        )?;
        assert_eq!(ok_b["results"][0]["run"], "run-recovered-once");
        assert_eq!(submit_b.load(Ordering::SeqCst), 1);
        assert_eq!(find_b.load(Ordering::SeqCst), 1);

        stop_b.store(true, Ordering::SeqCst);
        let _ = std::os::unix::net::UnixStream::connect(&socket_b);
        let _ = server_b.join();
        let _ = std::fs::remove_file(&socket_b);
        Ok(())
    }

    #[test]
    fn guided_call_explore_cells_recovery_respects_existing_review_decision() -> Result<()> {
        use crate::protocol::{
            Actor, ActorKind, Cursor, Lifetime, OutputOwner, OutputRange, Projection, SessionState,
            StreamFrame,
        };
        use std::os::unix::fs::OpenOptionsExt as _;

        let root = crate::client::root()?;
        let make_explore_scope =
            |dir: &Path, session_id: &str| -> Result<(PathBuf, std::fs::File)> {
                let scope_file = dir.join("scope");
                let turn_id = Uuid::new_v4().to_string();
                let lock_path = scope_file.with_added_extension(format!("{turn_id}.lock"));
                let owner = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&lock_path)?;
                owner.try_lock()?;
                crate::write_atomic(
                    &scope_file,
                    &serde_json::to_vec(&json!({
                        "actor": "agent:explore-recover",
                        "turn_id": turn_id,
                        "notebook": dir.join("book.tb"),
                        "policy": {"mode": "explore", "explore_turbo": false, "live_turbo": false},
                        "session": session_id
                    }))?,
                )?;
                Ok((scope_file, owner))
            };

        let run_case = |decision: Option<Decision>,
                        runs: Vec<String>,
                        cells: Vec<(String, u64)>|
         -> Result<Result<Value>> {
            let session_id = Uuid::new_v4().simple().to_string();
            let socket = crate::client::session_socket(&root, &session_id);
            let listener = UnixListener::bind(&socket)?;
            let stop = Arc::new(AtomicBool::new(false));
            let stop_flag = stop.clone();
            let stored = Arc::new(std::sync::Mutex::new(None::<Review>));
            let stored_s = stored.clone();
            let sid_s = session_id.clone();
            let server = thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop_flag.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(mut stream) = stream else { break };
                    let mut reader = BufReader::new(match stream.try_clone() {
                        Ok(clone) => clone,
                        Err(_) => continue,
                    });
                    let Ok(Some(env)) = crate::client::receive::<Envelope>(&mut reader) else {
                        continue;
                    };
                    match env.request {
                        Request::SubmitReview { item } => {
                            *stored_s.lock().unwrap() = Some(Review {
                                id: "rev-explore-cells".into(),
                                actor: env.actor,
                                item,
                                decision,
                                runs: runs.clone(),
                                cells: cells.clone(),
                            });
                            // Drop initial reply so client recovers via Request::FindReview.
                            drop(stream);
                        }
                        Request::FindReview { .. } => {
                            let rev = stored_s.lock().unwrap().clone().unwrap();
                            let _ = crate::client::send(&mut stream, &Reply::Review(rev));
                        }
                        Request::Subscribe { .. } => {
                            let frame = StreamFrame::Projection(Box::new(Projection {
                                cursor: Cursor {
                                    session: sid_s.clone(),
                                    sequence: 1,
                                },
                                state: SessionState {
                                    path: None,
                                    lifetime: Lifetime::Headless,
                                    python: PathBuf::from("/usr/bin/python3"),
                                    revision: 1,
                                    saved_revision: 1,
                                    active: None,
                                    pending: vec![],
                                    pause: None,
                                    drafts: vec![],
                                    editor_count: 0,
                                    recovery_available: false,
                                    recovered_drafts: vec![],
                                    unknown_runs: vec![],
                                    stdin_prompt: None,
                                    kernel_pid: None,
                                    kernel_rss_bytes: None,
                                    python_version: None,
                                    vars_generation: 0,
                                    backend: crate::colab::KernelBackend::Local,
                                    drive: None,
                                    draft_generation: 0,
                                    kernel_generation: 0,
                                    drive_sync_in_flight: false,
                                    drive_sync_operation_id: None,
                                    last_drive_pull_outcome: None,
                                },
                                cells: vec![],
                                runs: runs
                                    .iter()
                                    .map(|run_id| RunState {
                                        id: run_id.clone(),
                                        cell: Some("c-exp-1".into()),
                                        revision: Some(1),
                                        source: "x = 1".into(),
                                        actor: Actor {
                                            id: env.actor.clone(),
                                            kind: ActorKind::Cli,
                                        },
                                        started: true,
                                        outcome: Some(Outcome::Succeeded),
                                        outputs: OutputRange {
                                            owner: OutputOwner::Run { id: run_id.clone() },
                                            count: 0,
                                        },
                                        duration_ms: Some(1),
                                        kernel_generation: None,
                                    })
                                    .collect(),
                            }));
                            let _ = crate::client::send(&mut stream, &frame);
                        }
                        Request::RunDetails { id } => {
                            let _ = crate::client::send(
                                &mut stream,
                                &Reply::RunDetails {
                                    run: RunState {
                                        id: id.clone(),
                                        cell: Some("c-exp-1".into()),
                                        revision: Some(1),
                                        source: "x = 1".into(),
                                        actor: Actor {
                                            id: env.actor,
                                            kind: ActorKind::Cli,
                                        },
                                        started: true,
                                        outcome: Some(Outcome::Succeeded),
                                        outputs: OutputRange {
                                            owner: OutputOwner::Run { id },
                                            count: 0,
                                        },
                                        duration_ms: Some(1),
                                        kernel_generation: None,
                                    },
                                    pause: None,
                                    outputs: vec![],
                                    interactive_chart: None,
                                },
                            );
                        }
                        _ => {
                            let _ = crate::client::send(&mut stream, &Reply::Ok);
                        }
                    }
                }
            });

            let dir = tempfile::tempdir()?;
            let (scope_file, _owner) = make_explore_scope(dir.path(), &session_id)?;
            let outcome = call(
                &json!({
                    "name": "propose_cells",
                    "arguments": {
                        "request_id": format!("req-exp-{decision:?}"),
                        "run": false,
                        "cells": [{"source": "x = 1"}]
                    }
                }),
                &scope_file,
            );

            stop.store(true, Ordering::SeqCst);
            let _ = std::os::unix::net::UnixStream::connect(&socket);
            let _ = server.join();
            let _ = std::fs::remove_file(&socket);
            Ok(outcome)
        };

        // (a) Decision::Reject -> returns UserRejected (NOT awaiting_user!).
        let rejected = run_case(Some(Decision::Reject), vec![], vec![])?.unwrap_err();
        assert!(
            rejected.is::<UserRejected>(),
            "rejected Explore cell proposal must return UserRejected, got: {rejected:#}"
        );

        // (b1) Decision::Add -> returns committed approval & cells (NOT awaiting_user!).
        let added = run_case(Some(Decision::Add), vec![], vec![("c-exp-1".into(), 2)])??;
        assert_eq!(added["decision"], "add");
        assert_eq!(added["cells"], json!([["c-exp-1", 2]]));
        assert_eq!(added["results"], json!([]));
        assert!(added.get("status").is_none());

        // (b2) Decision::Run -> returns committed approval, cells, and run results (NOT awaiting_user!).
        let ran = run_case(
            Some(Decision::Run),
            vec!["run-exp-1".into()],
            vec![("c-exp-1".into(), 2)],
        )??;
        assert_eq!(ran["decision"], "run");
        assert_eq!(ran["cells"], json!([["c-exp-1", 2]]));
        assert_eq!(ran["results"][0]["run"], "run-exp-1");
        assert!(ran.get("status").is_none());

        // (c) decision: None -> returns awaiting_user.
        let pending = run_case(None, vec![], vec![])??;
        assert_eq!(pending["status"], "awaiting_user");
        assert_eq!(pending["proposal"], "rev-explore-cells");
        Ok(())
    }
}
