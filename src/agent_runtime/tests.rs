use super::*;
use serde_json::Value;
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
};
use tempfile::TempDir;

#[cfg(test)]
type HookFn<'a> = Box<dyn FnMut() -> Result<()> + 'a>;
#[cfg(test)]
type SyncDirHook<'a> = Box<dyn FnMut(&File) -> std::io::Result<()> + 'a>;

#[cfg(test)]
#[derive(Default)]
struct TestHooks<'a> {
    after_recovery_load: Option<HookFn<'a>>,
    on_event_log_error: Option<HookFn<'a>>,
    before_repair: Option<HookFn<'a>>,
    after_display_primary_check: Option<HookFn<'a>>,
    sync_tombstone_dir: Option<SyncDirHook<'a>>,
}

#[cfg(test)]
impl storage::StorageHooks for TestHooks<'_> {
    fn after_recovery_load(&mut self) -> Result<()> {
        self.after_recovery_load.as_mut().map_or(Ok(()), |f| f())
    }
    fn on_event_log_error(&mut self) -> Result<()> {
        self.on_event_log_error.as_mut().map_or(Ok(()), |f| f())
    }
    fn before_repair(&mut self) -> Result<()> {
        self.before_repair.as_mut().map_or(Ok(()), |f| f())
    }
    fn after_display_primary_check(&mut self) -> Result<()> {
        self.after_display_primary_check
            .as_mut()
            .map_or(Ok(()), |f| f())
    }
    fn sync_tombstone_dir(&mut self, dir: &File) -> std::io::Result<()> {
        self.sync_tombstone_dir
            .as_mut()
            .map_or_else(|| dir.sync_all(), |f| f(dir))
    }
}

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
            cli: None,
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
            policy: None,
            notebook: Some(self.book.clone()),
            session: Some("kernel".into()),
            cell: Some("c1".into()),
            revision: Some(7),
            attachments: vec![Attachment {
                uri: "turbobook://cells/c1".into(),
                title: "Cell".into(),
                text: "x = 0".into(),
                session: None,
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
            TurnEvent::Finished(status) | TurnEvent::FinishedUnsaved { status, .. } => {
                return Ok((status, links));
            }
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

pub struct ReplySaveFailure {
    fixture: Fixture,
    pub thread: String,
}

impl ReplySaveFailure {
    pub fn new(block_recovery: bool) -> Result<Self> {
        let fixture = Fixture::new("live")?;
        let recovery = fixture._temp.path().join("state/reply-recovery");
        if block_recovery {
            fs::create_dir(&recovery)?;
            fs::set_permissions(&recovery, fs::Permissions::from_mode(0o500))?;
        }
        let runtime = fixture.runtime();
        let turn = fixture.start(&runtime, None, "unwritable history", false)?;
        assert_eq!(finish(&turn)?.0, TurnStatus::Complete);
        Ok(Self {
            fixture,
            thread: turn.id.clone(),
        })
    }

    pub fn store(&self) -> ThreadStore {
        self.fixture.store.clone()
    }

    pub fn project(&self) -> PathBuf {
        self.fixture.store.project.clone()
    }

    pub fn restore_recovery(&self) -> Result<()> {
        Ok(fs::set_permissions(
            self.fixture._temp.path().join("state/reply-recovery"),
            fs::Permissions::from_mode(0o700),
        )?)
    }

    pub fn reopen(&self) -> Result<ThreadStore> {
        ThreadStore::at(&self.project(), &self.fixture._temp.path().join("state"))
    }
}

impl Drop for ReplySaveFailure {
    fn drop(&mut self) {
        let _ = self.restore_recovery();
        let _ = fs::set_permissions(
            self.fixture.store.local_dir(),
            fs::Permissions::from_mode(0o700),
        );
    }
}

#[test]
fn managed_prompt_keeps_file_locations_on_the_host() -> Result<()> {
    let f = Fixture::new("load")?;
    let mut context = f.context();
    context.policy = Some(crate::guided::Policy::default());
    context.attachments[0].uri = url::Url::from_file_path(&f.book).unwrap().to_string();
    context.attachments[0].title = "book.tb".into();
    let turn = f.runtime().start(
        Uuid::new_v4(),
        f.adapter.clone(),
        None,
        "Explain".into(),
        context,
        false,
    )?;
    assert_eq!(finish(&turn)?.0, TurnStatus::Complete);
    let wire = f.packets("session/prompt")?;
    let prompt = wire[0]["params"]["prompt"].to_string();
    assert!(prompt.contains("x = 0") && prompt.contains("c1"));
    assert!(!prompt.contains("book.tb"));
    assert_eq!(
        f.store.read(&turn.id)?.turns[0].context.notebook.as_ref(),
        Some(&f.book)
    );
    Ok(())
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
        fs::metadata(f.store.local_dir().join(format!("{}.json", thread.id)))?.mode() & 0o077,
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
fn corrupted_history_does_not_hide_other_threads_or_change_completed_reply() -> Result<()> {
    let fixture = Fixture::new("live")?;
    let corrupt = fixture
        .store
        .create("Unreadable", fixture.adapter.clone())?;
    let intact = fixture.store.create("Intact", fixture.adapter.clone())?;
    fs::write(
        fixture
            .store
            .local_dir()
            .join(format!("{}.json", corrupt.id)),
        b"{",
    )?;
    let rows = fixture.store.list()?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, intact.id);

    let runtime = fixture.runtime();
    let turn = fixture.start(&runtime, Some(&intact.id), "broken history", false)?;
    assert!(matches!(turn.events.recv_blocking()?, TurnEvent::Text(_)));
    assert!(matches!(
        turn.events.recv_blocking()?,
        TurnEvent::HistoryWarning(HistoryWarning::ReadActions)
    ));
    assert_eq!(finish(&turn)?.0, TurnStatus::Complete);
    let saved = fixture.store.read(&intact.id)?;
    assert_eq!(saved.turns[0].status, TurnStatus::Complete);
    assert_eq!(saved.turns[0].response, "broken history");
    Ok(())
}

#[test]
fn failed_final_save_preserves_the_reply_when_a_follow_up_is_sent() -> Result<()> {
    let fixture = Fixture::new("live")?;
    let runtime = fixture.runtime();
    let turn = fixture.start(&runtime, None, "unwritable history", false)?;
    let events = [(); 3].map(|_| turn.events.recv_blocking());
    let rejected = fixture.start(&runtime, Some(&turn.id), "try while unwritable", false);
    fs::set_permissions(fixture.store.local_dir(), fs::Permissions::from_mode(0o700))?;
    assert!(matches!(events.as_slice(), [
        Ok(TurnEvent::Text(reply)),
        Ok(TurnEvent::HistoryWarning(HistoryWarning::RecoveredReply)),
        Ok(TurnEvent::Finished(TurnStatus::Complete)),
    ] if reply == "unwritable history"));
    assert!(rejected.is_err());
    let row = fixture.store.read_saved(&turn.id)?;
    assert_eq!(row.turns[0].status, TurnStatus::Running);
    let viewer = fixture.store.clone();
    let visible = viewer.read_latest(&turn.id)?;
    assert_eq!(visible.turns[0].status, TurnStatus::Complete);
    assert_eq!(visible.turns[0].response, "unwritable history");

    let follow_up = fixture.start(&runtime, Some(&turn.id), "follow-up", false)?;
    assert_eq!(finish(&follow_up)?.0, TurnStatus::Complete);
    let saved = viewer.read_saved(&turn.id)?;
    assert_eq!(saved.turns.len(), 2);
    assert_eq!(saved.turns[0].status, TurnStatus::Complete);
    assert_eq!(saved.turns[0].response, "unwritable history");
    assert_eq!(saved.turns[1].response, "follow-up");
    let prompts = fixture.packets("session/prompt")?;
    assert_eq!(prompts.len(), 2);
    assert_eq!(
        prompts[0]["params"]["prompt"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["text"],
        "unwritable history"
    );
    assert_eq!(
        prompts[1]["params"]["prompt"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["text"],
        "follow-up"
    );
    Ok(())
}

#[test]
fn reopen_displays_recovery_then_repairs_the_same_turn_without_replay() -> Result<()> {
    let f = Fixture::new("load")?;
    let state = f._temp.path().join("state");
    let runtime = f.runtime();
    let thread = f
        .store
        .create("Recovered conversation", f.adapter.clone())?;
    let first = f.start(&runtime, Some(&thread.id), "first", false)?;
    assert_eq!(finish(&first)?.0, TurnStatus::Complete);
    let reply = f.start(&runtime, Some(&thread.id), "unwritable history", false)?;
    assert_eq!(finish(&reply)?.0, TurnStatus::Complete);
    let expected = serde_json::to_value(f.store.read_latest(&thread.id)?)?;
    drop(runtime);

    let recovery = state
        .join("reply-recovery")
        .join(f.store.local_dir().file_name().unwrap())
        .join(format!("{}.json", thread.id));
    assert_eq!(fs::metadata(&recovery)?.mode() & 0o777, 0o600);
    assert_eq!(
        fs::metadata(recovery.parent().unwrap())?.mode() & 0o777,
        0o700
    );
    let reopen = || ThreadStore::at(&f.store.project, &state);
    let reopened = reopen()?;
    assert!(!reopened.has_unprotected_replies());
    assert_eq!(serde_json::to_value(&reopened.list()?[0])?, expected);
    assert_eq!(
        reopened.read_saved(&thread.id)?.turns[1].status,
        TurnStatus::Running
    );

    fs::set_permissions(f.store.local_dir(), fs::Permissions::from_mode(0o700))?;
    let repaired = reopen()?;
    assert_eq!(serde_json::to_value(&repaired.list()?[0])?, expected);
    assert_eq!(
        serde_json::to_value(repaired.read_saved(&thread.id)?)?,
        expected
    );
    assert!(!recovery.try_exists()?);
    assert_eq!(f.packets("session/prompt")?.len(), 2);
    repaired.delete(&thread.id)?;
    assert!(reopen()?.list()?.is_empty());
    Ok(())
}

#[test]
fn memory_only_reply_keeps_the_lease_until_either_save_path_works() -> Result<()> {
    for restore_primary in [false, true] {
        let f = Fixture::new("live")?;
        let state = f._temp.path().join("state");
        let root = state.join("reply-recovery");
        fs::create_dir(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o500))?;
        let rt = f.runtime();
        let turn = f.start(&rt, None, "unwritable history", false)?;
        assert_eq!(finish(&turn)?.0, TurnStatus::Complete);
        assert!(f.store.has_unprotected_replies());
        assert_eq!(f.store.unprotected_replies(), ["unwritable history"]);
        assert!(f.store.protect_replies().is_err());

        let independent = ThreadStore::at(&f.store.project, &state)?;
        assert!(independent.lock(&turn.id).is_err());
        assert_eq!(
            f.store.read_latest(&turn.id)?.turns[0].status,
            TurnStatus::Complete
        );
        assert_eq!(
            independent.read_saved(&turn.id)?.turns[0].status,
            TurnStatus::Running
        );

        let writable: &Path = if restore_primary {
            f.store.local_dir()
        } else {
            &root
        };
        fs::set_permissions(writable, fs::Permissions::from_mode(0o700))?;
        f.store.protect_replies()?;
        assert!(!f.store.has_unprotected_replies());
        let recovered = independent.list()?;
        assert_eq!(recovered[0].turns.len(), 1);
        assert_eq!(recovered[0].turns[0].id, turn.id);
        assert_eq!(recovered[0].turns[0].response, "unwritable history");
        assert_eq!(recovered[0].turns[0].status, TurnStatus::Complete);
        assert_eq!(f.packets("session/prompt")?.len(), 1);
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        fs::set_permissions(f.store.local_dir(), fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[test]
fn readonly_recovery_cleanup_preserves_follow_ups_and_prevents_deleted_threads_from_returning()
-> Result<()> {
    let f = Fixture::new("load")?;
    let rt = f.runtime();
    let turn = f.start(&rt, None, "unwritable history", false)?;
    assert_eq!(finish(&turn)?.0, TurnStatus::Complete);
    let sidecar_dir = f
        ._temp
        .path()
        .join("state/reply-recovery")
        .join(f.store.local_dir().file_name().unwrap());
    fs::set_permissions(&sidecar_dir, fs::Permissions::from_mode(0o500))?;
    fs::set_permissions(f.store.local_dir(), fs::Permissions::from_mode(0o700))?;
    let follow_up = f.start(&rt, Some(&turn.id), "next message", false)?;
    assert_eq!(finish(&follow_up)?.0, TurnStatus::Complete);
    let visible = f.store.read_latest(&turn.id)?;
    assert_eq!(visible.turns[0].response, "unwritable history");
    assert_eq!(visible.turns[1].response, "next message");
    assert!(f.store.delete(&turn.id).is_err());
    // Durable deletion tombstone prevents the deleted thread from returning even
    // while the recovery directory is read-only.
    assert!(f.store.list()?.is_empty());
    fs::set_permissions(&sidecar_dir, fs::Permissions::from_mode(0o700))?;
    f.store.delete(&turn.id)?;
    assert!(!sidecar_dir.join(format!("{}.json", turn.id)).exists());
    assert!(f.store.list()?.is_empty());
    Ok(())
}

#[test]
fn healthy_history_works_when_the_optional_recovery_directory_is_unavailable() -> Result<()> {
    let f = Fixture::new("load")?;
    let root = f._temp.path().join("state/reply-recovery");
    fs::write(&root, "blocked")?;
    let rt = f.runtime();
    let thread = f.store.create("Ordinary thread", f.adapter.clone())?;
    let turn = f.start(&rt, Some(&thread.id), "healthy reply", false)?;
    assert_eq!(finish(&turn)?.0, TurnStatus::Complete);
    assert_eq!(f.store.list()?[0].turns[0].response, "healthy reply");
    f.store.rename(&thread.id, "Renamed")?;
    // Deleting must not treat NotADirectory on reply-recovery as proof of absence.
    let blocked_delete = f
        .store
        .delete(&thread.id)
        .expect_err("delete must propagate NotADirectory when reply-recovery is blocked");
    assert!(
        blocked_delete.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotADirectory)
        }),
        "expected NotADirectory, got: {blocked_delete:#}"
    );
    fs::remove_file(&root)?;
    f.store.delete(&thread.id)?;
    assert!(f.store.list()?.is_empty());
    Ok(())
}

#[test]
fn thread_changes_respect_a_live_reply_and_persist_across_store_instances() -> Result<()> {
    let fixture = Fixture::new("live")?;
    let other = fixture.store.clone();
    let id = fixture
        .store
        .create("New thread", fixture.adapter.clone())?
        .id;
    other.rename(&id, "  Test results  ")?;
    let runtime = fixture.runtime();
    let waiting = fixture.start(&runtime, Some(&id), "permission", false)?;
    assert!(matches!(
        waiting.events.recv_blocking()?,
        TurnEvent::Permission { .. }
    ));
    assert!(other.rename(&id, "Cannot change yet").is_err());
    assert!(other.delete(&id).is_err());
    assert_eq!(fixture.store.read(&id)?.title, "Test results");
    waiting.cancel()?;
    assert_eq!(finish(&waiting)?.0, TurnStatus::Cancelled);
    assert_eq!(other.rename(&id, "New thread")?.title, "New thread");
    assert!(fixture.store.read(&id)?.title_custom);
    runtime.delete(&id)?;
    assert!(other.list()?.is_empty());
    assert!(
        fixture
            .start(&runtime, Some(&id), "follow-up", false)
            .is_err()
    );
    assert!(runtime.idle.lock().unwrap().0.is_empty());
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
    assert!(f.context().validate(&f.store.project, true, None).is_ok());
    std::os::unix::fs::symlink("missing", &f.book)?;
    assert!(f.context().validate(&f.store.project, true, None).is_err());
    fs::remove_file(&f.book)?;
    fs::create_dir(&f.book)?;
    assert!(f.context().validate(&f.store.project, true, None).is_err());
    Ok(())
}

#[test]
fn unknown_auth_method_types_map_to_agent_while_filtering_env_and_terminal() -> Result<()> {
    let f = Fixture::new("auth_types")?;
    let rt = f.runtime();
    let id = f.store.create("Auth Types", f.adapter.clone())?.id;
    let turn = f.start(&rt, Some(&id), "extra-updates", false)?;
    let (request_id, options) = match turn.events.recv_blocking()? {
        TurnEvent::Permission {
            request_id,
            options,
            ..
        } => (request_id, options),
        other => anyhow::bail!("expected auth permission prompt, got {other:?}"),
    };
    assert_eq!(
        options,
        vec![
            ("custom-agent".into(), "Custom SSO".into()),
            ("std-agent".into(), "Agent login".into()),
            ("legacy-agent".into(), "Legacy login".into()),
        ]
    );
    // Select the auth method whose wire `"type"` was an unrecognized `"oauth_pkce"`.
    turn.answer(&request_id, Some("custom-agent"))?;
    assert_eq!(finish(&turn)?.0, TurnStatus::Complete);
    let auth_packets = f.packets("authenticate")?;
    assert_eq!(auth_packets.len(), 1);
    assert_eq!(auth_packets[0]["params"]["methodId"], "custom-agent");
    assert_eq!(f.store.read(&id)?.turns[0].response, "extra-updates");
    Ok(())
}

#[test]
fn permission_denial_sends_cancelled_outcome_and_extra_fields_are_tolerated() -> Result<()> {
    let f = Fixture::new("load")?;
    let rt = f.runtime();
    let id = f.store.create("Deny permission", f.adapter.clone())?.id;
    let turn = f.start(&rt, Some(&id), "permission", false)?;
    let request_id = match turn.events.recv_blocking()? {
        TurnEvent::Permission {
            request_id,
            title,
            options,
        } => {
            assert_eq!(title, "Read fixture");
            assert_eq!(options, vec![("one".into(), "Allow once".into())]);
            request_id
        }
        other => anyhow::bail!("expected tool permission prompt, got {other:?}"),
    };
    turn.answer(&request_id, None)?;
    assert_eq!(finish(&turn)?.0, TurnStatus::Complete);
    assert_eq!(f.store.read(&id)?.turns[0].response, "denied");
    let wire: Vec<Value> = fs::read_to_string(f.store.project.join("wire.jsonl"))?
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<std::result::Result<_, _>>()?;
    assert!(wire.iter().any(|packet| {
        packet.get("id") == Some(&Value::String("approval".into()))
            && packet["result"]["outcome"]["outcome"] == "cancelled"
    }));
    Ok(())
}

#[test]
fn cancellation_during_auth_prompt_stops_before_authenticating() -> Result<()> {
    let f = Fixture::new("auth_types")?;
    let rt = f.runtime();
    let id = f.store.create("Cancel Auth", f.adapter.clone())?.id;
    let turn = f.start(&rt, Some(&id), "hello", false)?;
    assert!(matches!(
        turn.events.recv_blocking()?,
        TurnEvent::Permission { .. }
    ));
    turn.cancel()?;
    assert_eq!(finish(&turn)?.0, TurnStatus::Cancelled);
    assert!(f.packets("authenticate")?.is_empty());
    assert!(f.packets("session/prompt")?.is_empty());
    Ok(())
}

#[test]
fn cli_ask_exposes_only_shared_text_and_can_resume_without_its_process() -> Result<()> {
    let f = Fixture::new("load")?;
    let exe = f._temp.path().join("claude");
    fs::write(
        &exe,
        r#"#!/usr/bin/env python3
import json
import sys
text = sys.stdin.read()
sys.stdout.write(json.dumps({"type":"result","subtype":"success","is_error":False,"result":text}) + "\n")
"#,
    )?;
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700))?;
    let adapter = AdapterConfig {
        cli: Some(CliAgent::Claude),
        executable: exe,
        arguments: vec![],
    };
    let mut context = f.context();
    context.policy = Some(crate::guided::Policy::default());
    context.attachments[0].uri = url::Url::from_file_path(&f.book).unwrap().to_string();
    let first = f.runtime().start(
        Uuid::new_v4(),
        adapter.clone(),
        None,
        "Previous question".into(),
        context.clone(),
        false,
    )?;
    assert_eq!(finish(&first)?.0, TurnStatus::Complete);
    let reply = &f.store.read(&first.id)?.turns[0].response;
    assert!(
        reply.contains("x = 0") && !reply.contains("book.tb") && !reply.contains("propose_cells")
    );
    for fresh in [false, true] {
        let next = f.runtime().start(
            Uuid::new_v4(),
            adapter.clone(),
            Some(first.id.clone()),
            "Next question".into(),
            context.clone(),
            fresh,
        )?;
        assert_eq!(finish(&next)?.0, TurnStatus::Complete);
        let row = f.store.read(&first.id)?;
        assert_eq!(
            row.turns
                .last()
                .unwrap()
                .response
                .contains("Previous question"),
            !fresh
        );
    }
    Ok(())
}

#[test]
fn cli_rejects_experiment_requests_in_live_and_cancels_a_slow_model() -> Result<()> {
    let f = Fixture::new("load")?;
    let exe = f._temp.path().join("codex");
    let mut context = f.context();
    context.policy = Some(crate::guided::Policy {
        mode: crate::guided::Mode::Live,
        live_turbo: true,
        explore_turbo: true,
    });
    fs::write(&exe, include_str!("cli/codex_fixture.py"))?;
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700))?;
    let adapter = AdapterConfig {
        cli: Some(CliAgent::Codex),
        executable: exe.clone(),
        arguments: vec![],
    };
    let start = |prompt: &str| {
        f.runtime().start(
            Uuid::new_v4(),
            adapter.clone(),
            None,
            prompt.into(),
            context.clone(),
            false,
        )
    };
    let denied = start("outside mode")?;
    let (status, links) = finish(&denied)?;
    assert!(
        matches!(status, TurnStatus::Failed(reason) if reason.contains("outside the selected mode"))
    );
    assert!(links.is_empty());
    let slow = start("slow reply")?;
    // The only event before a validated operation is the phase, even for a slow CLI.
    assert!(matches!(
        slow.events.recv_blocking()?,
        TurnEvent::Provider {
            phase: ProviderPhase::Preparing { step: 1 },
            ..
        }
    ));
    let deadline = Instant::now() + Duration::from_secs(4);
    while !exe.with_extension("started").try_exists()? {
        ensure!(Instant::now() < deadline, "CLI did not start");
        thread::sleep(Duration::from_millis(10));
    }
    slow.cancel()?;
    assert_eq!(finish(&slow)?.0, TurnStatus::Cancelled);
    assert!(Instant::now() < deadline);
    Ok(())
}

