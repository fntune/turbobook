use anyhow::{Result, bail, ensure};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};
use turbobook::{
    agent_runtime::{
        AdapterConfig, AgentRuntime, CliAgent, ProviderPhase, RunningTurn, ThreadStore,
        TurnContext, TurnEvent, TurnStatus,
    },
    client::Client,
    guided::{Action, Mode, Policy},
    protocol::{Lifetime, Reply, Request},
};
use uuid::Uuid;

struct Stop(Client);

impl Drop for Stop {
    fn drop(&mut self) {
        let _ = self.0.call(Request::Stop { force: true });
    }
}

#[test]
fn codex_streams_ask_and_the_explore_summary() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let project = temp.path().canonicalize()?;
    let notebook = project.join("book.tb");
    fs::write(
        &notebook,
        r#"{"version":1,"cells":[{"id":"origin","source":"x = 1"}]}"#,
    )?;
    let exe = project.join("codex");
    fs::write(
        &exe,
        include_str!("../src/agent_runtime/cli/codex_fixture.py"),
    )?;
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700))?;
    let adapter = AdapterConfig {
        cli: Some(CliAgent::Codex),
        executable: exe.clone(),
        arguments: Vec::new(),
    };
    let helper = PathBuf::from(env!("CARGO_BIN_EXE_turbobook"));
    let stop = Stop(Client::open_with_executable(
        Some(&notebook),
        Lifetime::Headless,
        None,
        &helper,
    )?);
    let client = &stop.0;
    let store = ThreadStore::at(&project, &project.join("state"))?;
    let runtime = AgentRuntime::new(store.clone(), helper);

    for (mode, first, complete) in [
        (Mode::Ask, "Epoch ", "Epoch 6"),
        (Mode::Explore, "Proposed ", "Proposed one cell."),
    ] {
        let turn = runtime.start(
            Uuid::new_v4(),
            adapter.clone(),
            None,
            "Check the training result".to_owned(),
            TurnContext {
                policy: Some(Policy {
                    mode,
                    ..Policy::default()
                }),
                notebook: Some(notebook.clone()),
                session: Some(client.id().into()),
                cell: Some("origin".into()),
                revision: Some(1),
                attachments: Vec::new(),
            },
            false,
        )?;
        let deadline = Instant::now() + Duration::from_secs(5);
        if mode == Mode::Explore {
            let mut start = None;
            for expected in [
                ProviderPhase::Preparing { step: 1 },
                ProviderPhase::Preparing { step: 2 },
                ProviderPhase::Summarizing,
            ] {
                let TurnEvent::Provider { phase, started } = next(&turn, deadline)? else {
                    bail!("Only provider stages and validated operations may precede the reply");
                };
                assert_eq!(phase, expected);
                assert_eq!(*start.get_or_insert(started), started);
            }
        }
        assert!(matches!(next(&turn, deadline)?, TurnEvent::Text(text) if text == first));
        if mode == Mode::Explore {
            let Reply::Reviews(pending) = client.call(Request::PendingReviews)?.checked()? else {
                bail!("Expected a pending proposal");
            };
            assert_eq!(pending.len(), 1);
            assert!(matches!(
                &pending[0].item.action,
                Action::Cells { cells, run: false } if cells.len() == 1 && cells[0].source == "x = 2"
            ));
            let Reply::Snapshot(snapshot) = client.call(Request::Snapshot)?.checked()? else {
                bail!("Expected a notebook snapshot");
            };
            assert_eq!(snapshot.cells.len(), 1);
        }
        fs::write(exe.with_extension("continue"), "")?;
        let mut answer = first.to_owned();
        loop {
            match next(&turn, deadline)? {
                TurnEvent::Text(text) => answer.push_str(&text),
                TurnEvent::Finished(status) => {
                    assert_eq!(status, TurnStatus::Complete);
                    break;
                }
                _ => unreachable!(),
            }
        }
        assert_eq!(answer, complete);
        assert_eq!(store.read_saved(&turn.id)?.turns[0].response, complete);
        fs::remove_file(exe.with_extension("continue"))?;
    }
    Ok(())
}

fn next(turn: &RunningTurn, deadline: Instant) -> Result<TurnEvent> {
    loop {
        ensure!(
            Instant::now() < deadline,
            "Codex did not send the next event"
        );
        match turn.events.try_recv() {
            Ok(
                event @ (TurnEvent::Provider { .. } | TurnEvent::Text(_) | TurnEvent::Finished(_)),
            ) => return Ok(event),
            Ok(_) => continue,
            Err(async_channel::TryRecvError::Closed) => bail!("Agent closed its event stream"),
            Err(async_channel::TryRecvError::Empty) => thread::sleep(Duration::from_millis(10)),
        }
    }
}
