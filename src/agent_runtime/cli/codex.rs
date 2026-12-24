//! A private Codex app-server process serves one model request over standard I/O.
use super::{
    UserError,
    reply::{Answer, INCOMPLETE, INVALID, Records},
};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{BufRead, Write},
    os::unix::fs::symlink,
    path::Path,
    process::Command,
};

const FAILED: UserError = UserError("The request failed. Check the agent sign-in and quota.");

pub(super) fn configure(command: &mut Command, cwd: &Path) -> Result<()> {
    // The app server has no flag to ignore configuration and execution rules.
    // Keep Codex's file-based sign-in and its refresh lock in their original location.
    let home = env::home_dir().context("Codex needs a home directory for sign-in")?;
    ensure!(home.is_absolute(), "Codex needs an absolute home directory");
    let source = home.join(".codex");
    let profile = cwd.join(".codex");
    fs::create_dir(&profile)?;
    for name in ["auth.json", "auth.lock"] {
        symlink(source.join(name), profile.join(name))?;
    }
    command.env("CODEX_HOME", profile).args([
        "app-server",
        "--listen",
        "stdio://",
        "--strict-config",
        "-c",
        "cli_auth_credentials_store=\"file\"",
        "-c",
        "web_search=\"disabled\"",
        "-c",
        "project_doc_max_bytes=0",
        "-c",
        "mcp_servers={}",
        "-c",
        "tools.experimental_request_user_input.enabled=false",
        "-c",
        "features.skip_host_skill_discovery=true",
    ]);
    for feature in [
        "shell_tool",
        "unified_exec",
        "apps",
        "multi_agent",
        "image_generation",
        "view_image",
        "computer_use",
        "plugins",
        "memories",
        "hooks",
        "code_mode_host",
        "goals",
    ] {
        command.arg("-c").arg(format!("features.{feature}=false"));
    }
    Ok(())
}

pub(super) fn read(
    input: impl BufRead,
    mut output: impl Write,
    prompt: &str,
    emit: impl FnMut(String) -> Result<()>,
) -> Result<()> {
    let mut records = Records::new(input);
    send(
        &mut output,
        json!({
            "id": 1, "method": "initialize", "params": {
                "clientInfo": {"name": "turbobook", "title": "Turbobook", "version": env!("CARGO_PKG_VERSION")},
                "capabilities": {"experimentalApi": true, "requestAttestation": false}
            }
        }),
    )?;
    response(&mut records, 1)?;
    send(&mut output, json!({"method": "initialized"}))?;
    send(
        &mut output,
        json!({
            "id": 2, "method": "thread/start", "params": {
                "ephemeral": true, "approvalPolicy": "never", "sandbox": "read-only", "environments": []
            }
        }),
    )?;
    let thread = response(&mut records, 2)?;
    let thread_id = id(&thread["thread"]["id"])?;
    ensure!(
        thread["thread"]["ephemeral"] == true
            && thread["approvalPolicy"] == "never"
            && thread["sandbox"]["type"] == "readOnly"
            && thread["sandbox"]["networkAccess"] == false,
        UserError("Codex did not accept the notebook's tool restrictions.")
    );
    send(
        &mut output,
        json!({
            "id": 3, "method": "turn/start", "params": {
                "threadId": thread_id, "input": [{"type": "text", "text": prompt, "text_elements": []}]
            }
        }),
    )?;
    let mut answer = Answer::new(emit);
    let mut turn_id = None;
    let mut acknowledged = false;
    let mut completed = false;
    let mut final_item = None;
    let mut unclassified = None;
    while !(acknowledged && completed) {
        let mut record = records.next()?.context(INCOMPLETE)?;
        if record.get("id").is_some() {
            ensure!(!acknowledged, INVALID);
            let turn = result(&mut record, 3)?;
            let confirmed_id = id(&turn["turn"]["id"])?;
            ensure!(
                turn_id.as_deref().is_none_or(|id| id == confirmed_id),
                INVALID
            );
            turn_id = Some(confirmed_id.to_owned());
            acknowledged = true;
            continue;
        }
        let params = &record["params"];
        if params["threadId"] != thread_id {
            continue;
        }
        let method = record["method"].as_str().context(INVALID)?;
        if method == "turn/started" && turn_id.is_none() {
            // The server can publish turn events before it acknowledges turn/start.
            turn_id = Some(id(&params["turn"]["id"])?.to_owned());
        }
        let Some(turn_id) = turn_id.as_deref() else {
            continue;
        };
        if method == "turn/completed" && params["turn"]["id"] == turn_id {
            ensure!(!completed, INVALID);
            ensure!(params["turn"]["status"] == "completed", FAILED);
            if final_item.is_none() {
                // Some providers do not classify their text. Use their last complete message.
                answer.finish(unclassified.as_deref().context(INCOMPLETE)?)?;
            }
            answer.check_finished()?;
            completed = true;
        }
        if params["turnId"] != turn_id {
            continue;
        }
        match method {
            "item/started" if params["item"]["type"] == "agentMessage" => {
                let item: Message =
                    serde_json::from_value(params["item"].clone()).context(INVALID)?;
                if item.phase == Some(Phase::FinalAnswer) {
                    ensure!(final_item.is_none(), INVALID);
                    final_item = Some(item.id);
                }
            }
            "item/agentMessage/delta"
                if final_item
                    .as_ref()
                    .is_some_and(|id| params["itemId"] == id.as_str()) =>
            {
                answer.append(params["delta"].as_str().context(INVALID)?)?;
            }
            "item/completed" if params["item"]["type"] == "agentMessage" => {
                let item: Message =
                    serde_json::from_value(params["item"].clone()).context(INVALID)?;
                if item.phase == Some(Phase::FinalAnswer) {
                    ensure!(final_item.as_ref().is_none_or(|id| id == &item.id), INVALID);
                    final_item = Some(item.id);
                    answer.finish(&item.text)?;
                } else if item.phase.is_none() {
                    unclassified = Some(item.text);
                }
            }
            _ => (),
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct Message {
    id: String,
    text: String,
    phase: Option<Phase>,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Commentary,
    PartialAnswer,
    FinalAnswer,
}

fn id(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|value| !value.is_empty())
        .context(INVALID)
}

fn send(output: &mut impl Write, message: Value) -> Result<()> {
    serde_json::to_writer(&mut *output, &message)?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(())
}

fn response(records: &mut Records<impl BufRead>, id: u64) -> Result<Value> {
    loop {
        let mut record = records.next()?.context(INCOMPLETE)?;
        if record.get("id").is_some() {
            return result(&mut record, id);
        }
    }
}

fn result(record: &mut Value, id: u64) -> Result<Value> {
    ensure!(
        record["id"] == id && record.get("method").is_none(),
        INVALID
    );
    ensure!(record.get("error").is_none(), FAILED);
    record
        .get_mut("result")
        .map(Value::take)
        .filter(Value::is_object)
        .context(INVALID)
}