#[test]
fn conversation_fork_copies_completed_text_through_the_selected_reply_only() -> Result<()> {
    let fixture = Fixture::new("load")?;
    let runtime = fixture.runtime();
    let first = fixture.start(&runtime, None, "edit", false)?;
    assert_eq!(finish(&first)?.0, TurnStatus::Complete);
    let source = first.id.clone();
    let selected = fixture.start(&runtime, Some(&source), "selected", false)?;
    assert_eq!(finish(&selected)?.0, TurnStatus::Complete);
    let later = fixture.start(&runtime, Some(&source), "private later message", false)?;
    assert_eq!(finish(&later)?.0, TurnStatus::Complete);
    let mut parent = fixture.store.read_latest(&source)?;
    parent.turns[0].context.policy = Some(crate::guided::Policy {
        mode: crate::guided::Mode::Live,
        live_turbo: true,
        explore_turbo: true,
    });
    parent.turns[2].status = TurnStatus::Cancelled;
    fixture.store.save(&parent)?;
    let mut agent = fixture.adapter.clone();
    agent.arguments[1] = "resume".into();
    let request = |turn: &str, approved| ConversationFork {
        thread: source.clone(),
        through_turn: turn.into(),
        branch: "branch-a".into(),
        agent: agent.clone(),
        confirm_provider_change: approved,
    };
    assert!(fixture.store.fork(request(&selected.id, false)).is_err());
    assert!(fixture.store.fork(request(&later.id, true)).is_err());
    let fork = fixture.store.fork(request(&selected.id, true))?;
    let child = fixture.store.read_latest(&fork.id)?;
    assert_ne!(child.id, source);
    assert_eq!(child.notebook_branch(), Some("branch-a"));
    assert_eq!(child.agent, agent);
    assert_eq!(child.session, None);
    assert_eq!(child.turns.len(), 2);
    for (copy, original) in child.turns.iter().zip(&parent.turns) {
        assert_ne!(copy.id, original.id);
        assert_eq!(copy.prompt, original.prompt);
        assert_eq!(copy.response, original.response);
        assert_eq!(copy.context, TurnContext::default());
        assert!(copy.actor.is_empty() && copy.activity.is_empty() && copy.links.is_empty());
        assert!(copy.scope.is_none() && copy.session.is_none() && !copy.inline);
    }
    assert!(
        runtime
            .start(
                Uuid::new_v4(),
                agent,
                Some(child.id),
                "wrong session".into(),
                fixture.context(),
                false
            )
            .is_err()
    );
    assert_eq!(json!(fixture.store.read_latest(&source)?), json!(parent));
    Ok(())
}

struct MockSession {
    id: String,
    socket: PathBuf,
    stop: Arc<std::sync::atomic::AtomicBool>,
    calls: Arc<Mutex<Vec<(String, crate::protocol::Request)>>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl MockSession {
    fn start(
        handler: impl Fn(&str, &crate::protocol::Request) -> crate::protocol::Reply
        + Send
        + Sync
        + 'static,
    ) -> Result<Self> {
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        let id = Uuid::new_v4().simple().to_string();
        let root = crate::client::root()?;
        let socket = crate::client::session_socket(&root, &id);
        let listener = UnixListener::bind(&socket)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let calls_log = calls.clone();
        let thread = thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else { break };
                let mut reader = BufReader::new(match stream.try_clone() {
                    Ok(clone) => clone,
                    Err(_) => continue,
                });
                let Ok(Some(env)) =
                    crate::client::receive::<crate::protocol::Envelope>(&mut reader)
                else {
                    continue;
                };
                calls_log
                    .lock()
                    .unwrap()
                    .push((env.actor.clone(), env.request.clone()));
                let reply = handler(&env.actor, &env.request);
                let _ = crate::client::send(&mut stream, &reply);
            }
        });
        Ok(Self {
            id,
            socket,
            stop,
            calls,
            thread: Some(thread),
        })
    }

    fn recorded(&self) -> Vec<(String, crate::protocol::Request)> {
        self.calls.lock().unwrap().clone()
    }
}

impl Drop for MockSession {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = std::os::unix::net::UnixStream::connect(&self.socket);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.socket);
    }
}

fn write_event_log(events_dir: &Path, turn_id: &str, events: &[TurnEvent]) -> Result<PathBuf> {
    use std::io::Write as _;
    crate::storage::private_dir(events_dir)?;
    let path = events_dir.join(format!("{turn_id}.jsonl"));
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&path)?;
    for event in events {
        file.write_all(&crate::client::encode(event)?)?;
    }
    file.sync_all()?;
    if events.iter().any(|e| matches!(e, TurnEvent::Finished(_))) {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        event_log::publish_done_marker_in(events_dir, turn_id, now_ms)?;
    }
    Ok(path)
}

