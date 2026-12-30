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
