use serde_json::Value;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
};

fn turbobook_bin() -> &'static str {
    env!("CARGO_BIN_EXE_turbobook")
}

fn run_cli(
    cwd: &Path,
    runtime_dir: &Path,
    state_dir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> Output {
    let mut cmd = Command::new(turbobook_bin());
    cmd.current_dir(cwd)
        .env("TURBOBOOK_RUNTIME_DIR", runtime_dir)
        .env("XDG_STATE_HOME", state_dir)
        .env("TURBOBOOK_ANALYTICS", "0")
        .args(args);
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    cmd.output().expect("execute turbobook CLI")
}

fn combined_output(output: &Output) -> String {
    format!(
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn cli_save_resolves_relative_path_against_caller_cwd_not_daemon_cwd() {
    let temp = tempfile::Builder::new()
        .prefix("tb-")
        .tempdir_in("/tmp")
        .unwrap();
    let runtime_dir = temp.path().join("r");
    let state_dir = temp.path().join("s");
    let daemon_dir = temp.path().join("daemon_cwd");
    let caller_dir = temp.path().join("caller_cwd");
    fs::create_dir_all(&runtime_dir).unwrap();
    fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&daemon_dir).unwrap();
    fs::create_dir_all(&caller_dir).unwrap();

    // Start an untitled session in daemon_dir.
    let started = run_cli(
        &daemon_dir,
        &runtime_dir,
        &state_dir,
        &["session", "start"],
        &[],
    );
    assert!(
        started.status.success(),
        "session start failed: {}",
        combined_output(&started)
    );
    let payload: Value = serde_json::from_slice(&started.stdout).unwrap();
    let session_id = payload["data"]["id"].as_str().unwrap().to_owned();
    let revision = payload["data"]["revision"].as_u64().unwrap().to_string();

    // From a DIFFERENT working directory (caller_dir), save to a relative path.
    let saved = run_cli(
        &caller_dir,
        &runtime_dir,
        &state_dir,
        &[
            "--session",
            &session_id,
            "save",
            "--revision",
            &revision,
            "--path",
            "saved_here.tb",
        ],
        &[],
    );
    assert!(
        saved.status.success(),
        "save failed: {}",
        combined_output(&saved)
    );

    assert!(
        caller_dir.join("saved_here.tb").is_file(),
        "relative save must land in caller CWD"
    );
    assert!(
        !daemon_dir.join("saved_here.tb").exists(),
        "relative save must NOT land in daemon CWD"
    );

    let _ = run_cli(
        &caller_dir,
        &runtime_dir,
        &state_dir,
        &["--session", &session_id, "session", "stop", "--force"],
        &[],
    );
}

#[test]
fn cli_session_start_validates_accelerator_before_open_and_reports_retained_session_on_failed_switch()
 {
    let temp = tempfile::Builder::new()
        .prefix("tb-")
        .tempdir_in("/tmp")
        .unwrap();
    let runtime_dir = temp.path().join("r");
    let state_dir = temp.path().join("s");
    let work_dir = temp.path().join("work");
    fs::create_dir_all(&runtime_dir).unwrap();
    fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&work_dir).unwrap();

    // 1. Invalid accelerator must fail BEFORE opening any session.
    let invalid = run_cli(
        &work_dir,
        &runtime_dir,
        &state_dir,
        &["session", "start", "--gpu", "bogus-gpu-9999"],
        &[],
    );
    assert!(!invalid.status.success());
    let invalid_out = combined_output(&invalid);
    assert!(
        invalid_out.contains("unsupported Colab accelerator"),
        "unexpected output: {invalid_out}"
    );
    let listed = run_cli(
        &work_dir,
        &runtime_dir,
        &state_dir,
        &["session", "list"],
        &[],
    );
    assert!(
        listed.status.success(),
        "session list failed: {}",
        combined_output(&listed)
    );
    let list_json: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(
        list_json["data"].as_array().unwrap().len(),
        0,
        "invalid accelerator must not leave a session running"
    );

    // 2. Failed Colab backend switch keeps the local session alive and names its ID + backend.
    let nb = work_dir.join("keep_alive.tb");
    let failed = run_cli(
        &work_dir,
        &runtime_dir,
        &state_dir,
        &["session", "start", "--colab", nb.to_str().unwrap()],
        &[
            ("TURBOBOOK_COLAB_API_BASE", "http://127.0.0.1:1"),
            ("TURBOBOOK_COLAB_TOKEN", "dummy-token"),
        ],
    );
    assert!(!failed.status.success());
    let failed_out = combined_output(&failed);
    assert!(
        failed_out.contains("remains active on backend 'local'"),
        "error should report retained session and active backend: {failed_out}"
    );

    let status = run_cli(
        &work_dir,
        &runtime_dir,
        &state_dir,
        &["--notebook", nb.to_str().unwrap(), "session", "status"],
        &[],
    );
    assert!(
        status.status.success(),
        "local session should remain alive after failed Colab switch: {}",
        combined_output(&status)
    );
    let status_json: Value = serde_json::from_slice(&status.stdout).unwrap();
    let session_id = status_json["data"]["id"].as_str().unwrap();
    assert_eq!(status_json["data"]["backend"]["kind"], "local");
    assert!(
        failed_out.contains(session_id),
        "error should include retained session ID {session_id}: {failed_out}"
    );

    let _ = run_cli(
        &work_dir,
        &runtime_dir,
        &state_dir,
        &["--session", session_id, "session", "stop", "--force"],
        &[],
    );
}

#[test]
fn cli_rejects_mismatched_gpu_and_tpu_accelerator_categories_before_opening_session() {
    let temp = tempfile::Builder::new()
        .prefix("tb-accel-")
        .tempdir_in("/tmp")
        .unwrap();
    let runtime_dir = temp.path().join("r");
    let state_dir = temp.path().join("s");
    let work_dir = temp.path().join("work");
    fs::create_dir_all(&runtime_dir).unwrap();
    fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&work_dir).unwrap();

    for (args, expected) in [
        (&["session", "start", "--tpu", "T4"][..], "TPU accelerator"),
        (&["session", "start", "--gpu", "cpu"][..], "GPU accelerator"),
        (
            &["session", "start", "--gpu", "v5e1"][..],
            "GPU accelerator",
        ),
        (&["session", "start", "--tpu", "cpu"][..], "TPU accelerator"),
        (&["colab", "start", "--tpu", "T4"][..], "TPU accelerator"),
        (&["colab", "start", "--gpu", "cpu"][..], "GPU accelerator"),
    ] {
        let out = run_cli(&work_dir, &runtime_dir, &state_dir, args, &[]);
        assert!(
            !out.status.success(),
            "expected failure for {args:?}: {}",
            combined_output(&out)
        );
        let text = combined_output(&out);
        assert!(
            text.contains(expected),
            "expected '{expected}' in output for {args:?}: {text}"
        );
    }

    let listed = run_cli(
        &work_dir,
        &runtime_dir,
        &state_dir,
        &["session", "list"],
        &[],
    );
    assert!(listed.status.success());
    let list_json: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(
        list_json["data"].as_array().unwrap().len(),
        0,
        "category-mismatched accelerator flags must not open a session"
    );
}