#[test]
fn hosted_event_spool_recovers_completed_turn_and_cleans_up_logs() -> Result<()> {
    let f = Fixture::new("live")?;
    let state = f._temp.path().join("state");
    let events_dir = state.join("agent-events");
    let mut thread = f.store.create("Hosted recovery", f.adapter.clone())?;
    let first_turn = Uuid::new_v4().to_string();
    let second_turn = Uuid::new_v4().to_string();
    let link = NotebookLink {
        notebook: Some(f.book.clone()),
        session: "sess".into(),
        cell: Some("c1".into()),
        revision: Some(1),
        edit: None,
        run: None,
        interactive_chart: None,
    };
    thread.turns.push(TurnRecord {
        id: first_turn.clone(),
        actor: "agent:test".into(),
        prompt: "earlier".into(),
        response: "earlier reply".into(),
        inline: false,
        activity: vec![],
        links: vec![],
        context: f.context(),
        status: TurnStatus::Complete,
        scope: None,
        pending_cancel: false,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    thread.turns.push(TurnRecord {
        id: second_turn.clone(),
        actor: "agent:test".into(),
        prompt: "recover me".into(),
        response: String::new(),
        inline: false,
        activity: vec![],
        links: vec![],
        context: f.context(),
        status: TurnStatus::Running,
        scope: None,
        pending_cancel: false,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    f.store.save(&thread)?;

    let first_log = write_event_log(
        &events_dir,
        &first_turn,
        &[
            TurnEvent::Text("earlier reply".into()),
            TurnEvent::Finished(TurnStatus::Complete),
        ],
    )?;
    let second_log = write_event_log(
        &events_dir,
        &second_turn,
        &[
            TurnEvent::Text("recovered ".into()),
            TurnEvent::Text("from spool".into()),
            TurnEvent::Activity("inspect_runtime · Completed".into()),
            TurnEvent::Link(link.clone()),
            TurnEvent::Finished(TurnStatus::Complete),
        ],
    )?;

    // Both primary thread history and reply-recovery are unwritable.
    let recovery_root = state.join("reply-recovery");
    fs::create_dir_all(&recovery_root)?;
    fs::set_permissions(&recovery_root, fs::Permissions::from_mode(0o500))?;
    fs::set_permissions(f.store.local_dir(), fs::Permissions::from_mode(0o500))?;

    let latest = f.store.read_latest(&thread.id)?;
    assert_eq!(latest.turns[1].status, TurnStatus::Complete);
    assert_eq!(latest.turns[1].response, "recovered from spool");
    assert_eq!(latest.turns[1].activity, ["inspect_runtime · Completed"]);
    assert_eq!(latest.turns[1].links, std::slice::from_ref(&link));

    let listed = f.store.list()?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].turns[1].status, TurnStatus::Complete);
    assert_eq!(listed[0].turns[1].response, "recovered from spool");
    // Event logs are preserved while primary history is still read-only.
    assert!(second_log.exists());

    // Restore permissions: list() repairs primary history while preserving ALL
    // completed turn logs within the 60s grace window.
    fs::set_permissions(f.store.local_dir(), fs::Permissions::from_mode(0o700))?;
    fs::set_permissions(&recovery_root, fs::Permissions::from_mode(0o700))?;
    let repaired = f.store.list()?;
    assert_eq!(repaired[0].turns[1].status, TurnStatus::Complete);
    let saved = f.store.read_saved(&thread.id)?;
    assert_eq!(saved.turns[1].status, TurnStatus::Complete);
    assert_eq!(saved.turns[1].response, "recovered from spool");
    assert!(first_log.exists());
    assert!(second_log.exists());

    // An event log without a durable terminal Finished event must NOT be pruned
    // even when grace == Duration::ZERO.
    let unfinished_turn = Uuid::new_v4().to_string();
    let unfinished_log = write_event_log(
        &events_dir,
        &unfinished_turn,
        &[TurnEvent::Text("still writing".into())],
    )?;
    let mut with_unfinished = saved.clone();
    with_unfinished.turns.push(TurnRecord {
        id: unfinished_turn,
        actor: "agent:test".into(),
        prompt: "unfinished".into(),
        response: String::new(),
        inline: false,
        activity: vec![],
        links: vec![],
        context: f.context(),
        status: TurnStatus::Complete,
        scope: None,
        pending_cancel: false,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    f.store
        .prune_finished_events(&with_unfinished, Duration::ZERO);
    assert!(!first_log.exists());
    assert!(!second_log.exists());
    assert!(unfinished_log.exists());
    let _ = fs::remove_file(&unfinished_log);

    // Re-create a spool log and ensure delete() removes all associated event logs.
    let recreated = write_event_log(
        &events_dir,
        &second_turn,
        &[TurnEvent::Finished(TurnStatus::Complete)],
    )?;
    assert!(recreated.exists());
    f.store.delete(&thread.id)?;
    assert!(!recreated.exists());
    assert!(f.store.list()?.is_empty());
    Ok(())
}

#[test]
fn abandoned_managed_turn_cancels_session_turn_but_recovered_spool_does_not() -> Result<()> {
    let session = MockSession::start(|_, _| crate::protocol::Reply::Ok)?;
    let f = Fixture::new("live")?;
    let state = f._temp.path().join("state");
    let events_dir = state.join("agent-events");

    let make_managed_turn = |turn_id: &str| {
        let mut context = f.context();
        context.session = Some(session.id.clone());
        context.policy = Some(crate::guided::Policy {
            mode: crate::guided::Mode::Explore,
            ..Default::default()
        });
        TurnRecord {
            id: turn_id.into(),
            actor: "agent:crash-test@codex".into(),
            prompt: "Explore".into(),
            response: String::new(),
            inline: false,
            activity: vec![],
            links: vec![],
            context,
            status: TurnStatus::Running,
            scope: None,
            pending_cancel: false,
            session: None,
            inherited: false,
            notebook_branch: None,
        }
    };

    // Case 1: Completed turn in agent-events spool must NOT send EndAgentTurn(cancel: true).
    let mut completed_thread = f.store.create("Completed proposal", f.adapter.clone())?;
    let completed_turn_id = Uuid::new_v4().to_string();
    completed_thread
        .turns
        .push(make_managed_turn(&completed_turn_id));
    f.store.save(&completed_thread)?;
    write_event_log(
        &events_dir,
        &completed_turn_id,
        &[
            TurnEvent::Text("Proposed cells.".into()),
            TurnEvent::Finished(TurnStatus::Complete),
        ],
    )?;
    let recovered = f.store.read(&completed_thread.id)?;
    assert_eq!(recovered.turns[0].status, TurnStatus::Complete);
    assert!(session.recorded().is_empty());

    // Case 2: Truly abandoned Running turn (no Finished in spool) sends EndAgentTurn(cancel: true).
    let mut crashed_thread = f.store.create("Crashed worker", f.adapter.clone())?;
    let crashed_turn_id = Uuid::new_v4().to_string();
    crashed_thread
        .turns
        .push(make_managed_turn(&crashed_turn_id));
    f.store.save(&crashed_thread)?;
    let abandoned = f.store.read(&crashed_thread.id)?;
    assert!(matches!(abandoned.turns[0].status, TurnStatus::Failed(_)));
    let calls = session.recorded();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "agent:crash-test@codex");
    assert_eq!(
        calls[0].1,
        crate::protocol::Request::EndAgentTurn {
            turn: crashed_turn_id,
            cancel: true,
        }
    );
    Ok(())
}

#[test]
fn malformed_receipt_jsonl_preserves_valid_links_and_allows_recovery_and_delete() -> Result<()> {
    let f = Fixture::new("live")?;
    let mut thread = f.store.create("Damaged receipts", f.adapter.clone())?;
    let turn_id = Uuid::new_v4().to_string();
    let scope = f._temp.path().join("scope.json");
    fs::write(&scope, "{}")?;
    let receipts = scope.with_added_extension(format!("{turn_id}.jsonl"));
    let first_link = json!({
        "notebook": f.book, "session": "s1", "cell": "c1", "revision": 1
    });
    let second_link = json!({
        "notebook": f.book, "session": "s1", "cell": "c2", "revision": 2
    });
    fs::write(
        &receipts,
        format!("{first_link}\n{{\"session\":\n{second_link}\n"),
    )?;
    thread.turns.push(TurnRecord {
        id: turn_id.clone(),
        actor: "agent:test".into(),
        prompt: "Inspect".into(),
        response: String::new(),
        inline: false,
        activity: vec![],
        links: vec![],
        context: f.context(),
        status: TurnStatus::Running,
        scope: Some(scope.clone()),
        pending_cancel: false,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    f.store.save(&thread)?;

    let recovered = f.store.read(&thread.id)?;
    assert!(matches!(recovered.turns[0].status, TurnStatus::Failed(_)));
    let cells: Vec<_> = recovered.turns[0]
        .links
        .iter()
        .filter_map(|link| link.cell.as_deref())
        .collect();
    assert_eq!(cells, vec!["c1", "c2"]);

    // A damaged receipt file on a Running turn must not prevent deleting the thread.
    let mut deletable = f.store.create("Deletable damaged", f.adapter.clone())?;
    let del_turn_id = Uuid::new_v4().to_string();
    let del_scope = f._temp.path().join("del-scope.json");
    fs::write(&del_scope, "{}")?;
    fs::write(
        del_scope.with_added_extension(format!("{del_turn_id}.jsonl")),
        "not json at all\n",
    )?;
    deletable.turns.push(TurnRecord {
        id: del_turn_id.clone(),
        actor: "agent:test".into(),
        prompt: "Delete me".into(),
        response: String::new(),
        inline: false,
        activity: vec![],
        links: vec![],
        context: f.context(),
        status: TurnStatus::Running,
        scope: Some(del_scope),
        pending_cancel: false,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    f.store.save(&deletable)?;
    let log = write_event_log(
        &f._temp.path().join("state/agent-events"),
        &del_turn_id,
        &[TurnEvent::Text("partial".into())],
    )?;
    f.store.delete(&deletable.id)?;
    assert!(!log.exists());
    assert!(f.store.read_saved(&deletable.id).is_err());
    Ok(())
}

#[test]
fn cli_agent_step_16_proposal_summarizes_and_errors_respect_rejections() -> Result<()> {
    use crate::guided::{Decision, Mode, Policy, Review};
    use crate::protocol::{Reply, Request};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mode_flag = Arc::new(Mutex::new("step16".to_owned()));
    let mode_for_server = mode_flag.clone();
    let review_counter = Arc::new(AtomicUsize::new(0));
    let review_counter_server = review_counter.clone();
    let session = MockSession::start(move |actor, request| match request {
        Request::Explore { .. } => Reply::Exploration(json!({"variables": []})),
        Request::Branch { .. } => Reply::Branch(Box::new(crate::branches::BranchState {
            current: "main".into(),
            branches: vec![],
            checkpoints: vec![],
            marks: Default::default(),
            opened: None,
            comparison: None,
            kept: vec![],
            running: None,
            queue: vec![],
            used_bytes: 0,
            budget_bytes: 0,
            notice: None,
        })),
        Request::SubmitReview { item } => {
            let current = mode_for_server.lock().unwrap().clone();
            if current == "recoverable" {
                return Reply::Error {
                    code: "not_found".into(),
                    message: "variable missing_df not found".into(),
                    cause: None,
                };
            }
            let id = format!(
                "rev-{}",
                review_counter_server.fetch_add(1, Ordering::SeqCst)
            );
            let decision = if current == "reject" {
                Some(Decision::Reject)
            } else {
                None
            };
            Reply::Review(Review {
                id,
                actor: actor.to_owned(),
                item: item.clone(),
                decision,
                runs: vec![],
                cells: vec![],
            })
        }
        Request::EndAgentTurn { .. } => Reply::Ok,
        _ => Reply::Ok,
    })?;

    let f = Fixture::new("live")?;
    let exe = f._temp.path().join("claude");
    let count_file = f._temp.path().join("calls.txt");
    fs::write(
        &exe,
        format!(
            r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path
prompt = sys.stdin.read()
counter = Path({:?})
calls = int(counter.read_text()) if counter.exists() else 0
counter.write_text(str(calls + 1))

def reply(text):
    sys.stdout.write(json.dumps({{"type":"result","subtype":"success","is_error":False,"result":text}}) + "\n")

if prompt.startswith("The notebook has received your proposal."):
    assert "awaiting_user" in prompt
    reply("Step 16 proposal summarized cleanly.")
elif "SCENARIO:STEP16" in prompt:
    done = prompt.count("Completed operation:")
    if done < 15:
        reply(json.dumps({{"kind":"tool","name":"inspect_runtime","arguments":{{}}}}))
    else:
        reply(json.dumps({{"kind":"tool","name":"propose_cells","arguments":{{"request_id":"p16","cells":[{{"source":"x = 16"}}]}}}}))
elif "SCENARIO:RECOVERABLE" in prompt:
    if "Failed operation:" in prompt and "missing_df" in prompt:
        reply(json.dumps({{"kind":"answer","text":"Recovered after missing_df error."}}))
    else:
        reply(json.dumps({{"kind":"tool","name":"inspect_variable","arguments":{{"name":"missing_df","request_id":"v1"}}}}))
elif "SCENARIO:REJECT" in prompt:
    reply(json.dumps({{"kind":"tool","name":"inspect_variable","arguments":{{"name":"secret","request_id":"r1"}}}}))
"#,
            count_file.display().to_string()
        ),
    )?;
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700))?;
    let adapter = AdapterConfig {
        cli: Some(CliAgent::Claude),
        executable: exe,
        arguments: vec![],
    };
    let mut context = f.context();
    context.session = Some(session.id.clone());
    context.cell = None;
    context.revision = None;
    context.policy = Some(Policy {
        mode: Mode::Explore,
        ..Default::default()
    });

    // 1. Proposing cells on step 16 runs a separate Summarizing pass and completes cleanly.
    let turn = f.runtime().start(
        Uuid::new_v4(),
        adapter.clone(),
        None,
        "SCENARIO:STEP16".into(),
        context.clone(),
        false,
    )?;
    let mut saw_summarizing = false;
    let status = loop {
        match turn.events.recv_blocking()? {
            TurnEvent::Provider {
                phase: ProviderPhase::Summarizing,
                ..
            } => saw_summarizing = true,
            TurnEvent::Finished(status) => break status,
            _ => {}
        }
    };
    assert_eq!(status, TurnStatus::Complete);
    assert!(saw_summarizing);
    assert_eq!(
        f.store.read(&turn.id)?.turns[0].response,
        "Step 16 proposal summarized cleanly."
    );

    // 2. Recoverable tool error feeds back into the loop and allows recovery on the next step.
    *mode_flag.lock().unwrap() = "recoverable".into();
    let recovered = f.runtime().start(
        Uuid::new_v4(),
        adapter.clone(),
        None,
        "SCENARIO:RECOVERABLE".into(),
        context.clone(),
        false,
    )?;
    assert_eq!(finish(&recovered)?.0, TurnStatus::Complete);
    let saved = f.store.read(&recovered.id)?;
    assert!(
        saved.turns[0]
            .activity
            .iter()
            .any(|item| item == "inspect_variable · Failed")
    );
    assert_eq!(saved.turns[0].response, "Recovered after missing_df error.");

    // 3. Explicit user rejection aborts immediately and never retries.
    *mode_flag.lock().unwrap() = "reject".into();
    fs::write(&count_file, "0")?;
    let rejected = f.runtime().start(
        Uuid::new_v4(),
        adapter,
        None,
        "SCENARIO:REJECT".into(),
        context,
        false,
    )?;
    let (status, _) = finish(&rejected)?;
    assert!(matches!(status, TurnStatus::Failed(reason) if reason.contains("declined")));
    assert_eq!(fs::read_to_string(&count_file)?.trim(), "1");
    Ok(())
}

#[test]
fn transient_event_log_read_error_retains_running_turn_and_retries_recovery() -> Result<()> {
    let session = MockSession::start(|_, _| crate::protocol::Reply::Ok)?;
    let f = Fixture::new("live")?;
    let state = f._temp.path().join("state");
    let events_dir = state.join("agent-events");
    let scope = f._temp.path().join("scope.json");
    fs::write(&scope, "{}")?;

    let mut thread = f.store.create("Transient IO", f.adapter.clone())?;
    let turn_id = Uuid::new_v4().to_string();
    let mut context = f.context();
    context.session = Some(session.id.clone());
    context.policy = Some(crate::guided::Policy {
        mode: crate::guided::Mode::Explore,
        ..Default::default()
    });
    thread.turns.push(TurnRecord {
        id: turn_id.clone(),
        actor: "agent:io-test@codex".into(),
        prompt: "Compute".into(),
        response: String::new(),
        inline: false,
        activity: vec![],
        links: vec![],
        context,
        status: TurnStatus::Running,
        scope: Some(scope.clone()),
        pending_cancel: false,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    f.store.save(&thread)?;
    let log_path = write_event_log(
        &events_dir,
        &turn_id,
        &[
            TurnEvent::Text("completed reply".into()),
            TurnEvent::Finished(TurnStatus::Complete),
        ],
    )?;

    // Simulate a temporary I/O read failure on the event log.
    fs::set_permissions(&log_path, fs::Permissions::from_mode(0o000))?;
    assert!(event_log::recover_turn_from_log(&events_dir, &turn_id).is_err());
    assert!(f.store.read_locked(&thread.id).is_err());
    let listed = f.store.list()?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].turns[0].status, TurnStatus::Running);
    assert_eq!(
        f.store.read_saved(&thread.id)?.turns[0].status,
        TurnStatus::Running
    );
    assert!(scope.exists());
    assert!(log_path.exists());
    assert!(session.recorded().is_empty());

    // Once the event log becomes readable again, recovery succeeds cleanly.
    fs::set_permissions(&log_path, fs::Permissions::from_mode(0o600))?;
    let recovered = f.store.read(&thread.id)?;
    assert_eq!(recovered.turns[0].status, TurnStatus::Complete);
    assert_eq!(recovered.turns[0].response, "completed reply");
    assert_eq!(
        f.store.read_saved(&thread.id)?.turns[0].status,
        TurnStatus::Complete
    );
    assert!(session.recorded().is_empty());
    Ok(())
}

#[test]
fn failed_delete_on_readonly_history_dir_preserves_recovery_copy_and_event_logs() -> Result<()> {
    let f = Fixture::new("live")?;
    let state = f._temp.path().join("state");
    let events_dir = state.join("agent-events");
    let rt = f.runtime();
    let turn = f.start(&rt, None, "unwritable history", false)?;
    assert_eq!(finish(&turn)?.0, TurnStatus::Complete);
    let recovery = state
        .join("reply-recovery")
        .join(f.store.local_dir().file_name().unwrap())
        .join(format!("{}.json", turn.id));
    assert!(recovery.exists());
    let log = write_event_log(
        &events_dir,
        &turn.id,
        &[
            TurnEvent::Text("unwritable history".into()),
            TurnEvent::Finished(TurnStatus::Complete),
        ],
    )?;
    // f.store.dir is still read-only (0o500) from the "unwritable history" fixture,
    // while reply-recovery and agent-events are writable. Delete MUST fail without
    // destroying the recovery copy or event logs.
    assert!(f.store.delete(&turn.id).is_err());
    assert!(recovery.exists());
    assert!(log.exists());
    assert_eq!(
        f.store.read_latest(&turn.id)?.turns[0].response,
        "unwritable history"
    );

    fs::set_permissions(f.store.local_dir(), fs::Permissions::from_mode(0o700))?;
    f.store.delete(&turn.id)?;
    assert!(!recovery.exists());
    assert!(!log.exists());
    assert!(f.store.list()?.is_empty());
    Ok(())
}

#[test]
fn failed_scope_removal_still_cancels_abandoned_session_turn_and_preserves_both_errors()
-> Result<()> {
    let fail_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fail_flag = fail_cancel.clone();
    let session = MockSession::start(move |_, _| {
        if fail_flag.load(std::sync::atomic::Ordering::SeqCst) {
            crate::protocol::Reply::Error {
                code: "conflict".into(),
                message: "session busy".into(),
                cause: None,
            }
        } else {
            crate::protocol::Reply::Ok
        }
    })?;
    let f = Fixture::new("live")?;
    // A non-empty directory at the scope path causes fs::remove_file to fail cleanly.
    let bad_scope = f._temp.path().join("bad-scope-dir");
    fs::create_dir(&bad_scope)?;
    fs::write(bad_scope.join("occupied"), b"1")?;

    let mut thread = f.store.create("Scope fail", f.adapter.clone())?;
    let turn_id = Uuid::new_v4().to_string();
    let mut context = f.context();
    context.session = Some(session.id.clone());
    context.policy = Some(crate::guided::Policy {
        mode: crate::guided::Mode::Explore,
        ..Default::default()
    });
    thread.turns.push(TurnRecord {
        id: turn_id.clone(),
        actor: "agent:scope-fail@codex".into(),
        prompt: "Explore".into(),
        response: String::new(),
        inline: false,
        activity: vec![],
        links: vec![],
        context,
        status: TurnStatus::Running,
        scope: Some(bad_scope),
        pending_cancel: false,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    f.store.save(&thread)?;

    // Case 1: Scope removal fails, EndAgentTurn still runs and succeeds.
    assert!(f.store.read_locked(&thread.id).is_err());
    let calls = session.recorded();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].1,
        crate::protocol::Request::EndAgentTurn {
            turn: turn_id.clone(),
            cancel: true,
        }
    );

    // Case 2: Both scope removal and EndAgentTurn fail; error preserves both causes.
    fail_cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    let err = f.store.read_locked(&thread.id).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("agent scope") && msg.contains("session busy"),
        "expected both errors preserved, got: {msg}"
    );
    assert_eq!(session.recorded().len(), 2);
    Ok(())
}

#[test]
fn shutdown_and_join_kills_detached_cli_process_group_and_joins_worker() -> Result<()> {
    let f = Fixture::new("live")?;
    let exe = f._temp.path().join("claude");
    let pid_file = f._temp.path().join("pids.json");
    fs::write(
        &exe,
        format!(
            r#"#!/usr/bin/env python3
import json, os, subprocess, sys, time
from pathlib import Path
sub = subprocess.Popen(["sleep", "60"])
target = Path({:?})
tmp = target.with_suffix(".tmp")
tmp.write_text(json.dumps({{"parent": os.getpid(), "child": sub.pid}}))
os.replace(tmp, target)
time.sleep(60)
"#,
            pid_file.display().to_string()
        ),
    )?;
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700))?;
    let adapter = AdapterConfig {
        cli: Some(CliAgent::Claude),
        executable: exe,
        arguments: vec![],
    };
    let mut context = f.context();
    context.policy = Some(crate::guided::Policy::default());
    let mut turn = f.runtime().start(
        Uuid::new_v4(),
        adapter,
        None,
        "hang forever".into(),
        context,
        false,
    )?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !pid_file.try_exists()? {
        ensure!(Instant::now() < deadline, "CLI worker did not start");
        thread::sleep(Duration::from_millis(15));
    }
    let pids: Value = serde_json::from_str(&fs::read_to_string(&pid_file)?)?;
    let parent_pid = pids["parent"].as_i64().unwrap() as i32;
    let child_pid = pids["child"].as_i64().unwrap() as i32;

    turn.shutdown_and_join(Duration::from_secs(3));
    let dead = |pid: i32| unsafe { libc::kill(pid, 0) == -1 };
    let wait_dead = Instant::now() + Duration::from_secs(2);
    while (!dead(parent_pid) || !dead(child_pid)) && Instant::now() < wait_dead {
        thread::sleep(Duration::from_millis(15));
    }
    assert!(dead(parent_pid), "parent CLI process still alive");
    assert!(dead(child_pid), "detached grandchild process still alive");
    Ok(())
}

#[test]
fn live_turbo_uncertain_result_retrieval_rechecks_same_request_id_without_duplicating() -> Result<()>
{
    use crate::guided::{Decision, Mode, Policy, Review};
    use crate::protocol::{
        Actor, ActorKind, Outcome, OutputOwner, OutputRange, Reply, Request, RunState,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mode = Arc::new(Mutex::new("recover".to_owned()));
    let details_calls = Arc::new(AtomicUsize::new(0));
    let submitted_ids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let session_id = Uuid::new_v4().simple().to_string();
    let root = crate::client::root()?;
    let socket = crate::client::session_socket(&root, &session_id);
    let listener = std::os::unix::net::UnixListener::bind(&socket)?;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_flag = stop.clone();
    let mode_s = mode.clone();
    let details_s = details_calls.clone();
    let ids_s = submitted_ids.clone();
    let sid_s = session_id.clone();
    let server = thread::spawn(move || {
        use crate::protocol::{Cursor, Lifetime, Projection, SessionState, StreamFrame};
        for stream in listener.incoming() {
            if stop_flag.load(Ordering::SeqCst) {
                break;
            }
            let Ok(mut stream) = stream else { break };
            let mut reader = BufReader::new(match stream.try_clone() {
                Ok(clone) => clone,
                Err(_) => continue,
            });
            let Ok(Some(env)) = crate::client::receive::<crate::protocol::Envelope>(&mut reader)
            else {
                continue;
            };
            match env.request {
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
                        runs: vec![RunState {
                            id: "run-1".into(),
                            cell: Some("c-new".into()),
                            revision: Some(1),
                            source: "x = 1".into(),
                            actor: Actor {
                                id: env.actor.clone(),
                                kind: ActorKind::Cli,
                            },
                            started: true,
                            outcome: Some(Outcome::Succeeded),
                            outputs: OutputRange {
                                owner: OutputOwner::Run { id: "run-1".into() },
                                count: 0,
                            },
                            duration_ms: Some(1),
                            kernel_generation: None,
                        }],
                    }));
                    let _ = crate::client::send(&mut stream, &frame);
                }
                Request::SubmitReview { item } => {
                    ids_s.lock().unwrap().push(item.request_id.clone());
                    let reply = Reply::Review(Review {
                        id: "rev-live-1".into(),
                        actor: env.actor,
                        item,
                        decision: Some(Decision::Run),
                        runs: vec!["run-1".into()],
                        cells: vec![("c-new".into(), 1)],
                    });
                    let _ = crate::client::send(&mut stream, &reply);
                }
                Request::RunDetails { id } => {
                    let count = details_s.fetch_add(1, Ordering::SeqCst);
                    let current = mode_s.lock().unwrap().clone();
                    let reply = if current == "fail" || count == 0 {
                        Reply::Error {
                            code: "internal".into(),
                            message: "transient result retrieval error".into(),
                            cause: None,
                        }
                    } else {
                        Reply::RunDetails {
                            run: RunState {
                                id: id.clone(),
                                cell: Some("c-new".into()),
                                revision: Some(1),
                                source: "x = 1".into(),
                                actor: Actor {
                                    id: env.actor,
                                    kind: ActorKind::Cli,
                                },
                                started: true,
                                outcome: Some(Outcome::Succeeded),
                                outputs: OutputRange {
                                    owner: OutputOwner::Run { id: id.clone() },
                                    count: 0,
                                },
                                duration_ms: Some(1),
                                kernel_generation: None,
                            },
                            pause: None,
                            outputs: vec![],
                            interactive_chart: None,
                        }
                    };
                    let _ = crate::client::send(&mut stream, &reply);
                }
                _ => {
                    let _ = crate::client::send(&mut stream, &Reply::Ok);
                }
            }
        }
    });

    let f = Fixture::new("live")?;
    let exe = f._temp.path().join("claude");
    let cli_calls = f._temp.path().join("cli_calls.txt");
    fs::write(
        &exe,
        format!(
            r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path
prompt = sys.stdin.read()
counter = Path({:?})
calls = int(counter.read_text()) if counter.exists() else 0
counter.write_text(str(calls + 1))

def reply(text):
    sys.stdout.write(json.dumps({{"type":"result","subtype":"success","is_error":False,"result":text}}) + "\n")

if prompt.startswith("The notebook has received your proposal."):
    reply("Applied cleanly.")
else:
    req_id = f"req-{{calls + 1}}"
    reply(json.dumps({{"kind":"tool","name":"propose_cells","arguments":{{"request_id":req_id,"run":True,"cells":[{{"source":"x = 1"}}]}}}}))
"#,
            cli_calls.display().to_string()
        ),
    )?;
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700))?;
    let adapter = AdapterConfig {
        cli: Some(CliAgent::Claude),
        executable: exe,
        arguments: vec![],
    };
    let mut context = f.context();
    context.session = Some(session_id);
    context.cell = None;
    context.revision = None;
    context.policy = Some(Policy {
        mode: Mode::Live,
        live_turbo: true,
        explore_turbo: false,
    });

    // Case 1: First RunDetails fails transiently; after acceptance guided::call
    // reconnects and recovers read-only without EVER calling SubmitReview again.
    let ok_turn = f.runtime().start(
        Uuid::new_v4(),
        adapter.clone(),
        None,
        "add cell".into(),
        context.clone(),
        false,
    )?;
    assert_eq!(finish(&ok_turn)?.0, TurnStatus::Complete);
    assert_eq!(*submitted_ids.lock().unwrap(), vec!["req-1".to_owned()]);

    // Case 2: Persistent RunDetails failure aborts cleanly as UncertainOutcome
    // instead of looping back to the model or re-submitting SubmitReview.
    submitted_ids.lock().unwrap().clear();
    fs::write(&cli_calls, "0")?;
    *mode.lock().unwrap() = "fail".into();
    let failed_turn = f.runtime().start(
        Uuid::new_v4(),
        adapter,
        None,
        "add cell fail".into(),
        context,
        false,
    )?;
    let (status, _) = finish(&failed_turn)?;
    assert!(matches!(status, TurnStatus::Failed(reason) if reason.contains("Could not confirm")));
    assert_eq!(fs::read_to_string(&cli_calls)?.trim(), "1");
    assert_eq!(*submitted_ids.lock().unwrap(), vec!["req-1".to_owned()]);

    stop.store(true, Ordering::SeqCst);
    let _ = std::os::unix::net::UnixStream::connect(&socket);
    let _ = server.join();
    let _ = fs::remove_file(&socket);
    Ok(())
}

