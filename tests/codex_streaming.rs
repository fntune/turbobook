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
    protocol::{Lifetime, Reply, Request, RunChange, StreamFrame},
};
use uuid::Uuid;

struct Stop(Client);

impl Drop for Stop {
    fn drop(&mut self) {
        let _ = self.0.call(Request::Stop { force: true });
    }
}

struct Fixture {
    stop: Stop,
    store: ThreadStore,
    runtime: AgentRuntime,
    adapter: AdapterConfig,
    notebook: PathBuf,
    _temp: tempfile::TempDir,
}

fn fixture() -> Result<Fixture> {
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
        executable: exe,
        arguments: Vec::new(),
    };
    let helper = PathBuf::from(env!("CARGO_BIN_EXE_turbobook"));
    let stop = Stop(Client::open_with_executable(
        Some(&notebook),
        Lifetime::Headless,
        None,
        &helper,
    )?);
    let store = ThreadStore::at(&project, &project.join("state"))?;
    let runtime = AgentRuntime::new(store.clone(), helper);
    Ok(Fixture {
        stop,
        store,
        runtime,
        adapter,
        notebook,
        _temp: temp,
    })
}

#[test]
fn codex_streams_ask_and_the_explore_summary() -> Result<()> {
    let Fixture {
        stop,
        store,
        runtime,
        adapter,
        notebook,
        _temp,
    } = fixture()?;
    let client = &stop.0;
    let exe = &adapter.executable;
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

#[test]
fn stop_keeps_each_accepted_run_once_and_completion_adds_chart_status() -> Result<()> {
    for (mode, prompt, expected, chart) in [
        (
            Mode::Live,
            "interrupt live batch",
            TurnStatus::Cancelled,
            None,
        ),
        (
            Mode::Explore,
            "interrupt experiment receipt",
            TurnStatus::Cancelled,
            None,
        ),
        (
            Mode::Explore,
            "completed experiment receipt",
            TurnStatus::Complete,
            Some(false),
        ),
    ] {
        let fixture = fixture()?;
        let client = &fixture.stop.0;
        let mut stream = client.subscribe(None)?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let turn = fixture.runtime.start(
            Uuid::new_v4(),
            fixture.adapter.clone(),
            None,
            prompt.into(),
            TurnContext {
                policy: Some(Policy {
                    mode,
                    explore_turbo: true,
                    live_turbo: true,
                }),
                notebook: Some(fixture.notebook.clone()),
                session: Some(client.id().into()),
                cell: Some("origin".into()),
                revision: Some(1),
                attachments: Vec::new(),
            },
            false,
        )?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            ensure!(Instant::now() < deadline, "No run started for {prompt}");
            match stream.recv()? {
                Some(StreamFrame::Change(change)) => {
                    if let Some(RunChange::Upsert { run }) = change.run
                        && run.started
                    {
                        break;
                    }
                }
                Some(StreamFrame::Projection(snapshot)) => {
                    if snapshot.runs.iter().any(|run| run.started) {
                        break;
                    }
                }
                Some(StreamFrame::Resumed(_)) => (),
                None => bail!("Notebook disconnected before the run started"),
            }
        }
        if expected == TurnStatus::Cancelled {
            turn.cancel()?;
        }
        let mut links = Vec::new();
        loop {
            match next(&turn, deadline)? {
                TurnEvent::Link(link) => links.push(link),
                TurnEvent::Finished(status) => {
                    assert_eq!(status, expected);
                    break;
                }
                _ => (),
            }
        }
        let Reply::Runs(runs) = client.call(Request::Runs)?.checked()? else {
            bail!("Expected runs");
        };
        assert_eq!(runs.len(), if mode == Mode::Live { 2 } else { 1 });
        assert_eq!(links.len(), runs.len());
        for (link, run) in links.iter().zip(runs) {
            assert_eq!(link.run.as_ref(), Some(&run.id));
            assert_eq!(link.session, client.id());
            assert_eq!(link.interactive_chart, chart);
        }
        let saved = fixture.store.read_saved(&turn.id)?;
        assert_eq!(saved.turns[0].links, links);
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
                event @ (TurnEvent::Provider { .. }
                | TurnEvent::Text(_)
                | TurnEvent::Finished(_)
                | TurnEvent::Link(_)),
            ) => return Ok(event),
            Ok(_) => continue,
            Err(async_channel::TryRecvError::Closed) => bail!("Agent closed its event stream"),
            Err(async_channel::TryRecvError::Empty) => thread::sleep(Duration::from_millis(10)),
        }
    }
}
