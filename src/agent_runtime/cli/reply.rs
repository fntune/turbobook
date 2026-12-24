//! Decode only assistant text. Never render model reasoning, tool arguments or metadata.
use super::{CliAgent, UserError};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::io::{BufRead, Read};

const MAX_REPLY: usize = 256 * 1024;
const MAX_RECORD: u64 = 1024 * 1024;
pub(super) const INVALID: UserError = UserError("The agent returned an invalid reply stream.");
const SIZE: UserError = UserError("The agent returned an empty or oversized response.");
pub(super) const INCOMPLETE: UserError =
    UserError("The agent stopped before completing its reply.");

pub(super) struct Records<R> {
    input: R,
    line: Vec<u8>,
}

impl<R: BufRead> Records<R> {
    pub(super) fn new(input: R) -> Self {
        Self {
            input,
            line: Vec::new(),
        }
    }

    pub(super) fn next(&mut self) -> Result<Option<Value>> {
        self.line.clear();
        if self
            .input
            .by_ref()
            .take(MAX_RECORD + 1)
            .read_until(b'\n', &mut self.line)?
            == 0
        {
            return Ok(None);
        }
        ensure!(self.line.len() as u64 <= MAX_RECORD, SIZE);
        Ok(Some(serde_json::from_slice(&self.line).context(INVALID)?))
    }
}

pub(super) struct Answer<F> {
    text: String,
    emit: F,
    finished: bool,
}

impl<F: FnMut(String) -> Result<()>> Answer<F> {
    pub(super) fn new(emit: F) -> Self {
        Self {
            text: String::new(),
            emit,
            finished: false,
        }
    }

    pub(super) fn append(&mut self, chunk: &str) -> Result<()> {
        ensure!(!self.finished, INVALID);
        ensure!(self.text.len() + chunk.len() <= MAX_REPLY, SIZE);
        if !chunk.is_empty() {
            self.text.push_str(chunk);
            (self.emit)(chunk.to_owned())?;
        }
        Ok(())
    }

    pub(super) fn finish(&mut self, text: &str) -> Result<()> {
        ensure!(!text.trim().is_empty(), INVALID);
        // Some clients omit the last delta or send only the result.
        let prefix = self.text.len();
        ensure!(text.starts_with(&self.text), INVALID);
        self.append(&text[prefix..])?;
        self.finished = true;
        Ok(())
    }

    pub(super) fn check_finished(&self) -> Result<()> {
        ensure!(self.finished, INCOMPLETE);
        Ok(())
    }
}

pub(super) fn read(
    agent: CliAgent,
    input: impl BufRead,
    mut emit: impl FnMut(String) -> Result<()>,
) -> Result<()> {
    if agent == CliAgent::Grok {
        let mut text = String::new();
        input.take(MAX_REPLY as u64 + 1).read_to_string(&mut text)?;
        ensure!(!text.trim().is_empty() && text.len() <= MAX_REPLY, SIZE);
        return emit(text.trim().to_owned());
    }
    let mut answer = Answer::new(emit);
    let mut records = Records::new(input);
    while let Some(event) = records.next()? {
        match decode(agent, &event)? {
            Some(Part::Delta(delta)) => answer.append(delta)?,
            Some(Part::Final(text)) => answer.finish(text)?,
            None => (),
        }
    }
    answer.check_finished()
}

enum Part<'a> {
    Delta(&'a str),
    Final(&'a str),
}

fn decode(agent: CliAgent, packet: &Value) -> Result<Option<Part<'_>>> {
    const FAILED: UserError = UserError("The request failed. Check the agent sign-in and quota.");
    let part = match agent {
        CliAgent::Antigravity => match packet["event"].as_str().context(INVALID)? {
            "step_update" if packet["step_update"]["step_type"] == "agent_response" => {
                packet["step_update"]["text_delta"]
                    .as_str()
                    .map(Part::Delta)
            }
            "result" => {
                let result = &packet["result"];
                ensure!(result["status"] == "SUCCESS", FAILED);
                Some(Part::Final(result["response"].as_str().context(INVALID)?))
            }
            _ => None,
        },
        CliAgent::Claude => match packet["type"].as_str().context(INVALID)? {
            "stream_event"
                if packet["event"]["type"] == "content_block_delta"
                    && packet["event"]["delta"]["type"] == "text_delta" =>
            {
                Some(Part::Delta(
                    packet["event"]["delta"]["text"].as_str().context(INVALID)?,
                ))
            }
            "result" => {
                ensure!(
                    packet["subtype"] == "success" && packet["is_error"] == false,
                    FAILED
                );
                Some(Part::Final(packet["result"].as_str().context(INVALID)?))
            }
            _ => None,
        },
        CliAgent::Codex | CliAgent::Grok => unreachable!(),
    };
    Ok(part)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(agent: CliAgent, stream: &str) -> Result<Vec<String>> {
        let mut parts = vec![];
        read(agent, stream.as_bytes(), |part| {
            parts.push(part);
            Ok(())
        })?;
        Ok(parts)
    }

    #[test]
    fn claude_stream_excludes_thinking_and_does_not_repeat_the_result() -> Result<()> {
        let chunks = collect(
            CliAgent::Claude,
            r#"{"type":"system","subtype":"init"}
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"private"}}}
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Epoch "}}}
{"type":"assistant","message":{"content":[{"type":"text","text":"Epoch 43"}]}}
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"43"}}}
{"type":"result","subtype":"success","is_error":false,"result":"Epoch 43"}"#,
        )?;
        assert_eq!(chunks, ["Epoch ", "43"]);
        Ok(())
    }

    #[test]
    fn antigravity_only_shows_the_answer_and_reconciles_the_last_piece() -> Result<()> {
        let chunks = collect(
            CliAgent::Antigravity,
            r#"{"event":"step_update","step_update":{"step_type":"user_input","text_delta":"question"}}
{"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"epoch → "}}
{"event":"result","result":{"status":"SUCCESS","response":"epoch → 43"}}"#,
        )?;
        assert_eq!(chunks, ["epoch → ", "43"]);
        Ok(())
    }

    #[test]
    fn incomplete_invalid_or_contradictory_replies_fail() {
        for input in [
            r#"{"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"incomplete"}}"#,
            r#"{"event":"result","result":{"status":"ERROR","response":"not valid"}}"#,
            r#"{"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"no"}}
{"event":"result","result":{"status":"SUCCESS","response":"yes"}}"#,
            r#"{"event":"result","result":{"status":"SUCCESS","response":"done"}}
{"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"extra"}}"#,
            "not JSON",
        ] {
            assert!(collect(CliAgent::Antigravity, input).is_err());
        }
        assert!(
            collect(
                CliAgent::Claude,
                r#"{"type":"result","is_error":true,"subtype":"error","result":"failed"}"#
            )
            .is_err()
        );
        assert!(collect(CliAgent::Grok, &"a".repeat(MAX_REPLY + 1)).is_err());
    }
}