#[test]
fn step_16_proposal_exceeding_512kib_history_still_summarizes_with_bounded_prompt() -> Result<()> {
    use crate::guided::{Mode, Policy, Review};
    use crate::protocol::{Reply, Request};

    let big_payload = "a".repeat(33 * 1024);
    let big_for_server = big_payload.clone();
    let session = MockSession::start(move |actor, request| match request {
        Request::Explore { .. } => Reply::Exploration(json!({"blob": big_for_server})),
        Request::SubmitReview { item } => Reply::Review(Review {
            id: "rev-big-16".into(),
            actor: actor.to_owned(),
            item: item.clone(),
            decision: None,
            runs: vec![],
            cells: vec![],
        }),
        _ => Reply::Ok,
    })?;

    let f = Fixture::new("live")?;
    let exe = f._temp.path().join("claude");
    let summary_len_file = f._temp.path().join("summary_len.txt");
    fs::write(
        &exe,
        format!(
            r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path
prompt = sys.stdin.read()

def reply(text):
    sys.stdout.write(json.dumps({{"type":"result","subtype":"success","is_error":False,"result":text}}) + "\n")

if prompt.startswith("The notebook has received your proposal."):
    assert "awaiting_user" in prompt
    Path({:?}).write_text(str(len(prompt)))
    reply("Bounded summary succeeded.")
else:
    done = prompt.count("Completed operation:")
    if done < 15:
        reply(json.dumps({{"kind":"tool","name":"inspect_runtime","arguments":{{}}}}))
    else:
        reply(json.dumps({{"kind":"tool","name":"propose_cells","arguments":{{"request_id":"p16-big","cells":[{{"source":"x = '" + "b" * 30000 + "'"}}]}}}}))
"#,
            summary_len_file.display().to_string()
        ),
    )?;
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700))?;
    let adapter = AdapterConfig {
        cli: Some(CliAgent::Claude),
        executable: exe,
        arguments: vec![],
    };
    let mut context = f.context();
    context.session = Some(session.id.clone());
    context.cell = None;
    context.revision = None;
    context.policy = Some(Policy {
        mode: Mode::Explore,
        ..Default::default()
    });

    let turn = f.runtime().start(
        Uuid::new_v4(),
        adapter,
        None,
        "Run big explore then propose".into(),
        context,
        false,
    )?;
    assert_eq!(finish(&turn)?.0, TurnStatus::Complete);
    assert_eq!(
        f.store.read(&turn.id)?.turns[0].response,
        "Bounded summary succeeded."
    );
    let summary_len: usize = fs::read_to_string(&summary_len_file)?.trim().parse()?;
    assert!(
        summary_len < 128 * 1024,
        "summary prompt should stay bounded, got {summary_len} bytes"
    );
    assert!(
        session
            .recorded()
            .iter()
            .any(|(_, req)| matches!(req, Request::EndAgentTurn { cancel: false, .. }))
    );
    Ok(())
}

#[test]
fn observe_event_log_rejects_symlinks_fifos_and_loose_permissions() -> Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt, os::unix::fs::symlink};

    let temp = tempfile::tempdir()?;
    let events_dir = temp.path().join("agent-events");
    fs::create_dir(&events_dir)?;
    fs::set_permissions(&events_dir, fs::Permissions::from_mode(0o700))?;

    let secret = temp.path().join("secret.txt");
    fs::write(&secret, b"secret-contents\n")?;
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o600))?;

    // 1. Symlink at observe path must be rejected (O_NOFOLLOW) on bridge observe.
    let sym_turn = Uuid::new_v4();
    let sym_log = events_dir.join(format!("{sym_turn}.jsonl"));
    symlink(&secret, &sym_log)?;

    let mut bridge_out = Vec::new();
    host::observe_event_log_in(&events_dir, sym_turn, 0, &mut bridge_out)?;
    assert!(
        crate::hosting::receive_reply::<()>(&mut BufReader::new(bridge_out.as_slice())).is_err(),
        "bridge observe must reject symlink event logs"
    );
    assert!(!String::from_utf8_lossy(&bridge_out).contains("secret-contents"));

    // 2. Loose-permission (0o644) event log must be rejected by privacy validation.
    let loose_turn = Uuid::new_v4();
    let loose_log = write_event_log(
        &events_dir,
        &loose_turn.to_string(),
        &[TurnEvent::Finished(TurnStatus::Complete)],
    )?;
    fs::set_permissions(&loose_log, fs::Permissions::from_mode(0o644))?;

    let mut loose_bridge = Vec::new();
    host::observe_event_log_in(&events_dir, loose_turn, 0, &mut loose_bridge)?;
    assert!(
        crate::hosting::receive_reply::<()>(&mut BufReader::new(loose_bridge.as_slice())).is_err(),
        "bridge observe must reject non-private event logs"
    );

    // 3. FIFO at observe path must fail non-blocking (O_NONBLOCK + is_file check) without hanging.
    let fifo_turn = Uuid::new_v4();
    let fifo_log = events_dir.join(format!("{fifo_turn}.jsonl"));
    let c_fifo = CString::new(fifo_log.as_os_str().as_bytes())?;
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

    let mut fifo_bridge = Vec::new();
    host::observe_event_log_in(&events_dir, fifo_turn, 0, &mut fifo_bridge)?;
    assert!(
        crate::hosting::receive_reply::<()>(&mut BufReader::new(fifo_bridge.as_slice())).is_err(),
        "bridge observe must reject FIFO event logs without blocking"
    );

    // 4. Private regular event log (0o600) succeeds on bridge observe.
    let ok_turn = Uuid::new_v4();
    write_event_log(
        &events_dir,
        &ok_turn.to_string(),
        &[
            TurnEvent::Text("hello".into()),
            TurnEvent::Finished(TurnStatus::Complete),
        ],
    )?;
    let mut ok_bridge = Vec::new();
    host::observe_event_log_in(&events_dir, ok_turn, 0, &mut ok_bridge)?;
    crate::hosting::receive_reply::<()>(&mut BufReader::new(ok_bridge.as_slice()))?;
    assert!(String::from_utf8_lossy(&ok_bridge).contains("hello"));

    // 5. ThreadStore::at enforces private permissions (0o700) and euid ownership.
    let project = temp.path().join("proj");
    fs::create_dir(&project)?;
    let data = temp.path().join("data");
    let store = ThreadStore::at(&project, &data)?;
    fs::set_permissions(store.local_dir(), fs::Permissions::from_mode(0o755))?;
    assert!(ThreadStore::at(&project, &data).is_err());
    Ok(())
}

