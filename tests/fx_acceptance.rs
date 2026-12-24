//! Opt-in tests with signed-in notebook agents and the local Turbobook sandbox image.
use anyhow::{Context, Result, ensure};
use std::{fs, path::PathBuf};
use turbobook::{
    agent_runtime::{
        AdapterConfig, AgentRuntime, CliAgent, ThreadStore, TurnContext, TurnEvent, TurnStatus,
    },
    client::{Client, wait_for_run},
    colab::KernelTarget,
    guided::{Action, Decision, Mode, Policy, fx},
    protocol::{Lifetime, Outcome, Reply, Request},
};
use uuid::Uuid;

struct Stop(Client);
impl Drop for Stop {
    fn drop(&mut self) {
        let _ = self.0.call(Request::Stop { force: true });
    }
}

#[test]
#[ignore = "uses the signed-in fx model with synthetic data and a Docker sandbox"]
fn checkpoint_in_an_isolated_kernel() -> Result<()> {
    let fx_path = fx::detect().context("install fx")?;
    eprintln!("{}", fx::test(&fx_path)?);
    checkpoint(fx::adapter(fx_path))
}

#[test]
#[ignore = "uses a signed-in agent and a Docker sandbox"]
fn cli_checkpoint() -> Result<()> {
    let name = std::env::var("TURBOBOOK_TEST_CLI")?;
    let agent = CliAgent::ALL
        .into_iter()
        .find(|cli| cli.program() == name)
        .context("Set TURBOBOOK_TEST_CLI to codex, claude or grok")?
        .detect()
        .context("install the selected CLI")?;
    checkpoint(agent)
}

fn checkpoint(agent: AdapterConfig) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let project = temp.path().canonicalize()?;
    let path = project.join("training.tb");
    let helper = PathBuf::from(env!("CARGO_BIN_EXE_turbobook"));
    fs::write(&path, br#"{"version":1,"cells":[{"id":"training","source":"history = {'loss':[0.82,0.61,0.46,0.36,0.29,0.23,0.19,0.16,0.13,0.11], 'val_loss':[0.87,0.69,0.54,0.43,0.38,0.34,0.36,0.41,0.47,0.58]}"}]}"#)?;
    let session = Stop(Client::open_with_executable(
        Some(&path),
        Lifetime::Headless,
        None,
        &helper,
    )?);
    let client = &session.0;
    client
        .call(Request::SwitchBackend {
            target: KernelTarget::Sandbox,
        })?
        .checked()?;
    let Reply::Run(run) = client
        .call(Request::Run {
            cell: "training".into(),
            revision: 1,
            request_id: "setup".into(),
        })?
        .checked()?
    else {
        unreachable!()
    };
    ensure!(
        wait_for_run(client, &run.id)?.0.outcome == Some(Outcome::Succeeded),
        "setup failed"
    );
    let store = ThreadStore::open_hosted(&project, &helper)?;
    let context = TurnContext {
        policy: Some(Policy {
            mode: Mode::Explore,
            explore_turbo: true,
            live_turbo: false,
        }),
        notebook: Some(path.clone()),
        session: Some(client.id().into()),
        cell: Some("training".into()),
        revision: Some(1),
        attachments: vec![],
    };
    let task=AgentRuntime::new(store.clone(),helper.clone()).start(Uuid::new_v4(),agent.clone(),None,
        "Which checkpoint should I keep? Inspect the runtime. Import history into a new exploration and calculate the best epoch using 1-based indexing. Run a matplotlib plot with plt.show() comparing loss and val_loss. Propose one code cell to reproduce the chart from history without retraining. State the epoch and minimum validation loss briefly.".into(),context.clone(),false)?;
    let id = task.id.clone();
    let mut response = String::new();
    let mut runs = Vec::new();
    loop {
        let event = task.events.recv_blocking()?;
        match event {
            TurnEvent::Activity(s) => eprintln!("{s}"),
            TurnEvent::Text(s) => response.push_str(&s),
            TurnEvent::Link(link) => runs.extend(link.run),
            TurnEvent::Permission {
                request_id, title, ..
            } => {
                eprintln!("Blocked additional tool {title}");
                task.answer(&request_id, None)?;
            }
            TurnEvent::Finished(status) => {
                eprintln!("{status:?} {response}");
                ensure!(status == TurnStatus::Complete, "failed");
                break;
            }
            _ => {}
        }
    }
    ensure!(
        response.contains("0.34") && response.contains('6'),
        "wrong answer"
    );
    let Reply::Snapshot(snap) = client.call(Request::Snapshot)?.checked()? else {
        unreachable!()
    };
    ensure!(snap.cells.len() == 1, "Explore changed live cells");
    let mut chart = false;
    for run in runs {
        let Reply::Run(receipt) = client.call(Request::GetRun { id: run })?.checked()? else {
            unreachable!()
        };
        ensure!(receipt.cell.is_none(), "unexpected live run");
        chart |= receipt
            .outputs
            .iter()
            .any(|o| o.data.contains_key("image/png"));
    }
    ensure!(chart, "No experiment chart");
    let Reply::Reviews(pending) = client.call(Request::PendingReviews)?.checked()? else {
        unreachable!()
    };
    let proposal = pending.first().context("Missing proposed cell")?;
    ensure!(
        matches!(&proposal.item.action,Action::Cells{cells,..} if cells.len()==1 && cells[0].source.contains("history")),
        "Expected a history chart"
    );
    let Reply::Review(applied) = client
        .call(Request::ResolveReview {
            id: proposal.id.clone(),
            decision: Decision::Run,
        })?
        .checked()?
    else {
        unreachable!()
    };
    let plotted = wait_for_run(client, &applied.runs[0])?.0;
    ensure!(
        plotted.outcome == Some(Outcome::Succeeded)
            && plotted
                .outputs
                .iter()
                .any(|o| o.data.contains_key("image/png")),
        "Proposed cell could not reproduce chart"
    );
    let next = AgentRuntime::new(store.clone(), helper).start(
        Uuid::new_v4(),
        agent,
        Some(id.clone()),
        "Repeat only the minimum validation loss you found earlier.".into(),
        TurnContext {
            policy: Some(Policy::default()),
            ..context
        },
        false,
    )?;
    let mut followup = String::new();
    loop {
        match next.events.recv_blocking()? {
            TurnEvent::Text(text) => followup.push_str(&text),
            TurnEvent::Finished(status) => {
                ensure!(status == TurnStatus::Complete, "resume failed");
                break;
            }
            TurnEvent::Permission { request_id, .. } => next.answer(&request_id, None)?,
            _ => {}
        }
    }
    ensure!(
        followup.contains("0.34") && store.read_saved(&id)?.turns.len() == 2,
        "missing reply on resume"
    );
    Ok(())
}
