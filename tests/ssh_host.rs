use anyhow::{Context, Result, bail, ensure};
use std::{
    fs,
    path::PathBuf,
    process::Command,
    thread,
    time::{Duration, Instant},
};
use turbobook::{
    agent_runtime::{
        AdapterConfig, AgentRuntime, RunningTurn, ThreadStore, TurnContext, TurnEvent, TurnStatus,
    },
    branches::BranchRequest,
    client::{Client, wait_for_run},
    guided::{Action, Decision, ExploreOp, Mode, Policy, Submission},
    hosting::SshConnection,
    protocol::{ActorKind, CellKind, Lifetime, Outcome, Reply, Request, RunChange, StreamFrame},
};
use uuid::Uuid;

struct NotebookSession(SshConnection, String);

impl Drop for NotebookSession {
    fn drop(&mut self) {
        if let Ok(client) = Client::connect_remote(&self.0, &self.1) {
            let _ = client.call(Request::Stop { force: true });
        }
    }
}

fn event(turn: &RunningTurn) -> Result<TurnEvent> {
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        match turn.events.try_recv() {
            Ok(event) => return Ok(event),
            Err(_) if turn.events.is_closed() => bail!("remote event stream closed"),
            Err(_) => ensure!(Instant::now() < until, "waiting for agent event timed out"),
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_file(path: &std::path::Path) -> Result<()> {
    let until = Instant::now() + Duration::from_secs(10);
    while !path.is_file() {
        ensure!(
            Instant::now() < until,
            "waiting for {} timed out",
            path.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

fn branch_while_disconnected(connection: &SshConnection, remote: &Client) -> Result<()> {
    let Reply::Branch(points) = remote
        .call(Request::Branch {
            action: BranchRequest::CreateCheckpoint {
                names: vec!["total".into()],
            },
        })?
        .checked()?
    else {
        bail!("Expected a checkpoint")
    };
    let Reply::Branch(branches) = remote
        .call(Request::Branch {
            action: BranchRequest::CreateBranch {
                checkpoint: points.checkpoints[0].id.clone(),
                name: "Remote trial".into(),
            },
        })?
        .checked()?
    else {
        bail!("Expected an open branch")
    };
    let branch = branches.opened.context("No open branch")?;
    let session = branch.session.context("No session")?;
    let child = Client::connect_remote(connection, &session)?;
    let editor = child.attach_as(ActorKind::Mac)?;
    let Reply::Run(run) = child
        .call(Request::Add {
            kind: CellKind::Code,
            source: "import time\ntime.sleep(1)\ntotal += 1\ntotal".into(),
            index: None,
            run: Some("branch-once".into()),
        })?
        .checked()?
    else {
        bail!("No queued branch run")
    };
    drop(editor);
    drop(child);
    thread::sleep(Duration::from_millis(1200));
    let child = Client::connect_remote(connection, &session)?;
    let (result, pause) = wait_for_run(&child, &run.id)?;
    ensure!(
        pause.is_none() && result.outcome == Some(Outcome::Succeeded),
        "Interrupted branch run"
    );
    assert_eq!(result.outputs[0].text.as_deref(), Some("43"));
    let Reply::ExecutionHistory { executions, .. } = child
        .call(Request::ExecutionHistory {
            cell: None,
            before: None,
        })?
        .checked()?
    else {
        bail!("No branch execution history")
    };
    assert_eq!(executions.len(), 1);
    assert_eq!(executions[0].id, run.id);
    remote
        .call(Request::Branch {
            action: BranchRequest::CloseBranch { branch: branch.id },
        })?
        .checked()?;
    Ok(())
}

fn experiment_while_disconnected(
    connection: &SshConnection,
    remote: Client,
    project: &std::path::Path,
    notebook: &std::path::Path,
) -> Result<Client> {
    let session = remote.id().to_owned();
    let editor = remote.attach_as(ActorKind::Mac)?;
    let reviewer = remote.clone().named(editor.id().into());
    let mut stream = remote.subscribe(None)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let Some(StreamFrame::Projection(projection)) = stream.recv()? else {
        bail!("expected an initial session projection");
    };
    let turn = Uuid::new_v4().to_string();
    let agent = remote.clone().named(format!("agent:{turn}@fixture"));
    let exploration = Uuid::new_v4().to_string();
    agent
        .call(Request::Explore {
            action: ExploreOp::CreateExploration {
                id: exploration.clone(),
                sandbox: false,
            },
        })?
        .checked()?;

    let notebook_before = fs::read(notebook)?;
    let started = project.join("experiment-started");
    let release = project.join("experiment-release");
    let finished = project.join("experiment-finished");
    let py_path = |path: &std::path::Path| serde_json::to_string(&path.to_string_lossy());
    let source = format!(
        "from pathlib import Path\nfrom time import sleep\nPath({}).touch()\nfor _ in range(400):\n    if Path({}).is_file():\n        break\n    sleep(0.025)\nelse:\n    raise TimeoutError('experiment gate')\nwith Path({}).open('a') as result:\n    result.write('done\\n')\nprint('experiment-completed')",
        py_path(&started)?,
        py_path(&release)?,
        py_path(&finished)?,
    );
    let Reply::Review(pending) = agent
        .call(Request::SubmitReview {
            item: Submission {
                turn,
                request_id: "ssh-approval".into(),
                policy: Policy {
                    mode: Mode::Explore,
                    ..Policy::default()
                },
                anchor: None,
                action: Action::Experiment {
                    exploration: exploration.clone(),
                    source,
                },
            },
        })?
        .checked()?
    else {
        bail!("expected an experiment review");
    };
    assert!(pending.decision.is_none());
    let Reply::Review(approved) = reviewer
        .call(Request::ResolveReview {
            id: pending.id.clone(),
            decision: Decision::Allow,
        })?
        .checked()?
    else {
        bail!("expected experiment approval");
    };
    assert_eq!(approved.runs.len(), 1);
    let run = &approved.runs[0];
    wait_for_file(&started)?;

    let actor = format!("agent:{}@fixture", approved.item.turn);
    drop(stream);
    drop(reviewer);
    drop(agent);
    drop(editor);
    drop(remote);
    fs::write(&release, b"")?;
    wait_for_file(&finished)?;
    // The worker sends its final status after the experiment writes the receipt.
    thread::sleep(Duration::from_millis(150));

    let remote = Client::connect_remote(connection, &session)?;
    let Reply::Run(result) = remote
        .call(Request::GetRun { id: run.clone() })?
        .checked()?
    else {
        bail!("expected the completed experiment after reconnect");
    };
    assert_eq!(result.outcome, Some(Outcome::Succeeded));
    assert!(result.cell.is_none());
    assert!(result.outputs.iter().any(|output| {
        output
            .text
            .as_deref()
            .is_some_and(|text| text.contains("experiment-completed"))
    }));
    let mut resumed = remote.subscribe(Some(projection.cursor.clone()))?;
    resumed.set_read_timeout(Some(Duration::from_secs(10)))?;
    assert!(matches!(resumed.recv()?, Some(StreamFrame::Resumed(_))));
    let Reply::Snapshot(snapshot) = remote.call(Request::Snapshot)?.checked()? else {
        bail!("expected the latest session sequence");
    };
    let mut sequence = projection.cursor.sequence;
    let mut completions = 0;
    while sequence < snapshot.event {
        let Some(StreamFrame::Change(change)) = resumed.recv()? else {
            bail!("the experiment replay ended early");
        };
        assert!(change.cursor.sequence > sequence);
        sequence = change.cursor.sequence;
        if change.kind == "run_finished"
            && matches!(change.run, Some(RunChange::Upsert { run: completed }) if completed.id == *run)
        {
            completions += 1;
        }
    }
    assert_eq!(completions, 1);
    assert_eq!(fs::read_to_string(&finished)?, "done\n");
    assert_eq!(fs::read(notebook)?, notebook_before);
    remote
        .call_as(
            Request::Explore {
                action: ExploreOp::CloseExploration { id: exploration },
            },
            &actor,
        )?
        .checked()?;
    Ok(remote)
}

#[test]
#[ignore = "requires a trusted loopback SSH server and Python 3.12 or later"]
fn notebook_and_agent_continue_after_ssh_disconnect() -> Result<()> {
    let destination = std::env::var("TURBOBOOK_TEST_SSH_DESTINATION")
        .context("set the loopback SSH alias in TURBOBOOK_TEST_SSH_DESTINATION")?;
    let python = PathBuf::from(
        std::env::var_os("TURBOBOOK_TEST_SSH_PYTHON")
            .context("set the host Python path in TURBOBOOK_TEST_SSH_PYTHON")?,
    );
    let dir = match std::env::var_os("TURBOBOOK_TEST_SSH_PROJECT_DIR") {
        Some(parent) => tempfile::tempdir_in(parent)?,
        None => tempfile::tempdir()?,
    };
    let project = dir.path().canonicalize()?;
    let notebook = project.join("remote.tb");
    let connection = SshConnection {
        destination,
        executable: std::env::var_os("TURBOBOOK_TEST_SSH_EXECUTABLE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_turbobook"))),
    };
    assert_eq!(connection.test()?.version, env!("CARGO_PKG_VERSION"));
    let remote = Client::open_remote(&connection, Some(&notebook), Some(&python))?;
    let _session = NotebookSession(connection.clone(), remote.id().to_owned());
    let editor = remote
        .attach_as(ActorKind::Mac)
        .context("attach the first editor over SSH")?;
    let mut stream = remote.subscribe(None)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let Some(StreamFrame::Projection(projection)) = stream.recv()? else {
        bail!("the remote host did not send a notebook projection");
    };
    let Reply::Run(run) = remote
        .call(Request::Add {
            kind: CellKind::Code,
            source: "import time\ntime.sleep(1)\ntotal = 40 + 2\ntotal".into(),
            index: None,
            run: Some("ssh-test-add".into()),
        })?
        .checked()?
    else {
        bail!("the host did not queue the cell");
    };
    drop(stream);
    drop(editor);
    drop(remote);

    let remote = Client::connect_remote(&connection, &_session.1)?;
    let editor = remote
        .attach_as(ActorKind::Mac)
        .context("reattach after closing the first SSH stream")?;
    assert_eq!(remote.directory()?, project);
    let mut stream = remote.subscribe(Some(projection.cursor))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    assert!(matches!(stream.recv()?, Some(StreamFrame::Resumed(_))));
    let (result, pause) = wait_for_run(&remote, &run.id)?;
    assert!(pause.is_none());
    assert_eq!(result.outcome, Some(Outcome::Succeeded));
    assert!(
        result
            .outputs
            .iter()
            .any(|output| output.text.as_deref() == Some("42"))
    );
    assert!(fs::read_to_string(&notebook)?.contains("40 + 2"));
    drop(editor);
    drop(stream);
    branch_while_disconnected(&connection, &remote)?;
    let remote = experiment_while_disconnected(&connection, remote, &project, &notebook)?;

    let fixture = project.join("agent.py");
    fs::write(&fixture, include_str!("../src/agent_runtime/fixture.py"))?;
    let config = AdapterConfig {
        cli: None,
        executable: python,
        arguments: vec![fixture.display().to_string(), "load".into()],
    };
    let store = ThreadStore::open_remote(&project, &connection)?;
    let runtime = AgentRuntime::new(store.clone(), connection.executable.clone());
    let thread = store.create("SSH host test", config.clone())?;
    let id = Uuid::new_v4();
    let turn = runtime.start(
        id,
        config,
        Some(thread.id.clone()),
        "permission".into(),
        TurnContext {
            notebook: Some(notebook),
            session: Some(remote.id().to_owned()),
            ..TurnContext::default()
        },
        false,
    )?;
    let request_id = loop {
        match event(&turn)? {
            TurnEvent::Permission { request_id, .. } => break request_id,
            TurnEvent::Finished(status) => {
                bail!("agent stopped before asking permission: {status:?}")
            }
            _ => {}
        }
    };
    drop(turn);
    drop(runtime);
    drop(store);

    let store = ThreadStore::open_remote(&project, &connection)?;
    assert!(store.list()?.iter().any(|row| row.id == thread.id));
    let runtime = AgentRuntime::new(store.clone(), connection.executable.clone());
    let turn = runtime.rejoin(id)?;
    loop {
        match event(&turn)? {
            TurnEvent::Permission {
                request_id: restored,
                options,
                ..
            } => {
                assert_eq!(restored, request_id);
                turn.answer(&restored, Some(&options[0].0))?;
            }
            TurnEvent::Finished(status) => {
                assert_eq!(status, TurnStatus::Complete);
                break;
            }
            _ => {}
        }
    }
    let stored = store.read_latest(&thread.id)?;
    assert_eq!(stored.turns.len(), 1);
    assert_eq!(stored.turns[0].status, TurnStatus::Complete);
    let prompts = fs::read_to_string(project.join("wire.jsonl"))?
        .lines()
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    assert_eq!(
        prompts
            .iter()
            .filter(|packet| packet["method"] == "session/prompt")
            .count(),
        1
    );
    if let Ok(runtime) = std::env::var("TURBOBOOK_TEST_SSH_COLAB_RUNTIME") {
        // The local SSH fixture points the host to a mock service with dummy credentials.
        ensure!(
            runtime.starts_with("runtimes/mock-"),
            "provide the fixture's runtime"
        );
        let snapshot = remote.switch_backend(turbobook::colab::KernelTarget::ColabExisting {
            runtime_name: runtime.clone(),
        })?;
        assert_eq!(snapshot.backend.runtime_name(), Some(runtime.as_str()));
        let selected = tempfile::tempdir()?;
        let upload = selected.path().join("upload.bin");
        let download = selected.path().join("download.bin");
        let payload: Vec<u8> = (0..=255).cycle().take(65_792).collect();
        fs::write(&upload, &payload)?;
        let report = remote.colab_upload(upload.clone(), "content/bytes.bin".into())?;
        assert_eq!(report.local_path, turbobook::absolute(&upload)?);
        assert_eq!(report.bytes, payload.len() as u64);
        let report = remote.colab_download("content/bytes.bin".into(), download.clone())?;
        assert_eq!(report.local_path, turbobook::absolute(&download)?);
        assert_eq!(report.bytes, payload.len() as u64);
        assert_eq!(fs::read(&download)?, payload);
        remote.stop_colab_runtime(None, &runtime)?;
    }
    Ok(())
}

#[test]
fn local_hosted_agent_rejoins_after_editor_disconnect() -> Result<()> {
    const STATE: &str = "TURBOBOOK_TEST_LOCAL_AGENT_ROOT";
    let Some(root) = std::env::var_os(STATE).map(PathBuf::from) else {
        let root = tempfile::Builder::new()
            .prefix("tb-local-agent-")
            .tempdir_in("/tmp")?;
        let status = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "local_hosted_agent_rejoins_after_editor_disconnect",
                "--nocapture",
            ])
            .env(STATE, root.path())
            .env("TURBOBOOK_STATE_DIR", root.path().join("state"))
            .env("TURBOBOOK_RUNTIME_DIR", root.path().join("runtime"))
            .env("DO_NOT_TRACK", "1")
            .status()?;
        ensure!(status.success(), "the isolated local agent test failed");
        return Ok(());
    };
    let project = root.canonicalize()?;
    let notebook = project.join("local.tb");
    fs::write(&notebook, br#"{"version":1,"metadata":{},"cells":[]}"#)?;
    let helper = PathBuf::from(env!("CARGO_BIN_EXE_turbobook"));
    let client = Client::open_with_executable(Some(&notebook), Lifetime::Editor, None, &helper)?;
    let id = client.id().to_owned();
    let editor = client.attach_as(ActorKind::Mac)?;
    let fixture = project.join("agent.py");
    fs::write(&fixture, include_str!("../src/agent_runtime/fixture.py"))?;
    let config = AdapterConfig {
        cli: None,
        executable: "python3".into(),
        arguments: vec![fixture.display().to_string(), "load".into()],
    };
    let context = TurnContext {
        notebook: Some(notebook),
        session: Some(id.clone()),
        ..TurnContext::default()
    };
    let store = ThreadStore::open_hosted(&project, &helper)?;
    let runtime = AgentRuntime::new(store.clone(), helper.clone());
    let thread = store.create("Local host", config.clone())?;
    let turn_id = Uuid::new_v4();
    let turn = runtime.start(
        turn_id,
        config.clone(),
        Some(thread.id.clone()),
        "permission".into(),
        context.clone(),
        false,
    )?;
    let permission = loop {
        match event(&turn)? {
            TurnEvent::Permission { request_id, .. } => break request_id,
            TurnEvent::Finished(status) => bail!("agent stopped before approval: {status:?}"),
            _ => {}
        }
    };
    drop(turn);
    drop(runtime);
    drop(store);
    drop(editor);
    drop(client);

    let client = Client::connect(None, Some(&id))?;
    let result = (|| -> Result<()> {
        let Reply::Snapshot(snapshot) = client.call(Request::Snapshot)?.checked()? else {
            bail!("expected the local notebook to remain active");
        };
        assert_eq!(snapshot.lifetime, Lifetime::Headless);
        let store = ThreadStore::open_hosted(&project, &helper)?;
        assert_eq!(
            store.read_latest(&thread.id)?.turns[0].status,
            TurnStatus::Running
        );
        let runtime = AgentRuntime::new(store.clone(), helper.clone());
        let turn = runtime.rejoin(turn_id)?;
        loop {
            match event(&turn)? {
                TurnEvent::Permission {
                    request_id,
                    options,
                    ..
                } => {
                    assert_eq!(request_id, permission);
                    turn.answer(&request_id, Some(&options[0].0))?;
                }
                TurnEvent::Finished(status) => {
                    assert_eq!(status, TurnStatus::Complete);
                    break;
                }
                _ => {}
            }
        }
        let turn = runtime.start(
            Uuid::new_v4(),
            config,
            Some(thread.id.clone()),
            "follow-up".into(),
            context,
            false,
        )?;
        loop {
            if let TurnEvent::Finished(status) = event(&turn)? {
                assert_eq!(status, TurnStatus::Complete);
                break;
            }
        }
        let thread = store.read_latest(&thread.id)?;
        assert_eq!(thread.turns.len(), 2);
        assert_eq!(thread.turns[1].response, "follow-up");
        let wire = fs::read_to_string(project.join("wire.jsonl"))?;
        let messages = wire
            .lines()
            .map(serde_json::from_str::<serde_json::Value>)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        assert_eq!(
            messages
                .iter()
                .filter(|packet| packet["method"] == "session/prompt")
                .count(),
            2
        );
        assert_eq!(
            messages
                .iter()
                .filter(|packet| packet["method"] == "session/load")
                .count(),
            1
        );
        Ok(())
    })();
    let stopped = client.call(Request::Stop { force: true });
    result?;
    stopped?.checked()?;
    Ok(())
}