#[test]
fn cli_checkpoint_delete_help_warns_prune_permanently_deletes_local_data() {
    let temp = tempfile::Builder::new()
        .prefix("tb-help-")
        .tempdir_in("/tmp")
        .unwrap();
    let runtime_dir = temp.path().join("r");
    let state_dir = temp.path().join("s");
    fs::create_dir_all(&runtime_dir).unwrap();
    fs::create_dir_all(&state_dir).unwrap();

    let out = run_cli(
        temp.path(),
        &runtime_dir,
        &state_dir,
        &["checkpoint", "delete", "--help"],
        &[],
    );
    assert!(
        out.status.success(),
        "checkpoint delete --help failed: {}",
        combined_output(&out)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Permanently delete local checkpoint data"),
        "expected permanent local deletion warning in help text: {stdout}"
    );
    assert!(
        stdout.contains("saved notebook copies"),
        "expected saved notebook copy warning in help text: {stdout}"
    );
}

#[test]
fn cli_run_wait_metadata_waits_without_starting_new_run_and_errors_on_missing() {
    let temp = tempfile::Builder::new()
        .prefix("tb-wait-meta-")
        .tempdir_in("/tmp")
        .unwrap();
    let runtime_dir = temp.path().join("r");
    let state_dir = temp.path().join("s");
    let work_dir = temp.path().join("work");
    fs::create_dir_all(&runtime_dir).unwrap();
    fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&work_dir).unwrap();

    let started = run_cli(
        &work_dir,
        &runtime_dir,
        &state_dir,
        &["session", "start"],
        &[],
    );
    assert!(
        started.status.success(),
        "session start failed: {}",
        combined_output(&started)
    );
    let session_id = serde_json::from_slice::<Value>(&started.stdout).unwrap()["data"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Add a cell that sleeps briefly and emits output.
    let mut add_cmd = Command::new(turbobook_bin());
    add_cmd
        .current_dir(&work_dir)
        .env("TURBOBOOK_RUNTIME_DIR", &runtime_dir)
        .env("XDG_STATE_HOME", &state_dir)
        .env("TURBOBOOK_ANALYTICS", "0")
        .args(["--session", &session_id, "cell", "add", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut add_child = add_cmd.spawn().unwrap();
    {
        use std::io::Write;
        add_child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"import time; time.sleep(0.15); print('meta-ok')\n")
            .unwrap();
    }
    let add_out = add_child.wait_with_output().unwrap();
    assert!(add_out.status.success(), "{}", combined_output(&add_out));
    let cell = serde_json::from_slice::<Value>(&add_out.stdout).unwrap();
    let cell_id = cell["data"]["id"].as_str().unwrap().to_owned();
    let cell_rev = cell["data"]["revision"].as_u64().unwrap().to_string();

    // Submit detached run.
    let submitted = run_cli(
        &work_dir,
        &runtime_dir,
        &state_dir,
        &[
            "--session",
            &session_id,
            "cell",
            "run",
            "--revision",
            &cell_rev,
            "--request-id",
            "req-wait-meta-1",
            "--metadata",
            "--detach",
            "--",
            &cell_id,
        ],
        &[],
    );
    assert!(
        submitted.status.success(),
        "submit failed: {}",
        combined_output(&submitted)
    );
    let submit_json: Value = serde_json::from_slice(&submitted.stdout).unwrap();
    assert_eq!(submit_json["type"], "run_state");
    let run_id = submit_json["data"]["run"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Wait via `run wait <id> --metadata`: returns metadata-only `run_state` without outputs array.
    let waited = run_cli(
        &work_dir,
        &runtime_dir,
        &state_dir,
        &[
            "--session",
            &session_id,
            "run",
            "wait",
            &run_id,
            "--metadata",
        ],
        &[],
    );
    assert!(
        waited.status.success(),
        "run wait --metadata failed: {}",
        combined_output(&waited)
    );
    let wait_json: Value = serde_json::from_slice(&waited.stdout).unwrap();
    assert_eq!(wait_json["type"], "run_state");
    assert_eq!(wait_json["data"]["run"]["id"], run_id);
    assert_eq!(wait_json["data"]["run"]["outcome"], "succeeded");
    assert!(
        wait_json["data"]["run"]["outputs"]["count"]
            .as_u64()
            .unwrap()
            >= 1
    );
    assert!(
        !wait_json["data"]["run"]["outputs"].is_array(),
        "metadata wait must return OutputRange count, not full outputs array"
    );

    // Waiting on an unknown / evicted run ID MUST return explicit not_found error (exit 2)
    // and MUST NEVER start a new run!
    let missing = run_cli(
        &work_dir,
        &runtime_dir,
        &state_dir,
        &[
            "--session",
            &session_id,
            "run",
            "wait",
            "00000000000000000000000000000000",
            "--metadata",
        ],
        &[],
    );
    assert_eq!(
        missing.status.code(),
        Some(2),
        "expected exit code 2: {}",
        combined_output(&missing)
    );
    let missing_json: Value = serde_json::from_slice(&missing.stdout).unwrap();
    assert_eq!(missing_json["type"], "error");
    assert_eq!(missing_json["data"]["code"], "not_found");
    assert_eq!(missing_json["data"]["cause"], "not_found");

    // Verify total run count is still exactly 1 (neither wait started a new execution).
    let runs_out = run_cli(
        &work_dir,
        &runtime_dir,
        &state_dir,
        &["--session", &session_id, "run", "list"],
        &[],
    );
    assert!(runs_out.status.success());
    let runs_json: Value = serde_json::from_slice(&runs_out.stdout).unwrap();
    assert_eq!(runs_json["data"].as_array().unwrap().len(), 1);

    let _ = run_cli(
        &work_dir,
        &runtime_dir,
        &state_dir,
        &["--session", &session_id, "session", "stop", "--force"],
        &[],
    );
}

#[test]
fn cli_delete_undo_advances_revision_and_rejects_stale_edit_and_run() {
    use std::io::Write;

    let temp = tempfile::Builder::new()
        .prefix("tb-del-undo-")
        .tempdir_in("/tmp")
        .unwrap();
    let runtime_dir = temp.path().join("r");
    let state_dir = temp.path().join("s");
    let work_dir = temp.path().join("work");
    fs::create_dir_all(&runtime_dir).unwrap();
    fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&work_dir).unwrap();

    let started = run_cli(
        &work_dir,
        &runtime_dir,
        &state_dir,
        &["session", "start"],
        &[],
    );
    assert!(
        started.status.success(),
        "session start failed: {}",
        combined_output(&started)
    );
    let session_id = serde_json::from_slice::<Value>(&started.stdout).unwrap()["data"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let run_stdin = |args: &[&str], input: &str| {
        let mut cmd = Command::new(turbobook_bin());
        cmd.current_dir(&work_dir)
            .env("TURBOBOOK_RUNTIME_DIR", &runtime_dir)
            .env("XDG_STATE_HOME", &state_dir)
            .env("TURBOBOOK_ANALYTICS", "0")
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };

    // Add cell (rev 1) -> Edit cell (rev 2) -> Delete cell -> Undo -> must come back at rev 3!
    let add_out = run_stdin(
        &["--session", &session_id, "cell", "add", "--stdin"],
        "x = 1\n",
    );
    assert!(add_out.status.success(), "{}", combined_output(&add_out));
    let cell_id = serde_json::from_slice::<Value>(&add_out.stdout).unwrap()["data"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let edit_out = run_stdin(
        &[
            "--session",
            &session_id,
            "cell",
            "edit",
            "--revision",
            "1",
            "--stdin",
            "--",
            &cell_id,
        ],
        "x = 2\n",
    );
    assert!(edit_out.status.success(), "{}", combined_output(&edit_out));
    assert_eq!(
        serde_json::from_slice::<Value>(&edit_out.stdout).unwrap()["data"]["revision"],
        2
    );

    let del_out = run_cli(
        &work_dir,
        &runtime_dir,
        &state_dir,
        &[
            "--session",
            &session_id,
            "cell",
            "delete",
            "--revision",
            "2",
            "--",
            &cell_id,
        ],
        &[],
    );
    assert!(del_out.status.success(), "{}", combined_output(&del_out));

    let undo_out = run_cli(
        &work_dir,
        &runtime_dir,
        &state_dir,
        &["--session", &session_id, "cell", "undo"],
        &[],
    );
    assert!(undo_out.status.success(), "{}", combined_output(&undo_out));
    let undo_json: Value = serde_json::from_slice(&undo_out.stdout).unwrap();
    assert_eq!(undo_json["data"]["cells"][0]["id"], cell_id);
    assert_eq!(undo_json["data"]["cells"][0]["revision"], 3);

    // Stale `cell edit --revision 2` AND stale `cell run --revision 2` MUST BOTH fail with cell_changed!
    let stale_edit = run_stdin(
        &[
            "--session",
            &session_id,
            "cell",
            "edit",
            "--revision",
            "2",
            "--stdin",
            "--",
            &cell_id,
        ],
        "x = 999\n",
    );
    assert!(!stale_edit.status.success());
    let stale_edit_json: Value = serde_json::from_slice(&stale_edit.stdout).unwrap();
    assert_eq!(stale_edit_json["data"]["cause"], "cell_changed");

    let stale_run = run_cli(
        &work_dir,
        &runtime_dir,
        &state_dir,
        &[
            "--session",
            &session_id,
            "cell",
            "run",
            "--revision",
            "2",
            "--request-id",
            "stale-cli-run-2",
            "--",
            &cell_id,
        ],
        &[],
    );
    assert!(!stale_run.status.success());
    let stale_run_json: Value = serde_json::from_slice(&stale_run.stdout).unwrap();
    assert_eq!(stale_run_json["data"]["cause"], "cell_changed");

    let _ = run_cli(
        &work_dir,
        &runtime_dir,
        &state_dir,
        &["--session", &session_id, "session", "stop", "--force"],
        &[],
    );
}
