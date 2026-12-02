use super::*;
use std::{fs, os::unix::fs::MetadataExt};
use tempfile::TempDir;

struct Fixture {
    _temp: TempDir,
    store: ThreadStore,
    adapter: AdapterConfig,
    book: PathBuf,
}

impl Fixture {
    fn new(mode: &str) -> Result<Self> {
        let temp = TempDir::new()?;
        let project = temp.path().join("project");
        fs::create_dir(&project)?;
        let book = project.join("book.tb");
        fs::write(&book, "{}")?;
        let script = temp.path().join("fixture.py");
        fs::write(&script, include_str!("fixture.py"))?;
        let store = ThreadStore::at(&project, &temp.path().join("state"))?;
        let adapter = AdapterConfig {
            executable: "python3".into(),
            arguments: vec![script.display().to_string(), mode.into()],
        };
        Ok(Self {
            _temp: temp,
            store,
            adapter,
            book,
        })
    }

    fn runtime(&self) -> AgentRuntime {
        AgentRuntime::new(self.store.clone(), "/usr/bin/false".into())
    }

    fn context(&self) -> TurnContext {
        TurnContext {
            notebook: Some(self.book.clone()),
            session: Some("kernel".into()),
            cell: Some("c1".into()),
            revision: Some(7),
            attachments: vec![Attachment {
                uri: "turbobook://cells/c1".into(),
                title: "Cell".into(),
                text: "x = 0".into(),
            }],
        }
    }

    fn start(
        &self,
        rt: &AgentRuntime,
        id: Option<&str>,
        prompt: &str,
        fresh: bool,
    ) -> Result<RunningTurn> {
        rt.start(
            Uuid::new_v4(),
            self.adapter.clone(),
            id.map(str::to_owned),
            prompt.into(),
            self.context(),
            fresh,
        )
    }

    fn packets(&self, method: &str) -> Result<Vec<Value>> {
        fs::read_to_string(self.store.project.join("wire.jsonl"))?
            .lines()
            .map(serde_json::from_str::<Value>)
            .filter(|v| v.as_ref().is_ok_and(|p| p["method"] == method))
            .collect::<std::result::Result<_, _>>()
            .map_err(Into::into)
    }
}

fn finish(turn: &RunningTurn) -> Result<(TurnStatus, Vec<NotebookLink>)> {
    let mut links = Vec::new();
    loop {
        match turn.events.recv_blocking()? {
            TurnEvent::Finished(status) => return Ok((status, links)),
            TurnEvent::Link(link) => links.push(link),
            TurnEvent::Permission {
                request_id,
                options,
                ..
            } => turn.answer(&request_id, Some(&options[0].0))?,
            _ => {}
        }
    }
}

#[test]
fn thread_survives_restart_without_duplicate_prompt_or_replayed_text() -> Result<()> {
    let f = Fixture::new("load")?;
    let thread = f.store.create("Project chat", f.adapter.clone())?;
    let rt = f.runtime();
    let first = f.start(&rt, Some(&thread.id), "first", false)?;
    assert_eq!(f.store.read(&thread.id)?.turns[0].id, first.id);
    assert_eq!(finish(&first)?.0, TurnStatus::Complete);
    assert_eq!(f.store.read(&thread.id)?.turns[0].id, first.id);
    drop(rt);
    let second = f.start(&f.runtime(), Some(&thread.id), "second", false)?;
    assert_eq!(finish(&second)?.0, TurnStatus::Complete);
    let rows = f.store.list()?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].turns.len(), 2);
    assert_eq!(rows[0].turns[1].response, "second");
    assert_eq!(rows[0].turns[0].session, rows[0].turns[1].session);
    let wire = f.packets("session/prompt")?;
    assert_eq!(wire.len(), 2);
    assert_eq!(wire[0]["params"]["prompt"][2]["resource"]["text"], "x = 0");
    assert_eq!(f.packets("session/load")?.len(), 1);
    assert_eq!(
        fs::metadata(f.store.dir.join(format!("{}.json", thread.id)))?.mode() & 0o077,
        0
    );
    Ok(())
}

