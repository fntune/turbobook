//! Send synthetic loss data to a signed-in Codex and leave one branch cell for review.
//! Set TURBOBOOK_TEST_PARENT_SESSION and TURBOBOOK_TEST_BRANCH_SESSION to live session IDs.
//! Set TURBOBOOK_TEST_PROJECT to the app's project folder. Use its state and runtime directories.
//! Optionally set TURBOBOOK_TEST_HELPER to the absolute path of the installed Turbobook CLI.
//! Both sessions must contain the same 12-epoch history. Keep its Python preview under 512 bytes.
//! Run with cargo test --locked --test codex_branch_review -- --ignored --nocapture.
//! The timestamps measure when the client receives text. Screen updates need a separate trace.
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{env, path::PathBuf, time::Instant};
use turbobook::{
    agent_runtime::{
        AgentRuntime, AgentThread, Attachment, CliAgent, ConversationFork, ThreadStore,
        TurnContext, TurnEvent, TurnStatus,
    },
    branches::BranchRequest,
    client::Client,
    guided::{Action, ExploreOp, Mode, Policy, Review},
    protocol::{CellKind, Reply, Request, Snapshot},
};
use uuid::Uuid;

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct History {
    loss: [f64; 12],
    val_loss: [f64; 12],
}

fn history(client: &Client) -> Result<History> {
    let Reply::Exploration(data) = client
        .call(Request::Explore {
            action: ExploreOp::InspectVariable {
                name: "history".into(),
            },
        })?
        .checked()?
    else {
        bail!("Expected a history preview")
    };
    let preview = data["variable"]["preview"]
        .as_str()
        .context("Missing history preview")?;
    // Python prints the two dictionary keys with single quotes. Both values must be numeric arrays.
    serde_json::from_str(&preview.replace("'", "\"")).context(
        "Expected loss and val_loss with 12 numbers each. Check the 512-byte preview limit.",
    )
}

fn reviews(client: &Client) -> Result<Vec<Review>> {
    let Reply::Reviews(pending) = client.call(Request::PendingReviews)?.checked()? else {
        bail!("Expected pending reviews")
    };
    Ok(pending)
}

fn snapshot(client: &Client) -> Result<Snapshot> {
    let Reply::Snapshot(snapshot) = client.call(Request::Snapshot)?.checked()? else {
        bail!("Expected a notebook snapshot")
    };
    ensure!(
        snapshot.active.is_none() && snapshot.pending.is_empty(),
        "Wait for the notebook to be idle"
    );
    Ok(snapshot)
}

fn send(
    runtime: &AgentRuntime,
    thread: &AgentThread,
    snapshot: &Snapshot,
    mode: Mode,
    prompt: String,
    attachments: Vec<Attachment>,
) -> Result<String> {
    let id = Uuid::new_v4();
    let started = Instant::now();
    let record = |event: &str, bytes: usize| {
        eprintln!(
            "thread={} turn={id} mode={mode:?} event={event} unix_us={} elapsed_us={} bytes={bytes}",
            thread.id,
            chrono::Utc::now().timestamp_micros(),
            started.elapsed().as_micros(),
        );
    };
    record("start", 0);
    let turn = runtime.start(
        id,
        thread.agent.clone(),
        Some(thread.id.clone()),
        prompt,
        TurnContext {
            notebook: snapshot.path.clone(),
            session: Some(snapshot.id.clone()),
            policy: Some(Policy {
                mode,
                ..Policy::default()
            }),
            attachments,
            ..TurnContext::default()
        },
        false,
    )?;
    let mut answer = String::new();
    let mut first_text = None;
    let mut last_text = None;
    let mut chunks = 0;
    loop {
        match turn.events.recv_blocking()? {
            TurnEvent::Text(text) => {
                let now = Instant::now();
                first_text.get_or_insert(now);
                last_text = Some(now);
                chunks += 1;
                record("text", text.len());
                answer.push_str(&text);
            }
            TurnEvent::Activity(name) => {
                eprintln!("turn={id} activity={name}");
                if !matches!(
                    name.split_once(" · ").map_or(name.as_str(), |(op, _)| op),
                    "inspect_runtime" | "propose_cells"
                ) {
                    turn.cancel()?;
                    bail!("Unexpected operation {name}. Requested cancellation.")
                }
            }
            TurnEvent::Permission { request_id, .. } => turn.answer(&request_id, None)?,
            TurnEvent::Finished(status) => {
                record("finish", answer.len());
                ensure!(
                    status == TurnStatus::Complete,
                    "Unexpected status {status:?}"
                );
                let (Some(first), Some(last)) = (first_text, last_text) else {
                    bail!("Missing text events")
                };
                eprintln!(
                    "thread={} turn={id} chunks={chunks} stream_us={} answer={answer}",
                    thread.id,
                    (last - first).as_micros()
                );
                return Ok(answer);
            }
            _ => {}
        }
    }
}

