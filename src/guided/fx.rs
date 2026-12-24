//! Per-host fx configuration. No project tools or terminal preferences are modified.
use crate::{agent_runtime::AdapterConfig, storage};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

pub const TOOLS: &[&str] = &[
    "list_branches",
    "list_checkpoints",
    "create_checkpoint",
    "create_branch",
    "compare_branches",
    "keep_cells",
    "close_branch",
    "delete_branch",
    "inspect_runtime",
    "inspect_variable",
    "create_exploration",
    "import_variables",
    "run_experiment",
    "propose_cells",
    "close_exploration",
    "schema",
];

pub fn detect() -> Option<PathBuf> {
    super::detect("fx")
}

pub fn adapter(executable: PathBuf) -> AdapterConfig {
    AdapterConfig {
        cli: None,
        executable,
        arguments: ["--no-additional-dirs", "acp", "--ask"]
            .map(String::from)
            .to_vec(),
    }
}

pub fn managed(config: &AdapterConfig) -> bool {
    config.executable.file_name().is_some_and(|n| n == "fx")
        && config.arguments == ["--no-additional-dirs", "acp", "--ask"]
}

pub fn home() -> Result<PathBuf> {
    let root = storage::state_dir()?;
    fs::create_dir_all(&root)?;
    let dir = root.join("fx");
    storage::private_dir(&dir)?;
    Ok(dir)
}

pub fn prepare() -> Result<PathBuf> {
    let dir = home()?;
    let file = dir.join("settings.json");
    let mut config: Value = match fs::read(&file) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("Read the Turbobook fx settings")?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut settings = json!({});
            // macOS fx can use the same Keychain sign-in with a private configuration directory.
            if let Some(path) = std::env::home_dir().map(|h| h.join(".fx/settings.json"))
                && let Ok(bytes) = fs::read(path)
                && let Ok(user) = serde_json::from_slice::<Value>(&bytes)
                && let Some(provider @ ("google" | "vercel" | "codex" | "grok")) =
                    user["provider"].as_str()
            {
                settings["provider"] = provider.into();
            }
            settings
        }
        Err(e) => return Err(e.into()),
    };
    ensure!(config.is_object(), "Invalid fx settings");
    let old = config.clone();
    let mut rules = json!({"*":"deny"});
    for tool in TOOLS {
        rules[format!("mcp_turbobook_{tool}")] = "allow".into();
    }
    config["permission"] = rules;
    config["permission_mode"] = "ask".into();
    config["tool_placement"] = json!({"web_fetch":"toolbox"});
    config["workspaces"] = json!({});
    config["max_agent_steps"] = 32.into();
    if config != old {
        storage::write_json(&file, &config)?;
    }
    Ok(dir)
}

pub fn test(path: &Path) -> Result<String> {
    ensure!(path.is_absolute(), "Choose an absolute path to fx");
    let dir = prepare()?;
    let command = || {
        let mut cmd = Command::new(path);
        cmd.env("FX_HOME", &dir)
            .current_dir(&dir)
            .stderr(Stdio::null());
        cmd
    };
    let mut process = command()
        .args(["--no-additional-dirs", "acp", "--ask"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = process.stdin.take().context("Open fx input")?;
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{},"clientInfo":{"name":"turbobook","version":env!("CARGO_PKG_VERSION")}}})
    )?;
    let stdout = process.stdout.take().context("Open fx output")?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(BufReader::new(stdout).lines().next());
    });
    let answer = rx.recv_timeout(Duration::from_secs(8));
    drop(input);
    let _ = process.kill();
    let _ = process.wait();
    let packet: Value = serde_json::from_str(
        &answer
            .context("fx did not respond within 8 seconds")?
            .context("fx closed before initialization")??,
    )?;
    check_initialization(&packet)?;
    let status = command().args(["status", "--json"]).output()?;
    ensure!(
        status.status.success(),
        "Could not read the fx sign-in state"
    );
    let info: Value = serde_json::from_slice(&status.stdout)?;
    ensure!(
        info["permission_mode"] == "ask",
        "fx did not accept the restricted permission mode"
    );
    ensure!(
        info["auth"]
            .as_str()
            .is_some_and(|s| !s.is_empty() && s != "missing"),
        "fx responded. Sign in on this computer to use a model."
    );
    Ok(format!(
        "Connected · {} · {}",
        info["auth"].as_str().unwrap_or_default(),
        info["model"].as_str().unwrap_or("default model")
    ))
}

fn check_initialization(packet: &Value) -> Result<()> {
    if let Some(error) = packet.get("error") {
        // Provider errors can contain sensitive text. Return only a known diagnosis.
        if let Some(message) = error["message"].as_str() {
            let message = message.to_ascii_lowercase();
            if message.contains("fx login google") {
                bail!("Sign in to Google again for fx. Run fx login google on this computer.");
            }
            if message.contains("fx login") || message.contains("sign in") {
                bail!("Sign in to fx on this computer and test the connection again.");
            }
        }
        bail!("fx could not start an ACP session. Check the fx configuration.");
    }
    ensure!(
        packet["result"]["protocolVersion"] == 1,
        "fx did not accept ACP version 1"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_in_failure_is_distinct_from_an_incompatible_protocol() {
        let packet = json!({"id":1,"error":{"code":-32600,
            "message":"Sign in with Google again: run fx login google. private diagnostic"}});
        let message = check_initialization(&packet).unwrap_err().to_string();
        assert!(message.contains("fx login google"));
        assert!(!message.contains("private diagnostic"));
        assert!(check_initialization(&json!({"result":{"protocolVersion":1}})).is_ok());
        let error = check_initialization(&json!({"result":{"protocolVersion":2}})).unwrap_err();
        assert_eq!(error.to_string(), "fx did not accept ACP version 1");
    }
}