#[test]
fn delete_propagates_unreadable_and_not_a_directory_event_logs_without_cancelling_completed_proposal()
-> Result<()> {
    let session = MockSession::start(|_, _| crate::protocol::Reply::Ok)?;
    let f = Fixture::new("live")?;
    let state = f._temp.path().join("state");
    let events_dir = state.join("agent-events");
    let scope = f._temp.path().join("explore-scope.json");
    fs::write(&scope, "{}")?;

    let mut thread = f.store.create("Completed explore", f.adapter.clone())?;
    let turn_id = Uuid::new_v4().to_string();
    let mut context = f.context();
    context.session = Some(session.id.clone());
    context.policy = Some(crate::guided::Policy {
        mode: crate::guided::Mode::Explore,
        ..Default::default()
    });
    thread.turns.push(TurnRecord {
        id: turn_id.clone(),
        actor: "agent:explore@codex".into(),
        prompt: "Explore".into(),
        response: String::new(),
        inline: false,
        activity: vec![],
        links: vec![],
        context: context.clone(),
        status: TurnStatus::Running,
        scope: Some(scope.clone()),
        pending_cancel: false,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    f.store.save(&thread)?;
    let log_path = write_event_log(
        &events_dir,
        &turn_id,
        &[
            TurnEvent::Text("Proposal ready.".into()),
            TurnEvent::Finished(TurnStatus::Complete),
        ],
    )?;

    // Fault 1: Event log temporarily unreadable (0o000). Delete MUST fail and MUST NOT
    // cancel the completed Explore proposal or delete any files.
    fs::set_permissions(&log_path, fs::Permissions::from_mode(0o000))?;
    assert!(f.store.delete(&thread.id).is_err());
    assert!(session.recorded().is_empty());
    assert!(scope.exists());
    assert!(f.store.read_saved(&thread.id).is_ok());
    fs::set_permissions(&log_path, fs::Permissions::from_mode(0o600))?;

    // Fault 2: events_dir replaced with a regular file -> ErrorKind::NotADirectory MUST be
    // treated as a read error (NOT proof of an absent event log).
    let backup_events = state.join("agent-events-backup");
    fs::rename(&events_dir, &backup_events)?;
    fs::write(&events_dir, b"not a directory")?;
    let err = event_log::recover_turn_from_log(&events_dir, &turn_id).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotADirectory);
    assert!(f.store.delete(&thread.id).is_err());
    assert!(session.recorded().is_empty());
    assert!(scope.exists());
    fs::remove_file(&events_dir)?;
    fs::rename(&backup_events, &events_dir)?;

    // Once readable, delete inspects the event log, confirms Complete, and deletes
    // WITHOUT cancelling the completed Explore proposal.
    f.store.delete(&thread.id)?;
    assert!(session.recorded().is_empty());
    assert!(!log_path.exists());
    assert!(f.store.list()?.is_empty());

    // Conversely, when inspection confirms the event log is genuinely absent (NotFound),
    // deleting a genuinely incomplete Running turn DOES send EndAgentTurn(cancel: true).
    let mut incomplete = f.store.create("Incomplete explore", f.adapter.clone())?;
    let incomplete_turn = Uuid::new_v4().to_string();
    incomplete.turns.push(TurnRecord {
        id: incomplete_turn.clone(),
        actor: "agent:explore@codex".into(),
        prompt: "Still running".into(),
        response: String::new(),
        inline: false,
        activity: vec![],
        links: vec![],
        context,
        status: TurnStatus::Running,
        scope: None,
        pending_cancel: false,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    f.store.save(&incomplete)?;
    f.store.delete(&incomplete.id)?;
    let calls = session.recorded();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].1,
        crate::protocol::Request::EndAgentTurn {
            turn: incomplete_turn,
            cancel: true,
        }
    );
    Ok(())
}

#[test]
fn transactional_delete_commits_tombstone_first_and_resumes_interrupted_cleanup() -> Result<()> {
    let f = Fixture::new("live")?;
    let state = f._temp.path().join("state");
    let events_dir = state.join("agent-events");
    let rt = f.runtime();
    let turn = f.start(&rt, None, "unwritable history", false)?;
    assert_eq!(finish(&turn)?.0, TurnStatus::Complete);
    let recovery_dir = state
        .join("reply-recovery")
        .join(f.store.local_dir().file_name().unwrap());
    let recovery_file = recovery_dir.join(format!("{}.json", turn.id));
    let primary_file = f.store.local_dir().join(format!("{}.json", turn.id));
    let tombstone_file = f.store.local_dir().join(format!("{}.deleted", turn.id));
    assert!(recovery_file.exists());
    assert!(primary_file.exists());
    let log = write_event_log(
        &events_dir,
        &turn.id,
        &[
            TurnEvent::Text("unwritable history".into()),
            TurnEvent::Finished(TurnStatus::Complete),
        ],
    )?;
    let done = event_log::done_marker_path_in(&events_dir, &turn.id)?;
    assert!(done.exists());

    // Fault 1: Tombstone write fails (thread dir 0o500) -> abort cleanly leaving ALL files intact.
    assert!(f.store.delete(&turn.id).is_err());
    assert!(!tombstone_file.exists());
    assert!(primary_file.exists());
    assert!(recovery_file.exists());
    assert!(log.exists());
    assert_eq!(f.store.list()?.len(), 1);

    // Fault 2: Tombstone commits (thread dir 0o700), then recovery backup deletion fails
    // (recovery dir 0o500). Tombstone stays on disk, list() hides the thread instead of
    // resurrecting it from the recovery copy, and reads report NotFound.
    fs::set_permissions(f.store.local_dir(), fs::Permissions::from_mode(0o700))?;
    fs::set_permissions(&recovery_dir, fs::Permissions::from_mode(0o500))?;
    assert!(f.store.delete(&turn.id).is_err());
    assert!(tombstone_file.exists());
    assert!(recovery_file.exists());
    assert!(f.store.list()?.is_empty());
    assert!(f.store.read_saved(&turn.id).is_err());
    assert!(f.store.read_latest(&turn.id).is_err());
    assert!(f.store.read(&turn.id).is_err());

    // Once recovery dir becomes writable again, subsequent list() resumes cleanup and
    // removes recovery backup, primary history, event log, done marker, and tombstone.
    fs::set_permissions(&recovery_dir, fs::Permissions::from_mode(0o700))?;
    assert!(f.store.list()?.is_empty());
    assert!(!recovery_file.exists());
    assert!(!primary_file.exists());
    assert!(!log.exists());
    assert!(!done.exists());
    assert!(!tombstone_file.exists());
    Ok(())
}

#[test]
fn failed_crash_recovery_session_cancellation_is_persisted_and_retried_until_confirmed()
-> Result<()> {
    let fail_cancel = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let fail_flag = fail_cancel.clone();
    let session = MockSession::start(move |_, _| {
        if fail_flag.load(std::sync::atomic::Ordering::SeqCst) {
            crate::protocol::Reply::Error {
                code: "conflict".into(),
                message: "session temporarily unavailable".into(),
                cause: None,
            }
        } else {
            crate::protocol::Reply::Ok
        }
    })?;
    let f = Fixture::new("live")?;
    let scope = f._temp.path().join("retry-cancel-scope.json");
    fs::write(&scope, "{}")?;

    let mut thread = f.store.create("Retry cancel", f.adapter.clone())?;
    let turn_id = Uuid::new_v4().to_string();
    let mut context = f.context();
    context.session = Some(session.id.clone());
    context.policy = Some(crate::guided::Policy {
        mode: crate::guided::Mode::Explore,
        ..Default::default()
    });
    thread.turns.push(TurnRecord {
        id: turn_id.clone(),
        actor: "agent:retry-cancel@codex".into(),
        prompt: "Explore".into(),
        response: String::new(),
        inline: false,
        activity: vec![],
        links: vec![],
        context,
        status: TurnStatus::Running,
        scope: Some(scope.clone()),
        pending_cancel: false,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    f.store.save(&thread)?;

    // Pass 1: Scope cleanup succeeds, session cancel fails -> visible status becomes Failed
    // while pending_cancel stays persisted on disk.
    let first = f.store.read(&thread.id)?;
    assert!(!scope.exists());
    assert!(matches!(first.turns[0].status, TurnStatus::Failed(_)));
    assert!(f.store.read_saved(&thread.id)?.turns[0].pending_cancel);
    assert_eq!(session.recorded().len(), 1);

    // Pass 2: Subsequent recovery pass retries EndAgentTurn while session still refuses.
    let second = f.store.list()?;
    assert!(matches!(second[0].turns[0].status, TurnStatus::Failed(_)));
    assert!(f.store.read_saved(&thread.id)?.turns[0].pending_cancel);
    assert_eq!(session.recorded().len(), 2);

    // Pass 3: Session recovers and confirms cleanup -> pending_cancel clears on disk.
    fail_cancel.store(false, std::sync::atomic::Ordering::SeqCst);
    let _third = f.store.list()?;
    assert!(!f.store.read_saved(&thread.id)?.turns[0].pending_cancel);
    assert_eq!(session.recorded().len(), 3);
    assert_eq!(
        session.recorded()[2].1,
        crate::protocol::Request::EndAgentTurn {
            turn: turn_id,
            cancel: true,
        }
    );

    // Pass 4: Once confirmed, no further cancellation RPCs are sent.
    let _fourth = f.store.read(&thread.id)?;
    assert_eq!(session.recorded().len(), 3);
    Ok(())
}

#[test]
fn event_log_grace_window_requires_post_fsync_done_marker_timestamp() -> Result<()> {
    use std::io::Write as _;

    let f = Fixture::new("live")?;
    let state = f._temp.path().join("state");
    let events_dir = state.join("agent-events");
    crate::storage::private_dir(&events_dir)?;

    let mut thread = f.store.create("Post-fsync grace", f.adapter.clone())?;
    let turn_id = Uuid::new_v4().to_string();
    thread.turns.push(TurnRecord {
        id: turn_id.clone(),
        actor: "agent:test".into(),
        prompt: "Test".into(),
        response: "Done".into(),
        inline: false,
        activity: vec![],
        links: vec![],
        context: f.context(),
        status: TurnStatus::Complete,
        scope: None,
        pending_cancel: false,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    f.store.save(&thread)?;

    // Write a `.jsonl` containing Finished WITHOUT publishing a `.done` post-fsync marker.
    let log_path = event_log::events_path_in(&events_dir, &turn_id)?;
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&log_path)?;
    file.write_all(&crate::client::encode(&TurnEvent::Finished(
        TurnStatus::Complete,
    ))?)?;
    file.sync_all()?;

    // Without a `.done` post-fsync proof, even Duration::ZERO must NOT prune the log.
    assert!(!event_log::log_finished_for_at_least(
        &events_dir,
        &turn_id,
        Duration::ZERO
    ));
    f.store.prune_finished_events(&thread, Duration::ZERO);
    assert!(log_path.exists());

    // Publish `.done` with a fresh post-fsync timestamp (now): must NOT expire under 60s grace
    // even if the log itself was created earlier (simulating a long sync_all stall).
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    event_log::publish_done_marker_in(&events_dir, &turn_id, now_ms)?;
    let done_path = event_log::done_marker_path_in(&events_dir, &turn_id)?;
    assert!(done_path.exists());
    assert!(!event_log::log_finished_for_at_least(
        &events_dir,
        &turn_id,
        Duration::from_secs(60)
    ));
    f.store
        .prune_finished_events(&thread, Duration::from_secs(60));
    assert!(log_path.exists());
    assert!(done_path.exists());

    // Once the post-fsync `.done` timestamp is >= 60s old, pruning removes BOTH `.jsonl` and `.done`.
    event_log::publish_done_marker_in(&events_dir, &turn_id, now_ms.saturating_sub(61_000))?;
    assert!(event_log::log_finished_for_at_least(
        &events_dir,
        &turn_id,
        Duration::from_secs(60)
    ));
    f.store
        .prune_finished_events(&thread, Duration::from_secs(60));
    assert!(!log_path.exists());
    assert!(!done_path.exists());
    Ok(())
}

#[test]
fn corrupt_or_oversized_event_log_record_never_cancels_completed_explore_proposal() -> Result<()> {
    use std::io::Write as _;

    let session = MockSession::start(|_, _| crate::protocol::Reply::Ok)?;
    let f = Fixture::new("live")?;
    let state = f._temp.path().join("state");
    let events_dir = state.join("agent-events");
    crate::storage::private_dir(&events_dir)?;
    let scope = f._temp.path().join("explore-corrupt-scope.json");
    fs::write(&scope, "{}")?;

    let mut thread = f.store.create("Corrupt log explore", f.adapter.clone())?;
    let turn_id = Uuid::new_v4().to_string();
    let mut context = f.context();
    context.session = Some(session.id.clone());
    context.policy = Some(crate::guided::Policy {
        mode: crate::guided::Mode::Explore,
        ..Default::default()
    });
    thread.turns.push(TurnRecord {
        id: turn_id.clone(),
        actor: "agent:explore-corrupt@codex".into(),
        prompt: "Explore".into(),
        response: String::new(),
        inline: false,
        activity: vec![],
        links: vec![],
        context,
        status: TurnStatus::Running,
        scope: Some(scope.clone()),
        pending_cancel: false,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    f.store.save(&thread)?;

    // 1. Insert corrupt newline-terminated JSON BEFORE a valid Finished(Complete) record.
    let log_path = event_log::events_path_in(&events_dir, &turn_id)?;
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&log_path)?;
    file.write_all(b"{corrupt json line\n")?;
    file.write_all(&crate::client::encode(&TurnEvent::Text(
        "Completed Explore proposal.".into(),
    ))?)?;
    file.write_all(&crate::client::encode(&TurnEvent::Finished(
        TurnStatus::Complete,
    ))?)?;
    file.sync_all()?;

    let err = event_log::recover_turn_from_log(&events_dir, &turn_id).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

    // Neither list(), read(), nor delete() may treat the corrupt log as incomplete or cancel!
    let listed = f.store.list()?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].turns[0].status, TurnStatus::Running);
    assert!(session.recorded().is_empty());
    assert!(scope.exists());

    let opened = f.store.read(&thread.id)?;
    assert_eq!(opened.turns[0].status, TurnStatus::Running);
    assert!(session.recorded().is_empty());
    assert!(scope.exists());

    assert!(f.store.delete(&thread.id).is_err());
    assert!(session.recorded().is_empty());
    assert!(scope.exists());

    // 2. Oversized record exceeding the size limit BEFORE a valid completion record
    // must also return InvalidData (never Ok(None)).
    let oversized_turn = Uuid::new_v4().to_string();
    let oversized_path = event_log::events_path_in(&events_dir, &oversized_turn)?;
    let mut oversized_file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&oversized_path)?;
    oversized_file.write_all(&crate::client::encode(&TurnEvent::Text("x".repeat(512)))?)?;
    oversized_file.write_all(&crate::client::encode(&TurnEvent::Finished(
        TurnStatus::Complete,
    ))?)?;
    oversized_file.sync_all()?;
    let oversized_err =
        event_log::recover_turn_from_log_with_limit(&events_dir, &oversized_turn, 128).unwrap_err();
    assert_eq!(oversized_err.kind(), std::io::ErrorKind::InvalidData);

    // 3. Incomplete trailing partial line without newline (within limit) IS treated as in-progress.
    let partial_turn = Uuid::new_v4().to_string();
    let partial_path = event_log::events_path_in(&events_dir, &partial_turn)?;
    let mut partial_file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&partial_path)?;
    partial_file.write_all(&crate::client::encode(&TurnEvent::Text("partial".into()))?)?;
    partial_file.write_all(b"{\"Text\":\"unterminated")?;
    partial_file.sync_all()?;
    assert!(
        event_log::recover_turn_from_log_with_limit(&events_dir, &partial_turn, 1024)?.is_none()
    );
    Ok(())
}

#[test]
fn failed_parent_dir_sync_after_tombstone_rename_rolls_back_and_keeps_thread_intact() -> Result<()>
{
    let f = Fixture::new("live")?;
    let state = f._temp.path().join("state");
    let rt = f.runtime();
    let turn = f.start(&rt, None, "unwritable history", false)?;
    assert_eq!(finish(&turn)?.0, TurnStatus::Complete);
    let recovery_dir = state
        .join("reply-recovery")
        .join(f.store.local_dir().file_name().unwrap());
    let recovery_file = recovery_dir.join(format!("{}.json", turn.id));
    let primary_file = f.store.local_dir().join(format!("{}.json", turn.id));
    let tombstone_file = f.store.local_dir().join(format!("{}.deleted", turn.id));
    assert!(recovery_file.exists());
    assert!(primary_file.exists());

    // Make thread dir writable so rename to `.deleted` succeeds, then inject parent-dir
    // sync_all failure strictly AFTER the `.deleted` rename has occurred.
    fs::set_permissions(f.store.local_dir(), fs::Permissions::from_mode(0o700))?;
    let mut saw_tombstone_before_rollback = false;
    let err = f
        .store
        .delete_with(
            &turn.id,
            &mut TestHooks {
                sync_tombstone_dir: Some(Box::new(|_dir| {
                    saw_tombstone_before_rollback = tombstone_file.exists();
                    Err(std::io::Error::other(
                        "injected parent dir sync_all failure",
                    ))
                })),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("sync parent directory"),
        "unexpected error: {err:#}"
    );
    assert!(
        saw_tombstone_before_rollback,
        "fault must fire strictly after .deleted rename"
    );
    assert!(
        !tombstone_file.exists(),
        "un-synced .deleted marker must be rolled back on parent dir sync failure"
    );
    assert!(primary_file.exists());
    assert!(recovery_file.exists());

    // Next list() MUST keep the thread and its recovered reply intact!
    let listed = f.store.list()?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, turn.id);
    assert_eq!(listed[0].turns[0].status, TurnStatus::Complete);
    assert_eq!(listed[0].turns[0].response, "unwritable history");
    Ok(())
}

#[test]
fn persist_recovered_reply_saves_completed_explore_turn_before_list_without_cancelling()
-> Result<()> {
    let session = MockSession::start(|_, _| crate::protocol::Reply::Ok)?;
    let f = Fixture::new("live")?;
    let scope = f._temp.path().join("explore-retry-save.json");
    fs::write(&scope, "{}")?;

    let mut thread = f.store.create("Explore retry save", f.adapter.clone())?;
    let turn_id = Uuid::new_v4().to_string();
    let mut context = f.context();
    context.session = Some(session.id.clone());
    context.policy = Some(crate::guided::Policy {
        mode: crate::guided::Mode::Explore,
        ..Default::default()
    });
    thread.turns.push(TurnRecord {
        id: turn_id.clone(),
        actor: "agent:explore-retry@codex".into(),
        prompt: "Explore".into(),
        response: String::new(),
        inline: false,
        activity: vec![],
        links: vec![],
        context,
        status: TurnStatus::Running,
        scope: Some(scope.clone()),
        pending_cancel: false,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    f.store.save(&thread)?;

    // Reject non-terminal status.
    assert!(
        f.store
            .persist_recovered_reply(RecoveredReply {
                thread_id: thread.id.clone(),
                turn_id: turn_id.clone(),
                response: "partial".into(),
                activity: vec![],
                links: vec![],
                status: TurnStatus::Running,
            })
            .is_err()
    );

    // Persist recovered completed Explore reply under lock BEFORE list() runs.
    let saved = f.store.persist_recovered_reply(RecoveredReply {
        thread_id: thread.id.clone(),
        turn_id: turn_id.clone(),
        response: "Proposed cells ready.".into(),
        activity: vec!["propose_cells · completed".into()],
        links: vec![],
        status: TurnStatus::Complete,
    })?;
    assert_eq!(saved.turns[0].status, TurnStatus::Complete);
    assert_eq!(saved.turns[0].response, "Proposed cells ready.");
    assert!(!scope.exists());
    assert!(
        session.recorded().is_empty(),
        "persist_recovered_reply must NOT cancel a completed Explore proposal"
    );

    // Subsequent list() sees Complete and NEVER runs crash recovery or cancels the proposal.
    let listed = f.store.list()?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].turns[0].status, TurnStatus::Complete);
    assert_eq!(listed[0].turns[0].response, "Proposed cells ready.");
    assert!(session.recorded().is_empty());

    // Idempotent retry with exact same text & status succeeds cleanly.
    let again = f.store.persist_recovered_reply(RecoveredReply {
        thread_id: thread.id.clone(),
        turn_id: turn_id.clone(),
        response: "Proposed cells ready.".into(),
        activity: vec![],
        links: vec![],
        status: TurnStatus::Complete,
    })?;
    assert_eq!(again.turns[0].response, "Proposed cells ready.");

    // Mismatched overwrite of an already-persisted terminal turn is rejected.
    assert!(
        f.store
            .persist_recovered_reply(RecoveredReply {
                thread_id: thread.id.clone(),
                turn_id,
                response: "spoofed reply".into(),
                activity: vec![],
                links: vec![],
                status: TurnStatus::Complete,
            })
            .is_err()
    );
    Ok(())
}

#[test]
fn list_readonly_and_rename_never_cancel_unpersisted_explore_proposal() -> Result<()> {
    let session = MockSession::start(|_, _| crate::protocol::Reply::Ok)?;
    let f = Fixture::new("live")?;
    let scope = f._temp.path().join("explore-readonly.json");
    fs::write(&scope, "{}")?;

    let mut thread = f.store.create("Explore readonly", f.adapter.clone())?;
    let turn_id = Uuid::new_v4().to_string();
    let mut context = f.context();
    context.session = Some(session.id.clone());
    context.policy = Some(crate::guided::Policy {
        mode: crate::guided::Mode::Explore,
        ..Default::default()
    });
    thread.turns.push(TurnRecord {
        id: turn_id.clone(),
        actor: "agent:explore-readonly@codex".into(),
        prompt: "Explore".into(),
        response: String::new(),
        inline: false,
        activity: vec![],
        links: vec![],
        context,
        status: TurnStatus::Running,
        scope: Some(scope.clone()),
        pending_cancel: false,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    f.store.save(&thread)?;

    // list_readonly MUST NOT cancel the Explore proposal or flip status to Failed.
    let readonly = f.store.list_readonly()?;
    assert_eq!(readonly.len(), 1);
    assert_eq!(readonly[0].turns[0].status, TurnStatus::Running);
    assert!(scope.exists(), "list_readonly must not mutate scope file");
    assert!(
        session.recorded().is_empty(),
        "list_readonly must NOT cancel an Explore proposal"
    );

    // rename MUST ALSO NOT cancel the Explore proposal or flip status to Failed.
    let renamed = f.store.rename(&thread.id, "Renamed Explore")?;
    assert_eq!(renamed.title, "Renamed Explore");
    assert_eq!(renamed.turns[0].status, TurnStatus::Running);
    assert!(
        scope.exists(),
        "rename must not run cancelling crash recovery"
    );
    assert!(
        session.recorded().is_empty(),
        "rename must NOT cancel an Explore proposal"
    );

    // Subsequent persist_recovered_reply succeeds cleanly and preserves the Explore proposal.
    let saved = f.store.persist_recovered_reply(RecoveredReply {
        thread_id: thread.id.clone(),
        turn_id,
        response: "Explore proposal complete.".into(),
        activity: vec![],
        links: vec![],
        status: TurnStatus::Complete,
    })?;
    assert_eq!(saved.title, "Renamed Explore");
    assert_eq!(saved.turns[0].status, TurnStatus::Complete);
    assert_eq!(saved.turns[0].response, "Explore proposal complete.");
    assert!(!scope.exists());
    assert!(session.recorded().is_empty());
    Ok(())
}

#[test]
fn is_turn_live_verifies_host_lock_and_socket_ownership() -> Result<()> {
    let f = Fixture::new("live")?;
    let mut thread = f.store.create("Liveness", f.adapter.clone())?;
    let turn_uuid = Uuid::new_v4();
    let other_uuid = Uuid::new_v4();
    thread.turns.push(TurnRecord {
        id: turn_uuid.to_string(),
        actor: "agent:live@codex".into(),
        prompt: "Run".into(),
        response: String::new(),
        inline: false,
        activity: vec![],
        links: vec![],
        context: f.context(),
        status: TurnStatus::Running,
        scope: None,
        pending_cancel: false,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    f.store.save(&thread)?;

    // Neither socket nor lock held -> host is dead.
    assert!(!f.store.is_turn_live(&thread.id, turn_uuid)?);

    // Holding the thread lock proves ownership ONLY for the matching running turn.
    let lease = f.store.lock(&thread.id)?;
    assert!(f.store.is_turn_live(&thread.id, turn_uuid)?);
    assert!(!f.store.is_turn_live(&thread.id, other_uuid)?);
    lease.unlock()?;
    assert!(!f.store.is_turn_live(&thread.id, turn_uuid)?);
    Ok(())
}

#[test]
fn failed_cancel_sidecar_retains_tombstone_and_stopped_session_prunes_cancel_markers() -> Result<()>
{
    let fail_cancel = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let fail_flag = fail_cancel.clone();
    let session = MockSession::start(move |_, _| {
        if fail_flag.load(std::sync::atomic::Ordering::SeqCst) {
            crate::protocol::Reply::Error {
                code: "conflict".into(),
                message: "live session temporarily refusing cancel".into(),
                cause: None,
            }
        } else {
            crate::protocol::Reply::Ok
        }
    })?;
    let f = Fixture::new("live")?;

    // Part A: Failed `.cancel` sidecar write during delete propagates error and retains `.deleted`.
    let mut thread = f.store.create("Delete sidecar fail", f.adapter.clone())?;
    let turn_id = Uuid::new_v4().to_string();
    let mut context = f.context();
    context.session = Some(session.id.clone());
    context.policy = Some(crate::guided::Policy {
        mode: crate::guided::Mode::Explore,
        ..Default::default()
    });
    thread.turns.push(TurnRecord {
        id: turn_id.clone(),
        actor: "agent:sidecar@codex".into(),
        prompt: "Explore".into(),
        response: String::new(),
        inline: false,
        activity: vec![],
        links: vec![],
        context: context.clone(),
        status: TurnStatus::Running,
        scope: None,
        pending_cancel: false,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    f.store.save(&thread)?;

    let tombstone_file = f.store.local_dir().join(format!("{}.deleted", thread.id));
    let cancel_file = f.store.local_dir().join(format!("{turn_id}.cancel"));
    // Block `.cancel` sidecar creation with a directory at the exact target path (EISDIR).
    fs::create_dir(&cancel_file)?;
    assert!(
        f.store.delete(&thread.id).is_err(),
        "delete must propagate .cancel sidecar write failure"
    );
    assert!(
        tombstone_file.exists(),
        ".deleted tombstone must be retained until cancellation succeeds or .cancel is written"
    );
    assert_eq!(session.recorded().len(), 1);

    // Next list() retries while blocker remains -> tombstone still retained.
    assert!(f.store.list()?.is_empty());
    assert!(tombstone_file.exists());
    assert_eq!(session.recorded().len(), 2);

    // Unblock `.cancel` while live session STILL refuses -> list() writes `.cancel` durably and removes `.deleted`.
    fs::remove_dir(&cancel_file)?;
    assert!(f.store.list()?.is_empty());
    assert!(!tombstone_file.exists());
    assert!(cancel_file.is_file());
    assert_eq!(session.recorded().len(), 3);

    // While live session continues returning RPC error, `.cancel` sidecar is kept and retried.
    assert!(f.store.list()?.is_empty());
    assert!(cancel_file.is_file());
    assert_eq!(session.recorded().len(), 4);

    // Part B: Permanently stopped session (socket absent -> NotFound) prunes `.cancel` sidecar
    // AND clears `TurnRecord.pending_cancel` cleanly!
    let mut pending_thread = f.store.create("Pending cancel", f.adapter.clone())?;
    let pending_turn = Uuid::new_v4().to_string();
    pending_thread.turns.push(TurnRecord {
        id: pending_turn.clone(),
        actor: "agent:pending@codex".into(),
        prompt: "Explore".into(),
        response: String::new(),
        inline: false,
        activity: vec![],
        links: vec![],
        context: context.clone(),
        status: TurnStatus::Failed("interrupted".into()),
        scope: None,
        pending_cancel: true,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    f.store.save(&pending_thread)?;

    // Stop the live session (removes its socket -> ErrorKind::NotFound).
    drop(session);
    let rows = f.store.list()?;
    assert!(
        !cancel_file.exists(),
        "permanently absent session must prune .cancel sidecar"
    );
    assert_eq!(rows.len(), 1);
    assert!(
        !f.store.read_saved(&pending_thread.id)?.turns[0].pending_cancel,
        "permanently absent session must clear TurnRecord.pending_cancel"
    );

    // Also test a stale socket file with no listener (ErrorKind::ConnectionRefused).
    let dead_session_id = Uuid::new_v4().simple().to_string();
    let dead_socket = crate::client::session_socket(&crate::client::root()?, &dead_session_id);
    {
        let _listener = std::os::unix::net::UnixListener::bind(&dead_socket)?;
        // Dropping listener without removing file leaves a stale socket -> ConnectionRefused.
    }
    let stale_turn = Uuid::new_v4().to_string();
    let stale_cancel = f.store.local_dir().join(format!("{stale_turn}.cancel"));
    fs::write(
        &stale_cancel,
        serde_json::to_vec(&json!({
            "turn_id": stale_turn,
            "actor": "agent:stale@codex",
            "session": dead_session_id
        }))?,
    )?;
    let _ = f.store.list()?;
    let _ = fs::remove_file(&dead_socket);
    assert!(
        !stale_cancel.exists(),
        "stale dead session socket (ConnectionRefused) must prune .cancel sidecar"
    );
    Ok(())
}

#[test]
fn list_readonly_errors_on_unreadable_thread_file_instead_of_omitting_it() -> Result<()> {
    let f = Fixture::new("live")?;
    let intact = f.store.create("Intact", f.adapter.clone())?;
    let unreadable = f.store.create("Unreadable", f.adapter.clone())?;
    let deleted = f.store.create("Deleted", f.adapter.clone())?;
    let tombstoned = f.store.create("Tombstoned", f.adapter.clone())?;

    // Confirmed deletion and deletion tombstones are legitimately omitted.
    f.store.delete(&deleted.id)?;
    let tomb_bytes = fs::read(f.store.local_dir().join(format!("{}.json", tombstoned.id)))?;
    fs::write(
        f.store
            .local_dir()
            .join(format!("{}.deleted", tombstoned.id)),
        &tomb_bytes,
    )?;

    let unreadable_path = f.store.local_dir().join(format!("{}.json", unreadable.id));
    let original_bytes = fs::read(&unreadable_path)?;

    // Case 1: Temporarily corrupted/truncated thread history fails list_readonly cleanly
    // instead of returning a partial list that looks like a confirmed deletion.
    fs::write(&unreadable_path, b"{")?;
    assert!(
        f.store.list_readonly().is_err(),
        "list_readonly must fail when a non-tombstoned thread file cannot be read"
    );

    // Case 2: PermissionDenied on a non-tombstoned thread file also fails list_readonly
    // cleanly (restore permissions before checking/cleanup).
    fs::write(&unreadable_path, &original_bytes)?;
    fs::set_permissions(&unreadable_path, fs::Permissions::from_mode(0o000))?;
    let perm_result = f.store.list_readonly();
    fs::set_permissions(&unreadable_path, fs::Permissions::from_mode(0o600))?;
    if unsafe { libc::geteuid() } != 0 {
        assert!(
            perm_result.is_err(),
            "list_readonly must fail on PermissionDenied instead of dropping the thread"
        );
    }

    // Once the thread file is readable again, list_readonly returns both intact threads
    // while continuing to omit genuinely deleted/tombstoned threads.
    let rows = f.store.list_readonly()?;
    let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&intact.id.as_str()));
    assert!(ids.contains(&unreadable.id.as_str()));
    assert!(!ids.contains(&deleted.id.as_str()));
    assert!(!ids.contains(&tombstoned.id.as_str()));
    Ok(())
}

#[test]
fn persist_recovered_reply_verifies_requested_turn_after_recovering_newer_turn_from_events()
-> Result<()> {
    let f = Fixture::new("live")?;
    let events_dir = f._temp.path().join("state/agent-events");
    let mut thread = f
        .store
        .create("Event recovery mismatch", f.adapter.clone())?;
    let turn_a = Uuid::new_v4().to_string();
    let turn_b = Uuid::new_v4().to_string();

    // Another client already marked turn A interrupted and started turn B (running on disk
    // with a completed event log).
    thread.turns.push(TurnRecord {
        id: turn_a.clone(),
        actor: "agent:test@codex".into(),
        prompt: "First".into(),
        response: String::new(),
        inline: false,
        activity: vec![],
        links: vec![],
        context: f.context(),
        status: TurnStatus::Failed("interrupted by another client".into()),
        scope: None,
        pending_cancel: false,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    thread.turns.push(TurnRecord {
        id: turn_b.clone(),
        actor: "agent:test@codex".into(),
        prompt: "Second".into(),
        response: String::new(),
        inline: false,
        activity: vec![],
        links: vec![],
        context: f.context(),
        status: TurnStatus::Running,
        scope: None,
        pending_cancel: false,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    f.store.save(&thread)?;
    write_event_log(
        &events_dir,
        &turn_b,
        &[
            TurnEvent::Text("Completed reply B".into()),
            TurnEvent::Finished(TurnStatus::Complete),
        ],
    )?;

    // Persisting client 1's retained unsaved reply A MUST recover B without losing it AND
    // MUST still reject A because A already finished with a conflicting status/response!
    let err = f
        .store
        .persist_recovered_reply(RecoveredReply {
            thread_id: thread.id.clone(),
            turn_id: turn_a.clone(),
            response: "Client 1 retained reply A".into(),
            activity: vec![],
            links: vec![],
            status: TurnStatus::Complete,
        })
        .unwrap_err();
    assert_eq!(
        user_error(&err, "fallback"),
        "The turn already finished with a different result."
    );
    let saved = f.store.read_saved(&thread.id)?;
    assert_eq!(
        saved.turns[0].status,
        TurnStatus::Failed("interrupted by another client".into())
    );
    assert_eq!(saved.turns[0].response, "");
    assert_eq!(saved.turns[1].status, TurnStatus::Complete);
    assert_eq!(saved.turns[1].response, "Completed reply B");

    // Case 2: Event log recovers the SAME turn_id with a conflicting status/response -> MUST error.
    let turn_c = Uuid::new_v4().to_string();
    let mut thread_c = f
        .store
        .create("Same turn event mismatch", f.adapter.clone())?;
    thread_c.turns.push(TurnRecord {
        id: turn_c.clone(),
        actor: "agent:test@codex".into(),
        prompt: "Third".into(),
        response: String::new(),
        inline: false,
        activity: vec![],
        links: vec![],
        context: f.context(),
        status: TurnStatus::Running,
        scope: None,
        pending_cancel: false,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    f.store.save(&thread_c)?;
    write_event_log(
        &events_dir,
        &turn_c,
        &[
            TurnEvent::Text("Partial crash".into()),
            TurnEvent::Finished(TurnStatus::Failed("crashed".into())),
        ],
    )?;
    assert!(
        f.store
            .persist_recovered_reply(RecoveredReply {
                thread_id: thread_c.id.clone(),
                turn_id: turn_c,
                response: "Different complete reply".into(),
                activity: vec![],
                links: vec![],
                status: TurnStatus::Complete,
            })
            .is_err()
    );

    // Case 3: Event log recovers the requested turn_id with matching status & response -> Ok!
    let turn_d = Uuid::new_v4().to_string();
    let mut thread_d = f
        .store
        .create("Matching event recovery", f.adapter.clone())?;
    thread_d.turns.push(TurnRecord {
        id: turn_d.clone(),
        actor: "agent:test@codex".into(),
        prompt: "Fourth".into(),
        response: String::new(),
        inline: false,
        activity: vec![],
        links: vec![],
        context: f.context(),
        status: TurnStatus::Running,
        scope: None,
        pending_cancel: false,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    f.store.save(&thread_d)?;
    write_event_log(
        &events_dir,
        &turn_d,
        &[
            TurnEvent::Text("Exact match".into()),
            TurnEvent::Finished(TurnStatus::Complete),
        ],
    )?;
    let ok = f.store.persist_recovered_reply(RecoveredReply {
        thread_id: thread_d.id.clone(),
        turn_id: turn_d,
        response: "Exact match".into(),
        activity: vec![],
        links: vec![],
        status: TurnStatus::Complete,
    })?;
    assert_eq!(ok.turns[0].status, TurnStatus::Complete);
    assert_eq!(ok.turns[0].response, "Exact match");
    Ok(())
}

#[test]
fn list_readonly_does_not_substitute_obsolete_recovery_copy_for_unreadable_primary_or_recovery_dir_errors()
-> Result<()> {
    let f = Fixture::new("load")?;
    let rt = f.runtime();
    let turn_a = f.start(&rt, None, "unwritable history", false)?;
    assert_eq!(finish(&turn_a)?.0, TurnStatus::Complete);
    let sidecar_dir = f
        ._temp
        .path()
        .join("state/reply-recovery")
        .join(f.store.local_dir().file_name().unwrap());
    let recovery_file = sidecar_dir.join(format!("{}.json", turn_a.id));
    let primary_file = f.store.local_dir().join(format!("{}.json", turn_a.id));
    assert!(recovery_file.exists());

    // Leave obsolete recovery copy (Turn A only) behind by making recovery dir read-only,
    // then complete Turn B in primary history.
    fs::set_permissions(&sidecar_dir, fs::Permissions::from_mode(0o500))?;
    fs::set_permissions(f.store.local_dir(), fs::Permissions::from_mode(0o700))?;
    let turn_b = f.start(&rt, Some(&turn_a.id), "follow-up B", false)?;
    assert_eq!(finish(&turn_b)?.0, TurnStatus::Complete);
    assert!(recovery_file.exists());
    let primary_bytes = fs::read(&primary_file)?;

    // Sanity: when primary history is readable, list_readonly merges cleanly and keeps Turn B.
    let healthy = f.store.list_readonly()?;
    assert_eq!(healthy.len(), 1);
    assert_eq!(healthy[0].turns.len(), 2);
    assert_eq!(healthy[0].turns[1].response, "follow-up B");

    // 1. Primary file exists but fails to parse (truncated JSON): list_readonly MUST propagate
    // the error instead of substituting obsolete recovery copy (Turn A only)!
    fs::write(&primary_file, b"{")?;
    assert!(
        f.store.list_readonly().is_err(),
        "list_readonly must propagate primary parse error instead of returning stale recovery copy"
    );
    assert!(
        f.store.read_latest(&turn_a.id).is_err(),
        "read_latest must propagate primary parse error instead of returning stale recovery copy"
    );
    // Display-only startup list() still falls back to showing the recovered Turn A copy.
    let display_rows = f.store.list()?;
    assert_eq!(display_rows.len(), 1);
    assert_eq!(display_rows[0].turns.len(), 1);
    assert_eq!(display_rows[0].turns[0].response, "unwritable history");

    // 2. Primary file exists with PermissionDenied: list_readonly MUST propagate the error.
    fs::write(&primary_file, &primary_bytes)?;
    fs::set_permissions(&primary_file, fs::Permissions::from_mode(0o000))?;
    let perm_res = f.store.list_readonly();
    fs::set_permissions(&primary_file, fs::Permissions::from_mode(0o600))?;
    if unsafe { libc::geteuid() } != 0 {
        assert!(
            perm_res.is_err(),
            "list_readonly must propagate primary PermissionDenied instead of returning stale recovery copy"
        );
    }

    // 3. Merge failure (recovery copy references an unknown turn ID not present in primary):
    // list_readonly MUST propagate the merge error instead of returning the recovery copy.
    fs::set_permissions(&sidecar_dir, fs::Permissions::from_mode(0o700))?;
    let recovery_bytes = fs::read(&recovery_file)?;
    let mut mismatched_recovery: AgentThread = serde_json::from_slice(&recovery_bytes)?;
    mismatched_recovery.turns[0].id = Uuid::new_v4().to_string();
    fs::write(&recovery_file, serde_json::to_vec(&mismatched_recovery)?)?;
    assert!(
        f.store.list_readonly().is_err(),
        "list_readonly must propagate recovery merge error instead of returning stale recovery copy"
    );
    fs::write(&recovery_file, &recovery_bytes)?;

    // 4. Recovery-directory enumeration failure (PermissionDenied on sidecar_dir):
    // list_readonly MUST propagate the error instead of silently ignoring recovery copies.
    fs::set_permissions(&sidecar_dir, fs::Permissions::from_mode(0o000))?;
    let enum_res = f.store.list_readonly();
    fs::set_permissions(&sidecar_dir, fs::Permissions::from_mode(0o700))?;
    if unsafe { libc::geteuid() } != 0 {
        assert!(
            enum_res.is_err(),
            "list_readonly must propagate recovery directory enumeration errors"
        );
    }

    // 5. Genuine ErrorKind::NotFound on primary history file STILL allows recovery fallback!
    fs::remove_file(&primary_file)?;
    let recovered_only = f.store.list_readonly()?;
    assert_eq!(recovered_only.len(), 1);
    assert_eq!(recovered_only[0].id, turn_a.id);
    assert_eq!(recovered_only[0].turns[0].response, "unwritable history");
    Ok(())
}

#[test]
fn list_readonly_errors_when_recovery_dir_or_parent_is_not_a_directory() -> Result<()> {
    let f = Fixture::new("load")?;
    let rt = f.runtime();
    let healthy = f.store.create("Healthy ordinary", f.adapter.clone())?;
    let healthy_turn = f.start(&rt, Some(&healthy.id), "ordinary ok", false)?;
    assert_eq!(finish(&healthy_turn)?.0, TurnStatus::Complete);

    // Create a recovery-only thread by triggering an unwritable primary save and removing primary file.
    let recovered_turn = f.start(&rt, None, "unwritable history", false)?;
    assert_eq!(finish(&recovered_turn)?.0, TurnStatus::Complete);
    fs::set_permissions(f.store.local_dir(), fs::Permissions::from_mode(0o700))?;
    let recovery_root = f._temp.path().join("state/reply-recovery");
    let sidecar_dir = recovery_root.join(f.store.local_dir().file_name().unwrap());
    let recovery_file = sidecar_dir.join(format!("{}.json", recovered_turn.id));
    let primary_recovered = f
        .store
        .local_dir()
        .join(format!("{}.json", recovered_turn.id));
    assert!(recovery_file.exists());
    fs::remove_file(&primary_recovered)?;

    // Sanity: before blocking, list_readonly sees both healthy and recovery-only threads.
    assert_eq!(f.store.list_readonly()?.len(), 2);

    // Case 1: The project recovery directory path itself is replaced with a regular file
    // (ErrorKind::NotADirectory). list_readonly MUST fail instead of omitting recovery-only threads!
    let backup_dir = f._temp.path().join("state/reply-recovery-backup");
    fs::rename(&sidecar_dir, &backup_dir)?;
    fs::write(&sidecar_dir, b"not a directory")?;
    let err = f
        .store
        .list_readonly()
        .expect_err("list_readonly must fail when recovery dir is a regular file");
    assert!(
        err.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotADirectory)
        }),
        "expected NotADirectory in error chain, got: {err:#}"
    );
    // Startup list() still preserves access to healthy ordinary history!
    let startup_rows = f.store.list()?;
    assert_eq!(startup_rows.len(), 1);
    assert_eq!(startup_rows[0].id, healthy.id);

    // Case 2: A parent component (`state/reply-recovery`) is replaced with a regular file.
    fs::remove_file(&sidecar_dir)?;
    fs::remove_dir(&recovery_root)?;
    fs::write(&recovery_root, b"not a directory")?;
    let parent_err = f
        .store
        .list_readonly()
        .expect_err("list_readonly must fail when reply-recovery parent is a regular file");
    assert!(
        parent_err.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotADirectory)
        }),
        "expected NotADirectory in parent error chain, got: {parent_err:#}"
    );
    // Startup list() still works for healthy ordinary history.
    assert_eq!(f.store.list()?.len(), 1);

    // Case 3: Genuine absence (ErrorKind::NotFound) succeeds cleanly.
    fs::remove_file(&recovery_root)?;
    let absent_rows = f.store.list_readonly()?;
    assert_eq!(absent_rows.len(), 1);
    assert_eq!(absent_rows[0].id, healthy.id);

    // Restore recovery dir and confirm recovery-only thread reappears.
    fs::create_dir(&recovery_root)?;
    fs::set_permissions(&recovery_root, fs::Permissions::from_mode(0o700))?;
    fs::rename(&backup_dir, &sidecar_dir)?;
    assert_eq!(f.store.list_readonly()?.len(), 2);
    Ok(())
}

#[test]
fn committed_deletion_marker_between_recovery_load_and_primary_read_never_resurrects_history()
-> Result<()> {
    let f = Fixture::new("load")?;
    let rt = f.runtime();
    let turn_a = f.start(&rt, None, "unwritable history", false)?;
    assert_eq!(finish(&turn_a)?.0, TurnStatus::Complete);
    let sidecar_dir = f
        ._temp
        .path()
        .join("state/reply-recovery")
        .join(f.store.local_dir().file_name().unwrap());
    let recovery_file = sidecar_dir.join(format!("{}.json", turn_a.id));
    let primary_file = f.store.local_dir().join(format!("{}.json", turn_a.id));
    let tombstone_file = f.store.local_dir().join(format!("{}.deleted", turn_a.id));
    assert!(recovery_file.exists());

    // Leave obsolete recovery copy (Turn A only) behind while Turn B saves to primary.
    fs::set_permissions(&sidecar_dir, fs::Permissions::from_mode(0o500))?;
    fs::set_permissions(f.store.local_dir(), fs::Permissions::from_mode(0o700))?;
    let turn_b = f.start(&rt, Some(&turn_a.id), "turn B", false)?;
    assert_eq!(finish(&turn_b)?.0, TurnStatus::Complete);
    assert!(recovery_file.exists());
    let primary_bytes = fs::read(&primary_file)?;
    fs::set_permissions(&sidecar_dir, fs::Permissions::from_mode(0o700))?;
    let recovery_bytes = fs::read(&recovery_file)?;

    // Case 1: Deletion tombstone is committed AFTER recovery copy is loaded and BEFORE
    // primary read runs (primary file still exists). MUST fail instead of returning obsolete A!
    let err1 = f
        .store
        .read_latest_with(
            &turn_a.id,
            &mut TestHooks {
                after_recovery_load: Some(Box::new(|| {
                    fs::write(&tombstone_file, &primary_bytes)?;
                    Ok(())
                })),
                ..Default::default()
            },
        )
        .expect_err("committed deletion marker must block recovery fallback");
    assert!(
        err1.downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    );
    fs::remove_file(&tombstone_file)?;

    // Case 2: Deletion tombstone is committed AND primary file is removed between recovery
    // load and primary read. MUST fail instead of treating deletion as missing primary!
    let err2 = f
        .store
        .read_latest_with(
            &turn_a.id,
            &mut TestHooks {
                after_recovery_load: Some(Box::new(|| {
                    fs::write(&tombstone_file, &primary_bytes)?;
                    fs::remove_file(&primary_file)?;
                    Ok(())
                })),
                ..Default::default()
            },
        )
        .expect_err("committed deletion marker with removed primary must block recovery fallback");
    assert!(
        err2.downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    );
    fs::remove_file(&tombstone_file)?;
    fs::write(&primary_file, &primary_bytes)?;

    // Case 3: Display path (`display_thread`) ALSO must never fall back to recovery copy
    // when a deletion marker was committed after recovery copy load!
    let err3 = f
        .store
        .display_thread_with(
            &turn_a.id,
            &mut TestHooks {
                after_recovery_load: Some(Box::new(|| {
                    fs::write(&tombstone_file, &primary_bytes)?;
                    Ok(())
                })),
                ..Default::default()
            },
        )
        .expect_err("display_thread must never resurrect a deleted thread from recovery copy");
    assert!(
        err3.downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    );
    fs::remove_file(&tombstone_file)?;

    // Case 4: Another client completes a FULL deletion (writes tombstone, clears recovery
    // copy, deletes primary, removes tombstone) between recovery load and primary read!
    // MUST still return Err and never resurrect obsolete recovery copy A!
    let store_for_delete = f.store.clone();
    let id_for_delete = turn_a.id.clone();
    let err4 = f
        .store
        .read_latest_with(
            &turn_a.id,
            &mut TestHooks {
                after_recovery_load: Some(Box::new(move || {
                    store_for_delete.delete(&id_for_delete)?;
                    Ok(())
                })),
                ..Default::default()
            },
        )
        .expect_err("completed concurrent delete must never resurrect obsolete recovery copy");
    assert!(
        err4.downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    );

    // Case 5: Genuine filesystem absence of primary file (NO tombstone, recovery copy present)
    // STILL permits recovery fallback!
    fs::write(&recovery_file, &recovery_bytes)?;
    fs::set_permissions(&recovery_file, fs::Permissions::from_mode(0o600))?;
    let fallback = f.store.read_latest(&turn_a.id)?;
    assert_eq!(fallback.turns.len(), 1);
    assert_eq!(fallback.turns[0].response, "unwritable history");
    Ok(())
}

#[test]
fn persist_recovered_reply_propagates_unreadable_event_log_error_without_overwriting_running_turn()
-> Result<()> {
    let f = Fixture::new("live")?;
    let events_dir = f._temp.path().join("state/agent-events");
    let mut thread = f.store.create("Protected event log", f.adapter.clone())?;
    let turn_id = Uuid::new_v4().to_string();
    thread.turns.push(TurnRecord {
        id: turn_id.clone(),
        actor: "agent:test@codex".into(),
        prompt: "Original prompt".into(),
        response: String::new(),
        inline: false,
        activity: vec![],
        links: vec![],
        context: f.context(),
        status: TurnStatus::Running,
        scope: None,
        pending_cancel: false,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    f.store.save(&thread)?;
    write_event_log(
        &events_dir,
        &turn_id,
        &[
            TurnEvent::Text("Original completed result".into()),
            TurnEvent::Finished(TurnStatus::Complete),
        ],
    )?;
    let log_path = event_log::events_path_in(&events_dir, &turn_id)?;

    // Case 1: Deny read permission on completed event log -> conflicting persist_recovered_reply
    // MUST return Err and leave the Running record untouched!
    if unsafe { libc::geteuid() } != 0 {
        fs::set_permissions(&log_path, fs::Permissions::from_mode(0o000))?;
        let err = f
            .store
            .persist_recovered_reply(RecoveredReply {
                thread_id: thread.id.clone(),
                turn_id: turn_id.clone(),
                response: "Conflicting stale reply".into(),
                activity: vec![],
                links: vec![],
                status: TurnStatus::Failed("stale timeout".into()),
            })
            .expect_err("unreadable event log must fail persist_recovered_reply");
        fs::set_permissions(&log_path, fs::Permissions::from_mode(0o600))?;
        assert!(
            user_error(&err, "fallback").contains("agent event log"),
            "unexpected error: {err:#}"
        );
        let still_running = f.store.read_saved(&thread.id)?;
        assert_eq!(still_running.turns[0].status, TurnStatus::Running);
        assert_eq!(still_running.turns[0].response, "");
    }

    // Case 2: Blocked event log directory (NotADirectory, works even under root) ALSO
    // propagates Err without overwriting the Running record.
    let backup_events = f._temp.path().join("state/agent-events-backup");
    fs::rename(&events_dir, &backup_events)?;
    fs::write(&events_dir, b"blocked")?;
    let blocked_err = f
        .store
        .persist_recovered_reply(RecoveredReply {
            thread_id: thread.id.clone(),
            turn_id: turn_id.clone(),
            response: "Conflicting reply while blocked".into(),
            activity: vec![],
            links: vec![],
            status: TurnStatus::Complete,
        })
        .expect_err("blocked event log dir must fail persist_recovered_reply");
    fs::remove_file(&events_dir)?;
    fs::rename(&backup_events, &events_dir)?;
    assert!(
        user_error(&blocked_err, "fallback").contains("agent event log"),
        "unexpected error: {blocked_err:#}"
    );
    let still_running = f.store.read_saved(&thread.id)?;
    assert_eq!(still_running.turns[0].status, TurnStatus::Running);
    assert_eq!(still_running.turns[0].response, "");

    // After restoring access, original completed result is recovered cleanly and conflicting
    // replies are still rejected!
    let conflict_err = f
        .store
        .persist_recovered_reply(RecoveredReply {
            thread_id: thread.id.clone(),
            turn_id,
            response: "Conflicting stale reply".into(),
            activity: vec![],
            links: vec![],
            status: TurnStatus::Failed("stale timeout".into()),
        })
        .expect_err("conflicting reply must be rejected after event log recovery");
    assert_eq!(
        user_error(&conflict_err, "fallback"),
        "The turn already finished with a different result."
    );
    let recovered = f.store.read_saved(&thread.id)?;
    assert_eq!(recovered.turns[0].status, TurnStatus::Complete);
    assert_eq!(recovered.turns[0].response, "Original completed result");
    Ok(())
}

#[test]
fn deleted_thread_never_reappears_on_display_or_startup_after_complete_deletion_or_held_lock()
-> Result<()> {
    let f = Fixture::new("load")?;
    let rt = f.runtime();
    let turn_a = f.start(&rt, None, "unwritable history", false)?;
    assert_eq!(finish(&turn_a)?.0, TurnStatus::Complete);
    let sidecar_dir = f
        ._temp
        .path()
        .join("state/reply-recovery")
        .join(f.store.local_dir().file_name().unwrap());
    let recovery_file = sidecar_dir.join(format!("{}.json", turn_a.id));
    let primary_file = f.store.local_dir().join(format!("{}.json", turn_a.id));
    let tombstone_file = f.store.local_dir().join(format!("{}.deleted", turn_a.id));
    assert!(recovery_file.exists());

    // Leave obsolete recovery copy (Turn A) behind while Turn B saves to primary.
    fs::set_permissions(&sidecar_dir, fs::Permissions::from_mode(0o500))?;
    fs::set_permissions(f.store.local_dir(), fs::Permissions::from_mode(0o700))?;
    let turn_b = f.start(&rt, Some(&turn_a.id), "turn B", false)?;
    assert_eq!(finish(&turn_b)?.0, TurnStatus::Complete);
    assert!(recovery_file.exists());
    let primary_bytes = fs::read(&primary_file)?;
    fs::set_permissions(&sidecar_dir, fs::Permissions::from_mode(0o700))?;
    let recovery_bytes = fs::read(&recovery_file)?;

    // Case 1 (P2.1): Display read (`display_thread_with` / `display_thread`) when another client
    // completes FULL deletion (writing tombstone, clearing recovery & primary, and removing
    // tombstone) between recovery load and primary read MUST return Err (is_deleted + NotFound)
    // and NEVER fall back to obsolete recovery copy A!
    let store_for_display_delete = f.store.clone();
    let id_for_display_delete = turn_a.id.clone();
    let display_err = f
        .store
        .display_thread_with(
            &turn_a.id,
            &mut TestHooks {
                after_recovery_load: Some(Box::new(move || {
                    store_for_display_delete.delete(&id_for_display_delete)?;
                    Ok(())
                })),
                ..Default::default()
            },
        )
        .expect_err("display_thread must never fall back to recovery copy after complete deletion");
    assert!(storage::is_deleted(&display_err));
    assert!(storage::is_deleted(&display_err.context("outer context")));
    assert!(!tombstone_file.exists());
    assert!(!recovery_file.exists());
    assert!(!primary_file.exists());

    // Case 2: Strict read (`read_latest_with`) after complete deletion also returns deleted Err.
    fs::write(&primary_file, &primary_bytes)?;
    fs::write(&recovery_file, &recovery_bytes)?;
    fs::set_permissions(&recovery_file, fs::Permissions::from_mode(0o600))?;
    let store_for_strict_delete = f.store.clone();
    let id_for_strict_delete = turn_a.id.clone();
    let strict_err = f
        .store
        .read_latest_with(
            &turn_a.id,
            &mut TestHooks {
                after_recovery_load: Some(Box::new(move || {
                    store_for_strict_delete.delete(&id_for_strict_delete)?;
                    Ok(())
                })),
                ..Default::default()
            },
        )
        .expect_err("strict read must never resurrect obsolete recovery copy after deletion");
    assert!(storage::is_deleted(&strict_err));

    // Case 3: Startup `open_thread` when another client completes full deletion after recovery load.
    fs::write(&primary_file, &primary_bytes)?;
    fs::write(&recovery_file, &recovery_bytes)?;
    fs::set_permissions(&recovery_file, fs::Permissions::from_mode(0o600))?;
    let store_for_open_delete = f.store.clone();
    let id_for_open_delete = turn_a.id.clone();
    let open_after_delete_err = f
        .store
        .open_thread_with(
            &turn_a.id,
            true,
            &mut TestHooks {
                after_recovery_load: Some(Box::new(move || {
                    store_for_open_delete.delete(&id_for_open_delete)?;
                    Ok(())
                })),
                ..Default::default()
            },
        )
        .expect_err("startup open_thread must not return deleted thread after complete deletion");
    assert!(storage::is_deleted(&open_after_delete_err));

    // Case 4: Startup `open_thread` when another client acquires the thread lock and commits the
    // deletion tombstone AFTER `display_thread` ran and BEFORE `repair()` calls `try_lock()`
    // (leaving the deletion lock held so `try_lock()` gets WouldBlock). Startup MUST NOT retain
    // the deleted thread!
    fs::write(&primary_file, &primary_bytes)?;
    fs::write(&recovery_file, &recovery_bytes)?;
    fs::set_permissions(&recovery_file, fs::Permissions::from_mode(0o600))?;
    let mut held_lock = None;
    let store_for_lock = f.store.clone();
    let id_for_lock = turn_a.id.clone();
    let tomb_for_lock = tombstone_file.clone();
    let bytes_for_lock = primary_bytes.clone();
    let held_lock_err = f
        .store
        .open_thread_with(
            &turn_a.id,
            true,
            &mut TestHooks {
                before_repair: Some(Box::new(|| {
                    let lease = store_for_lock.lease(&id_for_lock)?;
                    lease.try_lock()?;
                    fs::write(&tomb_for_lock, &bytes_for_lock)?;
                    held_lock = Some(lease);
                    Ok(())
                })),
                ..Default::default()
            },
        )
        .expect_err(
            "startup open_thread must not return thread while deletion lock + tombstone are held",
        );
    assert!(storage::is_deleted(&held_lock_err));
    drop(held_lock);
    // Case 5 (P2.1): Primary-only completed thread (no recovery copy) deleted completely
    // after startup reads the row and before final checks (removing primary and tombstone)
    // MUST return Err(is_deleted) instead of reappearing on startup.
    let primary_only = f.store.create("Primary Only", f.adapter.clone())?;
    let primary_only_turn = f.start(&rt, Some(&primary_only.id), "primary only reply", false)?;
    assert_eq!(finish(&primary_only_turn)?.0, TurnStatus::Complete);
    let primary_only_file = f
        .store
        .local_dir()
        .join(format!("{}.json", primary_only.id));
    let primary_only_bytes = fs::read(&primary_only_file)?;
    assert!(
        !sidecar_dir
            .join(format!("{}.json", primary_only.id))
            .exists()
    );

    for check_recovery in [false, true] {
        fs::write(&primary_only_file, &primary_only_bytes)?;
        let store_for_primary_delete = f.store.clone();
        let id_for_primary_delete = primary_only.id.clone();
        let err = f
            .store
            .open_thread_with(
                &primary_only.id,
                check_recovery,
                &mut TestHooks {
                    before_repair: Some(Box::new(move || {
                        store_for_primary_delete.delete(&id_for_primary_delete)?;
                        Ok(())
                    })),
                    ..Default::default()
                },
            )
            .expect_err("startup open_thread must not return deleted primary-only thread");
        assert!(storage::is_deleted(&err));
        assert!(!primary_only_file.exists());
        assert!(
            !f.store
                .local_dir()
                .join(format!("{}.deleted", primary_only.id))
                .exists()
        );
    }

    // Case 6 (P2.1): Early event-log read error return path in startup `open_thread` MUST
    // apply the exact same primary/tombstone deletion check when concurrent deletion finishes!
    if unsafe { libc::geteuid() } != 0 {
        let mut running_primary_only: AgentThread = serde_json::from_slice(&primary_only_bytes)?;
        let running_turn_id = running_primary_only.turns[0].id.clone();
        running_primary_only.turns[0].status = TurnStatus::Running;
        f.store.save(&running_primary_only)?;
        let events_dir = f._temp.path().join("state/agent-events");
        let log_path = write_event_log(
            &events_dir,
            &running_turn_id,
            &[
                TurnEvent::Text("in progress".into()),
                TurnEvent::Finished(TurnStatus::Complete),
            ],
        )?;
        fs::set_permissions(&log_path, fs::Permissions::from_mode(0o000))?;
        let store_for_event_err_delete = f.store.clone();
        let id_for_event_err_delete = primary_only.id.clone();
        let log_for_cleanup = log_path.clone();
        let early_err_res = f.store.open_thread_with(
            &primary_only.id,
            false,
            &mut TestHooks {
                on_event_log_error: Some(Box::new(move || {
                    let _ =
                        fs::set_permissions(&log_for_cleanup, fs::Permissions::from_mode(0o600));
                    store_for_event_err_delete.delete(&id_for_event_err_delete)?;
                    Ok(())
                })),
                ..Default::default()
            },
        );
        let _ = fs::set_permissions(&log_path, fs::Permissions::from_mode(0o600));
        let early_err = early_err_res.expect_err(
            "startup open_thread early event-log error path must not return deleted primary-only thread",
        );
        assert!(storage::is_deleted(&early_err));
        assert!(!primary_only_file.exists());
    }

    assert!(f.store.list()?.is_empty());
    Ok(())
}

#[test]
fn interrupted_deletion_retains_tombstone_when_recovery_parent_is_not_a_directory() -> Result<()> {
    let f = Fixture::new("live")?;
    let state = f._temp.path().join("state");
    let events_dir = state.join("agent-events");
    let rt = f.runtime();
    let turn = f.start(&rt, None, "unwritable history", false)?;
    assert_eq!(finish(&turn)?.0, TurnStatus::Complete);
    let recovery_root = state.join("reply-recovery");
    let recovery_dir = recovery_root.join(f.store.local_dir().file_name().unwrap());
    let recovery_file = recovery_dir.join(format!("{}.json", turn.id));
    let primary_file = f.store.local_dir().join(format!("{}.json", turn.id));
    let tombstone_file = f.store.local_dir().join(format!("{}.deleted", turn.id));
    assert!(recovery_file.exists());
    assert!(primary_file.exists());
    let log = write_event_log(
        &events_dir,
        &turn.id,
        &[
            TurnEvent::Text("unwritable history".into()),
            TurnEvent::Finished(TurnStatus::Complete),
        ],
    )?;
    let done = event_log::done_marker_path_in(&events_dir, &turn.id)?;
    assert!(done.exists());

    // Interrupt deletion after durable tombstone commit by making recovery_dir read-only.
    fs::set_permissions(f.store.local_dir(), fs::Permissions::from_mode(0o700))?;
    fs::set_permissions(&recovery_dir, fs::Permissions::from_mode(0o500))?;
    assert!(f.store.delete(&turn.id).is_err());
    assert!(tombstone_file.exists());
    assert!(recovery_file.exists());

    // Replace recovery parent directory (`state/reply-recovery`) with a regular file (NotADirectory).
    let backup_root = state.join("reply-recovery-backup");
    fs::set_permissions(&recovery_dir, fs::Permissions::from_mode(0o700))?;
    fs::rename(&recovery_root, &backup_root)?;
    fs::write(&recovery_root, b"not a directory")?;

    // Startup cleanup (`list()`) MUST retain the deletion tombstone instead of treating
    // NotADirectory as absence and deleting `.deleted` while the recovery copy still exists!
    assert!(f.store.list()?.is_empty());
    assert!(
        tombstone_file.exists(),
        "NotADirectory on recovery parent must NOT remove durable deletion tombstone"
    );
    let retry_err = f
        .store
        .delete(&turn.id)
        .expect_err("retrying tombstoned delete while recovery parent is a file must fail");
    assert!(
        retry_err.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotADirectory)
        }),
        "expected NotADirectory, got: {retry_err:#}"
    );
    assert!(tombstone_file.exists());

    // Also test replacing the project recovery directory itself with a regular file.
    fs::remove_file(&recovery_root)?;
    fs::create_dir(&recovery_root)?;
    fs::set_permissions(&recovery_root, fs::Permissions::from_mode(0o700))?;
    fs::write(&recovery_dir, b"not a directory")?;
    assert!(f.store.list()?.is_empty());
    assert!(
        tombstone_file.exists(),
        "NotADirectory on project recovery dir must NOT remove durable deletion tombstone"
    );
    fs::remove_file(&recovery_dir)?;
    fs::remove_dir(&recovery_root)?;

    // Restore original recovery directory (still containing the recovery copy!):
    // next list() resumes cleanup cleanly and NEVER resurrects the deleted thread.
    fs::rename(&backup_root, &recovery_root)?;
    assert!(recovery_file.exists());
    assert!(f.store.list()?.is_empty());
    assert!(!recovery_file.exists());
    assert!(!primary_file.exists());
    assert!(!log.exists());
    assert!(!done.exists());
    assert!(!tombstone_file.exists());
    // Subsequent list after cleanup stays empty too.
    assert!(f.store.list()?.is_empty());
    Ok(())
}

#[test]
fn delete_aborts_strictly_on_unreadable_corrupt_or_unmergeable_primary_preserving_newer_turns()
-> Result<()> {
    let session = MockSession::start(|_, _| crate::protocol::Reply::Ok)?;
    let f = Fixture::new("load")?;
    let events_dir = f._temp.path().join("state/agent-events");
    let rt = f.runtime();
    let turn_a = f.start(&rt, None, "unwritable history", false)?;
    assert_eq!(finish(&turn_a)?.0, TurnStatus::Complete);
    let sidecar_dir = f
        ._temp
        .path()
        .join("state/reply-recovery")
        .join(f.store.local_dir().file_name().unwrap());
    let recovery_file = sidecar_dir.join(format!("{}.json", turn_a.id));
    let primary_file = f.store.local_dir().join(format!("{}.json", turn_a.id));
    let tombstone_file = f.store.local_dir().join(format!("{}.deleted", turn_a.id));
    assert!(recovery_file.exists());

    // Leave obsolete recovery copy (Turn A only) behind, then write Turn B (with a pending
    // session cancellation and its own event log) to primary history.
    fs::set_permissions(&sidecar_dir, fs::Permissions::from_mode(0o500))?;
    fs::set_permissions(f.store.local_dir(), fs::Permissions::from_mode(0o700))?;
    let mut primary = f.store.read_latest(&turn_a.id)?;
    let turn_b_id = Uuid::new_v4().to_string();
    let mut context_b = f.context();
    context_b.session = Some(session.id.clone());
    context_b.policy = Some(crate::guided::Policy {
        mode: crate::guided::Mode::Explore,
        ..Default::default()
    });
    primary.turns.push(TurnRecord {
        id: turn_b_id.clone(),
        actor: "agent:turn-b@codex".into(),
        prompt: "Turn B".into(),
        response: "Turn B done".into(),
        inline: false,
        activity: vec![],
        links: vec![],
        context: context_b,
        status: TurnStatus::Failed("interrupted".into()),
        scope: None,
        pending_cancel: true,
        session: None,
        inherited: false,
        notebook_branch: None,
    });
    f.store.save(&primary)?;
    let primary_bytes = fs::read(&primary_file)?;
    let log_a = write_event_log(
        &events_dir,
        &turn_a.id,
        &[
            TurnEvent::Text("unwritable history".into()),
            TurnEvent::Finished(TurnStatus::Complete),
        ],
    )?;
    let log_b = write_event_log(
        &events_dir,
        &turn_b_id,
        &[
            TurnEvent::Text("Turn B done".into()),
            TurnEvent::Finished(TurnStatus::Complete),
        ],
    )?;
    let done_b = event_log::done_marker_path_in(&events_dir, &turn_b_id)?;
    assert!(log_a.exists());
    assert!(log_b.exists());
    assert!(done_b.exists());

    fs::set_permissions(&sidecar_dir, fs::Permissions::from_mode(0o700))?;
    let recovery_bytes = fs::read(&recovery_file)?;

    // Case 1: Primary fails to parse (truncated JSON). Deletion MUST abort cleanly instead of
    // falling back to obsolete recovery copy A and omitting Turn B from cleanup/cancellation!
    fs::write(&primary_file, b"{")?;
    assert!(
        f.store.delete(&turn_a.id).is_err(),
        "delete must abort on primary parse failure instead of falling back to recovery copy A"
    );
    assert!(!tombstone_file.exists());
    assert!(recovery_file.exists());
    assert!(primary_file.exists());
    assert!(log_b.exists());
    assert!(done_b.exists());
    assert!(session.recorded().is_empty());

    // Case 2: Primary read fails with PermissionDenied (non-root). Deletion MUST abort cleanly!
    fs::write(&primary_file, &primary_bytes)?;
    if unsafe { libc::geteuid() } != 0 {
        fs::set_permissions(&primary_file, fs::Permissions::from_mode(0o000))?;
        let perm_err = f.store.delete(&turn_a.id);
        fs::set_permissions(&primary_file, fs::Permissions::from_mode(0o600))?;
        assert!(
            perm_err.is_err(),
            "delete must abort on primary PermissionDenied instead of falling back to recovery copy"
        );
        assert!(!tombstone_file.exists());
        assert!(recovery_file.exists());
        assert!(log_b.exists());
        assert!(session.recorded().is_empty());
    }

    // Case 3: Merge failure (recovery copy references unknown turn ID). Deletion MUST abort cleanly!
    let mut bad_recovery: AgentThread = serde_json::from_slice(&recovery_bytes)?;
    bad_recovery.turns[0].id = Uuid::new_v4().to_string();
    fs::write(&recovery_file, serde_json::to_vec(&bad_recovery)?)?;
    assert!(
        f.store.delete(&turn_a.id).is_err(),
        "delete must abort on recovery merge failure instead of committing partial deletion"
    );
    assert!(!tombstone_file.exists());
    assert!(log_b.exists());
    assert!(session.recorded().is_empty());

    // Case 4: Once primary and recovery copy are valid, deletion succeeds AND cleans up BOTH
    // Turn A and Turn B (event logs, done markers, and Turn B's pending session cancellation)!
    fs::write(&recovery_file, &recovery_bytes)?;
    f.store.delete(&turn_a.id)?;
    assert!(!tombstone_file.exists());
    assert!(!recovery_file.exists());
    assert!(!primary_file.exists());
    assert!(!log_a.exists());
    assert!(!log_b.exists());
    assert!(!done_b.exists());
    assert_eq!(session.recorded().len(), 1);
    assert_eq!(
        session.recorded()[0].1,
        crate::protocol::Request::EndAgentTurn {
            turn: turn_b_id,
            cancel: true,
        }
    );
    Ok(())
}

#[test]
fn list_readonly_and_read_latest_propagate_permission_denied_on_recovery_file() -> Result<()> {
    let f = Fixture::new("load")?;
    let rt = f.runtime();
    let turn_a = f.start(&rt, None, "unwritable history", false)?;
    assert_eq!(finish(&turn_a)?.0, TurnStatus::Complete);
    let sidecar_dir = f
        ._temp
        .path()
        .join("state/reply-recovery")
        .join(f.store.local_dir().file_name().unwrap());
    let recovery_file = sidecar_dir.join(format!("{}.json", turn_a.id));
    let primary_file = f.store.local_dir().join(format!("{}.json", turn_a.id));
    assert!(recovery_file.exists());

    // Complete primary history while leaving recovery copy present.
    fs::set_permissions(&sidecar_dir, fs::Permissions::from_mode(0o500))?;
    fs::set_permissions(f.store.local_dir(), fs::Permissions::from_mode(0o700))?;
    let turn_b = f.start(&rt, Some(&turn_a.id), "completed primary", false)?;
    assert_eq!(finish(&turn_b)?.0, TurnStatus::Complete);
    assert!(primary_file.exists());
    assert!(recovery_file.exists());

    // Directory (`0o700`) and completed primary (`0o600`) remain readable; deny read permission
    // on the recovery file ALONE (`0o000`).
    fs::set_permissions(&sidecar_dir, fs::Permissions::from_mode(0o700))?;
    fs::set_permissions(&recovery_file, fs::Permissions::from_mode(0o000))?;
    let list_ro_res = f.store.list_readonly();
    let read_latest_res = f.store.read_latest(&turn_a.id);
    let startup_display_res = f.store.list();
    fs::set_permissions(&recovery_file, fs::Permissions::from_mode(0o600))?;

    if unsafe { libc::geteuid() } != 0 {
        let list_err = list_ro_res
            .expect_err("list_readonly must propagate PermissionDenied on recovery file");
        assert!(
            list_err.chain().any(|cause| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
            }),
            "expected PermissionDenied in list_readonly error, got: {list_err:#}"
        );
        let latest_err = read_latest_res
            .expect_err("read_latest must propagate PermissionDenied on recovery file");
        assert!(
            latest_err.chain().any(|cause| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
            }),
            "expected PermissionDenied in read_latest error, got: {latest_err:#}"
        );
        // Permissive error suppression remains strictly on startup display (`list()`).
        let displayed = startup_display_res?;
        assert_eq!(displayed.len(), 1);
        assert_eq!(displayed[0].id, turn_a.id);
        assert_eq!(displayed[0].turns.len(), 2);
    }

    // Once recovery file is readable again, strict readers succeed cleanly.
    let rows = f.store.list_readonly()?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].turns.len(), 2);
    assert_eq!(f.store.read_latest(&turn_a.id)?.turns.len(), 2);
    Ok(())
}

#[test]
fn locked_mutation_reader_propagates_permission_denied_on_recovery_file_blocking_rename_and_followup()
-> Result<()> {
    let f = Fixture::new("load")?;
    let rt = f.runtime();
    let turn_a = f.start(&rt, None, "unwritable history", false)?;
    assert_eq!(finish(&turn_a)?.0, TurnStatus::Complete);
    let sidecar_dir = f
        ._temp
        .path()
        .join("state/reply-recovery")
        .join(f.store.local_dir().file_name().unwrap());
    let recovery_file = sidecar_dir.join(format!("{}.json", turn_a.id));
    let primary_file = f.store.local_dir().join(format!("{}.json", turn_a.id));
    assert!(recovery_file.exists());

    // Complete primary history while keeping the recovery file on disk.
    fs::set_permissions(&sidecar_dir, fs::Permissions::from_mode(0o500))?;
    fs::set_permissions(f.store.local_dir(), fs::Permissions::from_mode(0o700))?;
    let turn_b = f.start(&rt, Some(&turn_a.id), "completed primary", false)?;
    assert_eq!(finish(&turn_b)?.0, TurnStatus::Complete);
    assert!(primary_file.exists());
    assert!(recovery_file.exists());
    let original_title = f.store.read_saved(&turn_a.id)?.title;
    let prompt_count_before = f.packets("session/prompt")?.len();

    // Directory (`0o700`) and completed primary (`0o600`) remain readable; set recovery file to `0o000`.
    fs::set_permissions(&sidecar_dir, fs::Permissions::from_mode(0o700))?;
    fs::set_permissions(&recovery_file, fs::Permissions::from_mode(0o000))?;
    let rename_res = f.store.rename(&turn_a.id, "Blocked Rename");
    let followup_res = f.start(&rt, Some(&turn_a.id), "blocked follow-up", false);
    fs::set_permissions(&recovery_file, fs::Permissions::from_mode(0o600))?;

    if unsafe { libc::geteuid() } != 0 {
        let rename_err = rename_res
            .expect_err("rename must propagate PermissionDenied on unreadable recovery file");
        assert!(
            rename_err.chain().any(|cause| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
            }),
            "expected PermissionDenied from rename, got: {rename_err:#}"
        );
        let followup_err = followup_res
            .err()
            .expect("follow-up start must propagate PermissionDenied on unreadable recovery file");
        assert!(
            followup_err.chain().any(|cause| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
            }),
            "expected PermissionDenied from follow-up start, got: {followup_err:#}"
        );
        let saved = f.store.read_saved(&turn_a.id)?;
        assert_eq!(saved.title, original_title);
        assert_eq!(saved.turns.len(), 2);
        assert_eq!(f.packets("session/prompt")?.len(), prompt_count_before);
    }

    // Once recovery file is readable again, both rename and follow-up succeed cleanly.
    let renamed = f.store.rename(&turn_a.id, "Recovered Rename")?;
    assert_eq!(renamed.title, "Recovered Rename");
    let turn_c = f.start(&rt, Some(&turn_a.id), "follow-up after restore", false)?;
    assert_eq!(finish(&turn_c)?.0, TurnStatus::Complete);
    let final_row = f.store.read_latest(&turn_a.id)?;
    assert_eq!(final_row.title, "Recovered Rename");
    assert_eq!(final_row.turns.len(), 3);
    Ok(())
}

#[test]
fn concurrent_recovery_promotion_during_startup_does_not_hide_valid_thread() -> Result<()> {
    let f = Fixture::new("load")?;
    let rt = f.runtime();
    let turn = f.start(&rt, None, "unwritable history", false)?;
    assert_eq!(finish(&turn)?.0, TurnStatus::Complete);
    let sidecar_dir = f
        ._temp
        .path()
        .join("state/reply-recovery")
        .join(f.store.local_dir().file_name().unwrap());
    let recovery_file = sidecar_dir.join(format!("{}.json", turn.id));
    let primary_file = f.store.local_dir().join(format!("{}.json", turn.id));
    let tombstone_file = f.store.local_dir().join(format!("{}.deleted", turn.id));
    assert!(recovery_file.exists());
    let recovery_bytes = fs::read(&recovery_file)?;

    // Allow primary history writes again, then remove primary so only the recovery copy exists.
    fs::set_permissions(f.store.local_dir(), fs::Permissions::from_mode(0o700))?;
    fs::remove_file(&primary_file)?;
    assert!(!primary_file.exists());
    assert!(recovery_file.exists());

    // Case 1 (P2.2): Another process holds the repair lock (causing startup's `try_lock()` to
    // return WouldBlock), then promotes the recovery copy to primary and deletes the recovery
    // copy right AFTER startup's first primary-missing check and BEFORE `recovery.is_present`.
    // Startup MUST recheck primary existence and return the valid thread instead of deletion!
    let held_lock = std::cell::RefCell::new(None);
    let row = f.store.open_thread_with(
        &turn.id,
        true,
        &mut TestHooks {
            before_repair: Some(Box::new(|| {
                let lease = f.store.lease(&turn.id)?;
                lease.try_lock()?;
                *held_lock.borrow_mut() = Some(lease);
                Ok(())
            })),
            after_display_primary_check: Some(Box::new(|| {
                // Other process promotes recovery -> primary and removes recovery copy.
                let promoted = f.store.read_locked(&turn.id)?;
                assert_eq!(promoted.id, turn.id);
                assert!(primary_file.exists());
                assert!(!recovery_file.exists());
                held_lock.borrow_mut().take();
                Ok(())
            })),
            ..Default::default()
        },
    )?;
    assert_eq!(row.id, turn.id);
    assert_eq!(row.turns.len(), 1);
    assert_eq!(row.turns[0].status, TurnStatus::Complete);
    assert!(primary_file.exists());
    assert!(!recovery_file.exists());

    // Case 2: If a deletion tombstone IS committed after promotion (even while primary exists),
    // the final deletion-marker check MUST still report deletion!
    fs::remove_file(&primary_file)?;
    fs::write(&recovery_file, &recovery_bytes)?;
    fs::set_permissions(&recovery_file, fs::Permissions::from_mode(0o600))?;
    let tombstoned_err = f
        .store
        .open_thread_with(
            &turn.id,
            true,
            &mut TestHooks {
                before_repair: Some(Box::new(|| {
                    let lease = f.store.lease(&turn.id)?;
                    lease.try_lock()?;
                    *held_lock.borrow_mut() = Some(lease);
                    Ok(())
                })),
                after_display_primary_check: Some(Box::new(|| {
                    let promoted = f.store.read_locked(&turn.id)?;
                    assert!(primary_file.exists());
                    assert!(!recovery_file.exists());
                    fs::write(&tombstone_file, serde_json::to_vec(&promoted)?)?;
                    held_lock.borrow_mut().take();
                    Ok(())
                })),
                ..Default::default()
            },
        )
        .expect_err("deletion tombstone written after promotion must still report deletion");
    assert!(storage::is_deleted(&tombstoned_err));
    fs::remove_file(&tombstone_file)?;

    // Case 3: If concurrent deletion removes the recovery copy while primary stays missing,
    // startup MUST still report deletion!
    fs::remove_file(&primary_file)?;
    fs::write(&recovery_file, &recovery_bytes)?;
    fs::set_permissions(&recovery_file, fs::Permissions::from_mode(0o600))?;
    let deleted_err = f
        .store
        .open_thread_with(
            &turn.id,
            true,
            &mut TestHooks {
                before_repair: Some(Box::new(|| {
                    let lease = f.store.lease(&turn.id)?;
                    lease.try_lock()?;
                    *held_lock.borrow_mut() = Some(lease);
                    Ok(())
                })),
                after_display_primary_check: Some(Box::new(|| {
                    held_lock.borrow_mut().take();
                    f.store.delete(&turn.id)?;
                    assert!(!primary_file.exists());
                    assert!(!recovery_file.exists());
                    Ok(())
                })),
                ..Default::default()
            },
        )
        .expect_err(
            "concurrent deletion clearing recovery while primary is missing must report deletion",
        );
    assert!(storage::is_deleted(&deleted_err));

    Ok(())
}