#[test]
#[ignore = "sends synthetic training data to signed-in Codex and saves two conversations"]
fn review_training_on_an_existing_branch() -> Result<()> {
    let project = PathBuf::from(env::var("TURBOBOOK_TEST_PROJECT")?).canonicalize()?;
    let helper = env::var_os("TURBOBOOK_TEST_HELPER").map_or_else(
        || PathBuf::from(env!("CARGO_BIN_EXE_turbobook")),
        PathBuf::from,
    );
    let parent = Client::connect(None, Some(&env::var("TURBOBOOK_TEST_PARENT_SESSION")?))?;
    let branch = Client::connect(None, Some(&env::var("TURBOBOOK_TEST_BRANCH_SESSION")?))?;
    let original = snapshot(&parent)?;
    let child = snapshot(&branch)?;
    ensure!(
        original
            .path
            .as_ref()
            .is_some_and(|p| p.starts_with(&project)),
        "Select the parent notebook project"
    );
    let Reply::Branch(state) = branch
        .call(Request::Branch {
            action: BranchRequest::ListBranches,
        })?
        .checked()?
    else {
        bail!("Expected notebook branches")
    };
    let root = state
        .branches
        .iter()
        .find(|b| b.parent.is_none() && b.session.as_deref() == Some(parent.id()))
        .context("Wrong parent session")?;
    ensure!(
        state
            .branches
            .iter()
            .any(|b| b.id == state.current && b.parent.as_ref() == Some(&root.id) && b.available),
        "Select a direct, available branch"
    );
    ensure!(
        reviews(&branch)?.is_empty(),
        "Review the existing branch proposals first"
    );
    let data = history(&branch)?;
    ensure!(
        history(&parent)? == data,
        "The restored branch history differs from the parent"
    );
    let (index, loss) = data
        .val_loss
        .iter()
        .enumerate()
        .min_by(|a, b| a.1.total_cmp(b.1))
        .unwrap();
    let epoch = index + 1;
    let trial = format!("Trial{}", &Uuid::new_v4().simple().to_string()[..8]);
    eprintln!(
        "project={} helper={} branch={} expected_epoch={epoch} val_loss={loss}",
        project.display(),
        helper.display(),
        state.current
    );

    let agent = CliAgent::Codex
        .detect()
        .context("Install Codex and sign in")?;
    let store = ThreadStore::open_hosted(&project, &helper)?;
    let runtime = AgentRuntime::new(store.clone(), helper);
    let source = store.create(&format!("Training · {trial}"), agent.clone())?;
    let answer = send(
        &runtime,
        &source,
        &original,
        Mode::Ask,
        format!(
            "Assess {trial}. Which checkpoint has the lowest validation loss? Count from epoch 1. Start with '{trial} epoch N val_loss V' using the epoch number and exact minimum. Explain the trend in two sentences."
        ),
        vec![Attachment {
            title: "Synthetic training history".into(),
            uri: "turbobook://training/history".into(),
            session: Some(parent.id().into()),
            text: format!(
                "history = {{'loss': {:?}, 'val_loss': {:?}}}",
                data.loss, data.val_loss
            ),
        }],
    )?;
    let words: Vec<_> = answer
        .split_whitespace()
        .map(|word| word.trim_matches(|c: char| !c.is_ascii_alphanumeric()))
        .collect();
    let epoch_text = epoch.to_string();
    ensure!(
        answer.contains(&trial)
            && words
                .windows(2)
                .any(|pair| pair[0].eq_ignore_ascii_case("epoch") && pair[1] == epoch_text)
            && words.iter().any(|s| s.parse::<f64>() == Ok(*loss)),
        "Expected {trial}, epoch {epoch}, val_loss {loss}"
    );
    let source = store.read_latest(&source.id)?;
    let first = source.turns.last().context("Missing training answer")?;
    ensure!(
        first.response == answer,
        "The saved answer differs from the received text"
    );
    let fork = store.fork(ConversationFork {
        thread: source.id.clone(),
        through_turn: first.id.clone(),
        branch: state.current.clone(),
        agent,
        confirm_provider_change: false,
    })?;
    let answer = send(
        &runtime,
        &fork,
        &child,
        Mode::Explore,
        "Use the previous assessment. Call only propose_cells, once. \
         Propose one new Python cell to plot history['loss'] and history['val_loss'] \
         against epochs from 1 and mark the minimum validation loss. Use run=false. \
         No experiments, inspections or execution. In your summary repeat the earlier \
         trial label and explain the chart in two sentences."
            .into(),
        vec![],
    )?;
    let fork = store.read_latest(&fork.id)?;
    let last = fork.turns.last().context("Missing branch answer")?;
    ensure!(
        fork.session.is_some()
            && source.session != fork.session
            && fork.notebook_branch() == Some(state.current.as_str())
            && last.response == answer
            && answer.contains(&trial),
        "Expected a separate branch reply with the original trial label"
    );
    let pending = reviews(&branch)?;
    let [review] = pending.as_slice() else {
        bail!("Expected one pending review")
    };
    ensure!(
        review.item.turn == last.id
            && review.actor == last.actor
            && review.decision.is_none()
            && review.runs.is_empty()
            && review.cells.is_empty(),
        "Expected an unapplied proposal from this turn"
    );
    let Action::Cells { cells, run: false } = &review.item.action else {
        bail!("Expected a cell proposal without execution")
    };
    let [cell] = cells.as_slice() else {
        bail!("Expected one proposed cell")
    };
    ensure!(
        cell.kind == CellKind::Code
            && cell.cell.is_none()
            && cell.revision.is_none()
            && cell.source.contains("history")
            && cell.source.contains("val_loss"),
        "Expected a new Python cell using history"
    );
    for (client, before) in [(&parent, original), (&branch, child)] {
        let after = snapshot(client)?;
        ensure!(
            after.cells == before.cells
                && after.revision == before.revision
                && after.vars_generation == before.vars_generation,
            "The notebook or runtime changed in session {}",
            client.id()
        );
    }
    eprintln!(
        "review={} pending on {}. Both notebooks are unchanged. Proposed source:\n{}",
        review.id,
        branch.id(),
        cell.source
    );
    Ok(())
}
