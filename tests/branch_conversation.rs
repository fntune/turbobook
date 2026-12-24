//! Exercise a private conversation and an isolated branch with a local ACP fixture.
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{fs, path::PathBuf, process::Command};
use turbobook::{
    agent_runtime::{
        AdapterConfig, AgentRuntime, Attachment, CliAgent, ConversationFork, ThreadStore,
        TurnContext, TurnEvent, TurnStatus,
    },
    branches::{BranchRequest, BranchState},
    client::{Client, wait_for_run},
    guided::{ExploreOp, Policy, fx},
    protocol::{Lifetime, Outcome, Reply, Request},
};
use uuid::Uuid;

struct Session(Client);

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.0.call(Request::Stop { force: true });
    }
}

impl Session {
    fn branch(&self, action: BranchRequest) -> Result<BranchState> {
        let Reply::Branch(state) = self.0.call(Request::Branch { action })?.checked()? else {
            bail!("Expected branch state")
        };
        Ok(*state)
    }
}

#[test]
fn fork_sends_only_visible_text_to_a_new_session_on_the_selected_branch() -> Result<()> {
    isolated(
        "fork_sends_only_visible_text_to_a_new_session_on_the_selected_branch",
        false,
    )
}

#[test]
#[ignore = "sends two synthetic Ask prompts to a signed-in agent"]
fn signed_in_agent_reads_forked_context() -> Result<()> {
    isolated("signed_in_agent_reads_forked_context", true)
}

