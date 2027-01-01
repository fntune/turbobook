//! Opt-in acceptance test. Uses the configured local ACP executable and a disposable notebook.
use super::*;
use crate::{
    client::Client,
    protocol::{Lifetime, Reply, Request},
};
use std::fs;

struct NotebookSession(Client);

impl Drop for NotebookSession {
    fn drop(&mut self) {
        let _ = self.0.call(Request::Stop { force: true });
    }
}

fn complete(turn: RunningTurn) -> Result<Vec<NotebookLink>> {
    let mut links = Vec::new();
    loop {
        match turn.events.recv_blocking()? {
            TurnEvent::Link(link) => links.push(link),
            TurnEvent::Permission { request_id, .. } => {
                // Acceptance must use only notebook tools available to an already signed-in adapter.
                turn.answer(&request_id, None)?;
            }
            TurnEvent::Finished(status) | TurnEvent::FinishedUnsaved { status, .. } => {
                ensure!(
                    status == TurnStatus::Complete,
                    "Adapter returned {status:?}"
                );
                return Ok(links);
            }
            _ => {}
        }
    }
}

#[test]
#[ignore = "requires a signed-in ACP adapter and the built notebook helper"]
fn real_adapter_restores_thread_edits_cell_and_returns_run_output() -> Result<()> {
    let root = tempfile::tempdir()?;
    let project = root.path().join("project");
    fs::create_dir(&project)?;
    let project = project.canonicalize()?;
    let book = project.join("test.tb");
    fs::write(&book, br#"{"version":1,"metadata":{},"cells":[{"id":"sum","type":"code","source":"1 + 1","outputs":[],"meta":{}}]}"#)?;
    let helper = PathBuf::from(std::env::var("TURBOBOOK_TEST_HELPER")?).canonicalize()?;
    let agent = AdapterConfig {
        cli: None,
        executable: PathBuf::from(std::env::var("TURBOBOOK_TEST_ACP")?),
        arguments: match std::env::var("TURBOBOOK_TEST_ACP_ARGS") {
            Ok(args) => serde_json::from_str(&args)?,
            Err(std::env::VarError::NotPresent) => Vec::new(),
            Err(e) => return Err(e.into()),
        },
    };
    let session = NotebookSession(Client::open_with_executable(
        Some(&book),
        Lifetime::Headless,
        None,
        &helper,
    )?);
    let store = ThreadStore::at(&project, &root.path().join("private"))?;
    let id = store.create("Acceptance", agent.clone())?.id;
    let notebook = TurnContext {
        notebook: Some(book),
        ..Default::default()
    };
    let runtime = || AgentRuntime::new(store.clone(), helper.clone());
    let word = Uuid::new_v4().to_string();
    complete(runtime().start(
        Uuid::new_v4(),
        agent.clone(),
        Some(id.clone()),
        format!("Remember this test word {word}. Reply READY only. Do not use tools."),
        notebook.clone(),
        false,
    )?)?;
    let inline = TurnContext {
        cell: Some("sum".into()),
        revision: Some(1),
        session: Some(session.0.id().into()),
        attachments: vec![Attachment {
            uri: "turbobook://cells/sum".into(),
            title: "Selected source".into(),
            text: "1 + 1".into(),
            session: Some(session.0.id().into()),
        }],
        ..notebook.clone()
    };
    let edit = runtime().start(Uuid::new_v4(),agent.clone(),None, "Use turbobook edit_cell to replace the selected cell with exactly 40 + 2. Use request ID 'replace'. Do not run it.".into(),inline,false)?;
    let edit_actor = actor(&agent, &edit.id);
    let edits = complete(edit)?;
    let edit = edits
        .iter()
        .find_map(|link| link.edit.as_ref())
        .context("missing edit receipt")?;
    let Reply::Edit(detail) = session
        .0
        .call(Request::GetEdit { id: edit.clone() })?
        .checked()?
    else {
        anyhow::bail!("missing edit")
    };
    ensure!(
        detail.after.as_deref() == Some("40 + 2") && detail.change.actor.id == edit_actor,
        "incorrect edit source or author"
    );
    let run = runtime().start(Uuid::new_v4(),agent,Some(id.clone()), "Use turbobook run_cell to run cell sum at revision 2 with request ID 'execute'. Use get_run to read its output. Reply with the test word from earlier and the run output.".into(),notebook,false)?;
    let runs = complete(run)?;
    let run = runs
        .iter()
        .find_map(|link| link.run.as_ref())
        .context("missing run receipt")?;
    let Reply::Run(run) = session
        .0
        .call(Request::GetRun { id: run.clone() })?
        .checked()?
    else {
        anyhow::bail!("missing run")
    };
    ensure!(
        run.revision == Some(2)
            && run
                .outputs
                .iter()
                .any(|out| out.text.as_deref() == Some("42")),
        "missing expected output"
    );
    let turns = store.read_latest(&id)?.turns;
    ensure!(
        turns.len() == 2
            && turns[0].session == turns[1].session
            && turns[1].response.contains(&word),
        "failed to restore the original conversation"
    );
    ensure!(
        turns[1].actor == run.actor,
        "run author differs from the sending turn"
    );
    Ok(())
}