#[test]
fn non_resumable_agent_needs_user_choice_only_after_disconnect() -> Result<()> {
    let f = Fixture::new("live")?;
    let id = f.store.create("Chat", f.adapter.clone())?.id;
    let rt = f.runtime();
    for text in ["a", "b"] {
        assert_eq!(
            finish(&f.start(&rt, Some(&id), text, false)?)?.0,
            TurnStatus::Complete
        );
    }
    assert_eq!(f.packets("session/new")?.len(), 1);
    drop(rt);
    let rt = f.runtime();
    assert!(matches!(
        finish(&f.start(&rt, Some(&id), "c", false)?)?.0,
        TurnStatus::NeedsNewSession(_)
    ));
    assert_eq!(f.packets("session/prompt")?.len(), 2);
    assert!(f.packets("session/load")?.is_empty());
    assert_eq!(
        finish(&f.start(&rt, Some(&id), "c", true)?)?.0,
        TurnStatus::Complete
    );
    assert_eq!(f.packets("session/new")?.len(), 2);
    Ok(())
}

#[test]
fn distinct_inline_turns_run_while_thread_waits_for_permission() -> Result<()> {
    let f = Fixture::new("load")?;
    let rt = f.runtime();
    let id = f.store.create("Wait", f.adapter.clone())?.id;
    let waiting = f.start(&rt, Some(&id), "permission", false)?;
    assert!(matches!(
        waiting.events.recv_blocking()?,
        TurnEvent::Permission { .. }
    ));
    assert!(f.start(&f.runtime(), Some(&id), "overlap", false).is_err());
    assert_eq!(f.store.list()?[0].turns[0].status, TurnStatus::Running);
    let mut inline_ids = Vec::new();
    for _ in 0..2 {
        let turn = f.start(&rt, None, "edit", false)?;
        inline_ids.push(turn.id.clone());
        let (status, links) = finish(&turn)?;
        assert_eq!(status, TurnStatus::Complete);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].edit.as_deref(), Some("edit-1"));
        assert_eq!(links[0].revision, Some(8));
    }
    waiting.cancel()?;
    assert_eq!(finish(&waiting)?.0, TurnStatus::Cancelled);
    assert_eq!(f.packets("session/new")?.len(), 3);
    assert_eq!(f.packets("session/cancel")?.len(), 1);
    assert_eq!(f.store.list()?.len(), 3);
    assert_ne!(inline_ids[0], inline_ids[1]);
    let row = f.store.read(&inline_ids[0])?;
    assert_eq!(row.origin(), Some(&f.context()));
    assert_eq!(row.turns[0].links[0].edit.as_deref(), Some("edit-1"));
    assert!(
        rt.start(
            Uuid::parse_str(&inline_ids[0])?,
            f.adapter.clone(),
            None,
            "edit".into(),
            f.context(),
            false
        )
        .is_err()
    );
    let followup = f.start(&f.runtime(), Some(&inline_ids[0]), "explain", false)?;
    assert_eq!(finish(&followup)?.0, TurnStatus::Complete);
    let updated = f.store.read(&inline_ids[0])?;
    assert_eq!(updated.turns.len(), 2);
    assert!(!updated.turns[1].inline);
    assert_eq!(updated.turns[0].session, updated.turns[1].session);
    assert_eq!(f.store.read(&inline_ids[1])?.turns.len(), 1);
    assert_eq!(f.store.read(&id)?.turns.len(), 1);
    Ok(())
}

#[test]
fn inline_asks_release_resumable_adapters_and_bound_live_only_sessions() -> Result<()> {
    let resumable = Fixture::new("load")?;
    let runtime = resumable.runtime();
    let ask = resumable.start(&runtime, None, "one", false)?;
    assert_eq!(finish(&ask)?.0, TurnStatus::Complete);
    assert!(runtime.idle.lock().unwrap().0.is_empty());
    let followup = resumable.start(&runtime, Some(&ask.id), "two", false)?;
    assert_eq!(finish(&followup)?.0, TurnStatus::Complete);
    assert_eq!(resumable.packets("session/load")?.len(), 1);

    let live = Fixture::new("live")?;
    let runtime = live.runtime();
    let mut ids = Vec::new();
    for _ in 0..=MAX_IDLE_ADAPTERS {
        let ask = live.start(&runtime, None, "one", false)?;
        assert_eq!(finish(&ask)?.0, TurnStatus::Complete);
        ids.push(ask.id.clone());
    }
    assert_eq!(runtime.idle.lock().unwrap().0.len(), MAX_IDLE_ADAPTERS);
    let recent = live.start(&runtime, ids.last().map(String::as_str), "two", false)?;
    assert_eq!(finish(&recent)?.0, TurnStatus::Complete);
    let old = live.start(&runtime, Some(&ids[0]), "two", false)?;
    assert!(matches!(finish(&old)?.0, TurnStatus::NeedsNewSession(_)));
    assert_eq!(live.packets("session/prompt")?.len(), MAX_IDLE_ADAPTERS + 2);
    Ok(())
}

