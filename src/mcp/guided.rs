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

fn inspect(client: &Client, action: ExploreOp) -> Result<Value> {
    let reply = client.call(Request::Explore { action })?;
    let checked = match reply.checked() {
        Ok(checked) => checked,
        Err(error) if error.is::<SessionRefusal>() => return Err(RecoverableError(error).into()),
        Err(error) => return Err(error),
    };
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
            .call(Request::ReviewStatus {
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
    if policy.mode == Mode::Explore && matches!(review.item.action, Action::Cells { .. }) {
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
    let (action, request_id) = match tool {
        ManagedTool::ListBranches {} | ManagedTool::ListCheckpoints {} => {
            let checkpoints = matches!(tool, ManagedTool::ListCheckpoints {});
            let action = if checkpoints {
                BranchRequest::ListCheckpoints
            } else {
                BranchRequest::ListBranches
            };
            let reply = client.call(Request::Branch { action })?;
            let checked = match reply.checked() {
                Ok(checked) => checked,
                Err(error) if error.is::<SessionRefusal>() => {
                    return Err(RecoverableError(error).into());
                }
                Err(error) => return Err(error),
            };
            let Reply::Branch(state) = checked else {
                bail!("Expected notebook branch metadata")
            };
            return Ok(branch_metadata(&state, checkpoints));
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
        ManagedTool::InspectRuntime {} => return inspect(&client, ExploreOp::InspectRuntime),
        ManagedTool::Schema { connection } => {
            let reply = client.call(Request::IntrospectSchema {
                connection,
                refresh: false,
            })?;
            let checked = match reply.checked() {
                Ok(checked) => checked,
                Err(error) if error.is::<SessionRefusal>() => {
                    return Err(RecoverableError(error).into());
                }
                Err(error) => return Err(error),
            };
            return result_for(checked);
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
            return inspect(
                &client,
                ExploreOp::CreateExploration {
                    id: Uuid::new_v4().to_string(),
                    sandbox: false,
                },
            );
        }
        ManagedTool::CloseExploration { exploration } => {
            return inspect(&client, ExploreOp::CloseExploration { id: exploration });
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
    let initial = match client.call(Request::SubmitReview { item: item.clone() }) {
        Ok(reply) => match reply.checked() {
            Ok(Reply::Review(review)) => {
                complete_review(&client, scope_file, &scope, &turn, &session, policy, review)
            }
            Ok(_) => Err(anyhow::anyhow!("Expected notebook review")),
            // Explicit server refusal on initial SubmitReview proves nothing was applied.
            Err(error) if error.is::<SessionRefusal>() => {
                return Err(RecoverableError(error).into());
            }
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    };
    let first_error = match initial {
        Ok(value) => return Ok(value),
        Err(error) if error.is::<UserRejected>() => return Err(error),
        Err(error) => error,
    };
    // Re-check with the exact same idempotency request_id instead of letting the
    // caller treat an uncertain post-submit/result-retrieval failure as recoverable.
    if Scope::read(scope_file).is_err() {
        return Err(UncertainOutcome(first_error).into());
    }
    let recheck = (|| -> Result<Value> {
        let retry_client = Client::connect(None, Some(&session))?.named(scope.actor.clone());
        let Reply::Review(review) = retry_client
            .call(Request::SubmitReview { item })?
            .checked()?
        else {
            bail!("Expected notebook review")
        };
        complete_review(
            &retry_client,
            scope_file,
            &scope,
            &turn,
            &session,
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
}