fn isolated(test: &str, signed_in: bool) -> Result<()> {
    const ROOT: &str = "TURBOBOOK_TEST_BRANCH_AGENT_ROOT";
    let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) else {
        let temp = tempfile::tempdir_in("/tmp")?;
        let root = temp.path().canonicalize()?;
        let status = Command::new(std::env::current_exe()?)
            .args(["--exact", test, "--include-ignored", "--nocapture"])
            .current_dir(&root)
            .env(ROOT, &root)
            .env("TURBOBOOK_STATE_DIR", temp.path().join("state"))
            .env("TURBOBOOK_RUNTIME_DIR", root.join("sock"))
            .env("DO_NOT_TRACK", "1")
            .status()?;
        ensure!(status.success(), "The isolated conversation test failed");
        return Ok(());
    };
    let root = root.join("project");
    fs::create_dir(&root)?;
    let book = root.join("experiment.tb");
    fs::write(
        &book,
        r#"{"version":1,"cells":[{"id":"origin","source":"score = 42"}]}"#,
    )?;
    let helper = PathBuf::from(env!("CARGO_BIN_EXE_turbobook"));
    let parent = Session(Client::open_with_executable(
        Some(&book),
        Lifetime::Headless,
        None,
        &helper,
    )?);
    let Reply::Run(run) = parent
        .0
        .call(Request::Run {
            cell: "origin".into(),
            revision: 1,
            request_id: Uuid::new_v4().to_string(),
        })?
        .checked()?
    else {
        bail!("Expected run")
    };
    assert_eq!(
        wait_for_run(&parent.0, &run.id)?.0.outcome,
        Some(Outcome::Succeeded)
    );
    let point = parent
        .branch(BranchRequest::CreateCheckpoint {
            names: vec!["score".into()],
        })?
        .checkpoints
        .pop()
        .context("Missing checkpoint")?;
    let opened = parent
        .branch(BranchRequest::CreateBranch {
            checkpoint: point.id,
            name: "Trial".into(),
        })?
        .opened
        .context("Expected a new branch")?;
    let child = Session(Client::connect(
        None,
        Some(opened.session.as_deref().context("Missing session")?),
    )?);
    let store = ThreadStore::open_hosted(&root, &helper)?;
    let runtime = AgentRuntime::new(store.clone(), helper);
    let agent = if signed_in {
        let program = std::env::var("TURBOBOOK_TEST_CLI")?;
        if program == "fx" {
            let executable = fx::detect().context("fx unavailable")?;
            fx::test(&executable)?;
            fx::adapter(executable)
        } else {
            CliAgent::ALL
                .into_iter()
                .find(|agent| agent.program() == program)
                .context("Select a known notebook agent")?
                .detect()
                .context("Selected agent unavailable")?
        }
    } else {
        AdapterConfig {
            executable: "python3".into(),
            cli: None,
            arguments: vec![
                format!(
                    "{}/src/agent_runtime/fixture.py",
                    env!("CARGO_MANIFEST_DIR")
                ),
                "load".into(),
            ],
        }
    };
    let send = |thread: &str, text: &str, context: TurnContext| -> Result<String> {
        let turn = runtime.start(
            Uuid::new_v4(),
            agent.clone(),
            Some(thread.into()),
            text.into(),
            context,
            false,
        )?;
        loop {
            match turn.events.recv_blocking()? {
                TurnEvent::Finished(status) => {
                    ensure!(
                        status == TurnStatus::Complete,
                        "Unexpected status {status:?}"
                    );
                    return Ok(turn.id.clone());
                }
                TurnEvent::Permission { request_id, .. } => turn.answer(&request_id, None)?,
                _ => {}
            }
        }
    };
    let source = store.create("Source", agent.clone())?;
    let original = TurnContext {
        notebook: Some(book),
        session: Some(parent.0.id().into()),
        policy: Some(Policy::default()),
        attachments: vec![Attachment {
            uri: "turbobook://source".into(),
            title: "Hidden".into(),
            text: "private attachment".into(),
            session: None,
        }],
        ..TurnContext::default()
    };
    let label = format!("Trial{}", &Uuid::new_v4().simple().to_string()[..8]);
    let selected =
        format!("The selected message defines the trial label {label}. Answer READY only.");
    let through_turn = send(&source.id, &selected, original.clone())?;
    if !signed_in {
        send(&source.id, "later message", original.clone())?;
    }
    let copy = store.fork(ConversationFork {
        thread: source.id.clone(),
        through_turn,
        branch: opened.id,
        agent: agent.clone(),
        confirm_provider_change: false,
    })?;
    assert!(send(&copy.id, "wrong notebook", original).is_err());
    let Reply::Exploration(data) = child
        .0
        .call(Request::Explore {
            action: ExploreOp::InspectVariable {
                name: "score".into(),
            },
        })?
        .checked()?
    else {
        bail!("Expected synthetic variable preview")
    };
    let preview = data["variable"]["preview"]
        .as_str()
        .context("Missing score")?;
    ensure!(preview == "42", "Incorrect branch state");
    let context = TurnContext {
        attachments: vec![Attachment {
            uri: "turbobook://branch/score".into(),
            title: "Branch score".into(),
            session: Some(child.0.id().into()),
            text: format!("Restored branch score: {preview}"),
        }],
        notebook: opened.path,
        session: Some(child.0.id().into()),
        policy: Some(Policy::default()),
        ..TurnContext::default()
    };
    if !signed_in {
        assert!(send(&source.id, "unforked parent", context.clone()).is_err());
    }
    send(
        &copy.id,
        "To continue, state the earlier trial label and restored branch score. Return those two values only.",
        context.clone(),
    )?;
    if !signed_in {
        send(&copy.id, "next", context)?;
    }
    let source = store.read_latest(&source.id)?;
    let copy = store.read_latest(&copy.id)?;
    assert_ne!(source.session, copy.session);
    if signed_in {
        let reply = &copy.turns.last().context("Missing branch answer")?.response;
        ensure!(
            reply.contains(&label) && reply.contains(preview),
            "Expected trial label and restored score"
        );
        let Reply::Reviews(pending) = child.0.call(Request::PendingReviews)?.checked()? else {
            bail!("Expected review list")
        };
        ensure!(pending.is_empty(), "Unexpected review");
        eprintln!(
            "Verified trial label {label} and restored score {preview} in a separate session."
        );
        return Ok(());
    }
    let trace = fs::read_to_string(root.join("wire.jsonl"))?;
    let packets = trace
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    let prompts: Vec<_> = packets
        .iter()
        .filter(|p| p["method"] == "session/prompt")
        .map(|p| p["params"]["prompt"].to_string())
        .collect();
    assert_eq!(prompts.len(), 4);
    assert!(prompts[2].contains("selected message") && prompts[2].contains("continue"));
    assert!(!prompts[2].contains("private attachment") && !prompts[2].contains("later message"));
    assert!(!prompts[3].contains("selected message"));
    Ok(())
}