#[test]
fn auth_confirmation_and_adapter_exit_never_retry_the_prompt() -> Result<()> {
    let f = Fixture::new("auth")?;
    let rt = f.runtime();
    let id = f.store.create("Auth", f.adapter.clone())?.id;
    let turn = f.start(&rt, Some(&id), "disconnect", false)?;
    assert!(
        matches!(finish(&turn)?.0, TurnStatus::Failed(ref message) if message.contains("closed its connection"))
    );
    assert_eq!(f.packets("authenticate")?.len(), 1);
    assert_eq!(f.packets("session/prompt")?.len(), 1);
    assert!(matches!(
        f.store.read(&id)?.turns[0].status,
        TurnStatus::Failed(_)
    ));
    Ok(())
}

#[test]
fn resume_capability_restores_thread_without_requesting_history() -> Result<()> {
    let f = Fixture::new("resume")?;
    let id = f.store.create("New thread", f.adapter.clone())?.id;
    for text in ["First line\nMore text", "next"] {
        let turn = f.start(&f.runtime(), Some(&id), text, false)?;
        assert_eq!(finish(&turn)?.0, TurnStatus::Complete);
    }
    assert_eq!(f.store.list()?[0].title, "First line");
    assert_eq!(f.packets("session/resume")?.len(), 1);
    assert!(f.packets("session/load")?.is_empty());
    Ok(())
}

#[test]
fn an_abandoned_scope_file_has_no_live_owner() -> Result<()> {
    use std::process::{Command, Stdio};
    // The supervisor kills a separate lock owner. This leaves both files on disk,
    // as a forced desktop exit would. The lock must become available immediately.
    let root = TempDir::new()?;
    let scope = root.path().join("scope");
    let id = Uuid::new_v4().to_string();
    let lease = scope.with_added_extension(format!("{id}.lock"));
    let mut child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "agent_runtime::tests::subprocess_owns_scope",
            "--nocapture",
            "--ignored",
        ])
        .env("TURBOBOOK_FIXTURE_SCOPE", &scope)
        .env("TURBOBOOK_FIXTURE_TURN", &id)
        .stdout(Stdio::piped())
        .spawn()?;
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    while !lines
        .next()
        .context("scope owner exited before taking its lock")??
        .contains("SCOPE IS ACTIVE")
    {}
    let probe = File::open(&lease)?;
    assert!(matches!(
        probe.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    child.kill()?;
    child.wait()?;
    assert!(scope.exists());
    probe.try_lock()?;
    Ok(())
}

#[test]
#[ignore = "started only by the scope ownership test"]
fn subprocess_owns_scope() -> Result<()> {
    let Some(path) = std::env::var_os("TURBOBOOK_FIXTURE_SCOPE") else {
        return Ok(());
    };
    let path = Path::new(&path);
    let turn = std::env::var("TURBOBOOK_FIXTURE_TURN")?;
    let _owner = TurnOwner::acquire(path, &turn)?;
    fs::write(path, "active")?;
    println!("SCOPE IS ACTIVE");
    loop {
        thread::park();
    }
}

#[test]
fn cancellation_works_when_the_adapter_stops_reading() -> Result<()> {
    let f = Fixture::new("stalled")?;
    let runtime = f.runtime();
    let id = f.store.create("Stalled input", f.adapter.clone())?.id;
    let turn = f.start(&runtime, Some(&id), &"data".repeat(256 * 1024), false)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while f.store.read(&id)?.session.is_none() {
        ensure!(Instant::now() < deadline, "adapter did not initialize");
        thread::sleep(Duration::from_millis(20));
    }
    turn.cancel()?;
    assert_eq!(finish(&turn)?.0, TurnStatus::Cancelled);
    Ok(())
}

#[test]
fn a_bound_path_can_receive_context_before_the_first_save() -> Result<()> {
    let f = Fixture::new("load")?;
    fs::remove_file(&f.book)?;
    assert!(f.context().validate(&f.store.project, true).is_ok());
    std::os::unix::fs::symlink("missing", &f.book)?;
    assert!(f.context().validate(&f.store.project, true).is_err());
    fs::remove_file(&f.book)?;
    fs::create_dir(&f.book)?;
    assert!(f.context().validate(&f.store.project, true).is_err());
    Ok(())
}
