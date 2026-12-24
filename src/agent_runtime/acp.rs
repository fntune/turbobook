//! Typed Agent Client Protocol (ACP) v1 wire schema with forward-compatible parsing.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

pub(super) const JSONRPC_VERSION: &str = "2.0";

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct IncomingPacket {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub jsonrpc: String,
    #[serde(default)]
    pub id: Option<Value>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub params: Option<Value>,
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub error: Option<JsonRpcError>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
pub(super) struct JsonRpcError {
    #[serde(default)]
    code: Option<i64>,
    #[serde(default)]
    message: Option<String>,
}

impl JsonRpcError {
    pub fn code(&self) -> i64 {
        self.code.unwrap_or(-32603)
    }

    pub fn message(&self) -> &str {
        self.message.as_deref().unwrap_or("Agent request failed")
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum AuthMethodKind {
    #[default]
    Agent,
    EnvVar,
    Terminal,
}

impl<'de> Deserialize<'de> for AuthMethodKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Value::deserialize(deserializer)?;
        Ok(match raw.as_str() {
            Some("env_var") => Self::EnvVar,
            Some("terminal") => Self::Terminal,
            // Standard `"agent"`, omitted/null `type`, and unrecognized future `type`
            // values map cleanly to `Agent` instead of silently skipping them.
            Some("agent") | None | Some(_) => Self::Agent,
        })
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct AuthMethod {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(rename = "type", default)]
    pub kind: AuthMethodKind,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct SessionCapabilities {
    #[serde(default)]
    pub resume: Option<Value>,
}

impl SessionCapabilities {
    pub fn supports_resume(&self) -> bool {
        self.resume.as_ref().is_some_and(Value::is_object)
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct PromptCapabilities {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub embedded_context: bool,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct AgentCapabilities {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub load_session: bool,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub session_capabilities: SessionCapabilities,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub prompt_capabilities: PromptCapabilities,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct InitializeResponse {
    #[serde(default)]
    pub protocol_version: Value,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub agent_capabilities: AgentCapabilities,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub auth_methods: Vec<AuthMethod>,
}

impl InitializeResponse {
    pub fn is_supported_protocol(&self) -> bool {
        self.protocol_version.as_u64() == Some(1)
    }

    pub fn supported_auth_methods(&self) -> Vec<(String, String)> {
        self.auth_methods
            .iter()
            .filter(|method| {
                method.kind == AuthMethodKind::Agent
                    && !method.id.is_empty()
                    && !method.name.is_empty()
            })
            .map(|method| (method.id.clone(), method.name.clone()))
            .collect()
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct NewSessionResponse {
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum StopReason {
    EndTurn,
    Cancelled,
    MaxTokens,
    MaxTurnRequests,
    Refusal,
    Other(String),
}

impl<'de> Deserialize<'de> for StopReason {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(match raw.as_str() {
            "end_turn" => Self::EndTurn,
            "cancelled" => Self::Cancelled,
            "max_tokens" => Self::MaxTokens,
            "max_turn_requests" => Self::MaxTurnRequests,
            "refusal" => Self::Refusal,
            _ => Self::Other(raw),
        })
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct PromptResponse {
    #[serde(default)]
    pub stop_reason: Option<StopReason>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum PromptContentBlock {
    Text { text: String },
    Resource { resource: EmbeddedResource },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct EmbeddedResource {
    pub uri: String,
    pub mime_type: String,
    pub text: String,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct RequestPermissionToolCall {
    #[serde(default)]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct PermissionOption {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub option_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub name: String,
    #[serde(default)]
    pub kind: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct RequestPermissionParams {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub tool_call: Option<RequestPermissionToolCall>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub options: Vec<PermissionOption>,
}

impl RequestPermissionParams {
    pub fn valid_options(&self) -> Vec<(String, String)> {
        self.options
            .iter()
            .filter(|opt| !opt.option_id.is_empty() && !opt.name.is_empty())
            .map(|opt| (opt.option_id.clone(), opt.name.clone()))
            .collect()
    }

    pub fn title(&self) -> &str {
        self.tool_call
            .as_ref()
            .and_then(|call| call.title.as_deref())
            .unwrap_or("Agent tool permission")
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(super) enum RequestPermissionOutcome {
    Selected {
        #[serde(rename = "optionId")]
        option_id: String,
    },
    Cancelled,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(super) struct RequestPermissionResponse {
    pub outcome: RequestPermissionOutcome,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ToolCallStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
    Other,
}

impl ToolCallStatus {
    pub fn label(self) -> Option<&'static str> {
        match self {
            Self::Pending => Some("Waiting"),
            Self::InProgress => Some("Running"),
            Self::Completed => Some("Completed"),
            Self::Failed => Some("Failed"),
            Self::Other => None,
        }
    }
}

impl<'de> Deserialize<'de> for ToolCallStatus {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Value::deserialize(deserializer)?;
        Ok(match raw.as_str() {
            Some("pending") => Self::Pending,
            Some("in_progress") => Self::InProgress,
            Some("completed") => Self::Completed,
            Some("failed") => Self::Failed,
            _ => Self::Other,
        })
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct ContentChunk {
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct PlanEntry {
    #[serde(default)]
    pub content: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(tag = "sessionUpdate", rename_all = "snake_case")]
pub(super) enum SessionUpdate {
    Notice {
        title: String,
    },
    AgentMessageChunk {
        #[serde(default, deserialize_with = "deserialize_null_default")]
        content: ContentChunk,
    },
    ToolCall {
        #[serde(rename = "toolCallId", default)]
        tool_call_id: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        status: Option<ToolCallStatus>,
    },
    ToolCallUpdate {
        #[serde(rename = "toolCallId", default)]
        tool_call_id: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        status: Option<ToolCallStatus>,
    },
    Plan {
        #[serde(default, deserialize_with = "deserialize_null_default")]
        entries: Vec<PlanEntry>,
    },
    #[serde(other)]
    Other,
}

fn deserialize_session_update<'de, D>(deserializer: D) -> Result<Option<SessionUpdate>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<Value>::deserialize(deserializer)?;
    let Some(value) = raw else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    Ok(Some(
        serde_json::from_value::<SessionUpdate>(value).unwrap_or(SessionUpdate::Other),
    ))
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct SessionUpdateParams {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_session_update")]
    pub update: Option<SessionUpdate>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn initialize_maps_unknown_auth_types_to_agent_and_filters_env_and_terminal() {
        let payload = json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "loadSession": true,
                "sessionCapabilities": {
                    "resume": { "experimental": true },
                    "unknownCap": 123
                },
                "promptCapabilities": {
                    "embeddedContext": true,
                    "audio": true
                },
                "extraCapability": "ignored"
            },
            "authMethods": [
                { "id": "default", "name": "Default login", "description": "Standard" },
                { "id": "agent-explicit", "name": "Agent OAuth", "type": "agent", "_meta": { "v": 1 } },
                { "id": "custom-sso", "name": "Custom SSO", "type": "oauth_pkce", "scopes": ["read"] },
                { "id": "future-device", "name": "Device code", "type": "device_flow" },
                { "id": "null-type", "name": "Nullable", "type": null },
                { "id": "env-auth", "name": "API Key", "type": "env_var", "vars": [{ "name": "KEY" }] },
                { "id": "term-auth", "name": "CLI Login", "type": "terminal", "args": ["--login"] }
            ],
            "agentInfo": { "name": "test-agent", "version": "0.1.0" },
            "unknownTopLevel": [1, 2, 3]
        });

        let init: InitializeResponse = serde_json::from_value(payload).unwrap();
        assert!(init.is_supported_protocol());
        assert!(init.agent_capabilities.load_session);
        assert!(
            init.agent_capabilities
                .session_capabilities
                .supports_resume()
        );
        assert!(init.agent_capabilities.prompt_capabilities.embedded_context);
        assert_eq!(init.auth_methods.len(), 7);
        assert_eq!(init.auth_methods[0].kind, AuthMethodKind::Agent);
        assert_eq!(init.auth_methods[1].kind, AuthMethodKind::Agent);
        assert_eq!(init.auth_methods[2].kind, AuthMethodKind::Agent);
        assert_eq!(init.auth_methods[3].kind, AuthMethodKind::Agent);
        assert_eq!(init.auth_methods[4].kind, AuthMethodKind::Agent);
        assert_eq!(init.auth_methods[5].kind, AuthMethodKind::EnvVar);
        assert_eq!(init.auth_methods[6].kind, AuthMethodKind::Terminal);

        assert_eq!(
            init.supported_auth_methods(),
            vec![
                ("default".into(), "Default login".into()),
                ("agent-explicit".into(), "Agent OAuth".into()),
                ("custom-sso".into(), "Custom SSO".into()),
                ("future-device".into(), "Device code".into()),
                ("null-type".into(), "Nullable".into()),
            ]
        );
    }

    #[test]
    fn initialize_tolerates_null_and_incompatible_protocol_version() {
        let init: InitializeResponse = serde_json::from_value(json!({
            "protocolVersion": 2,
            "agentCapabilities": null,
            "authMethods": null
        }))
        .unwrap();
        assert!(!init.is_supported_protocol());
        assert!(!init.agent_capabilities.load_session);
        assert!(init.supported_auth_methods().is_empty());

        let string_proto: InitializeResponse = serde_json::from_value(json!({
            "protocolVersion": "2025-06-01"
        }))
        .unwrap();
        assert!(!string_proto.is_supported_protocol());
    }

    #[test]
    fn prompt_response_parses_known_and_unknown_stop_reasons_with_extra_fields() {
        for (raw, expected) in [
            ("end_turn", StopReason::EndTurn),
            ("cancelled", StopReason::Cancelled),
            ("max_tokens", StopReason::MaxTokens),
            ("max_turn_requests", StopReason::MaxTurnRequests),
            ("refusal", StopReason::Refusal),
            ("custom_stop", StopReason::Other("custom_stop".into())),
        ] {
            let parsed: PromptResponse = serde_json::from_value(json!({
                "stopReason": raw,
                "usage": { "inputTokens": 42, "outputTokens": 11 },
                "_meta": { "model": "test" }
            }))
            .unwrap();
            assert_eq!(parsed.stop_reason, Some(expected));
        }
    }

    #[test]
    fn permission_params_and_responses_match_acp_wire_schema() {
        let params: RequestPermissionParams = serde_json::from_value(json!({
            "sessionId": "sess-1",
            "toolCall": {
                "toolCallId": "tc-1",
                "title": "Run SQL query",
                "kind": "execute",
                "rawInput": { "sql": "SELECT 1" }
            },
            "options": [
                { "optionId": "allow-1", "name": "Allow once", "kind": "allow_once", "_meta": {} },
                { "optionId": "", "name": "Malformed" },
                { "optionId": "deny-1", "name": "Reject", "kind": "reject_once" }
            ],
            "extraField": true
        }))
        .unwrap();
        assert_eq!(params.session_id.as_deref(), Some("sess-1"));
        assert_eq!(params.title(), "Run SQL query");
        assert_eq!(
            params.valid_options(),
            vec![
                ("allow-1".into(), "Allow once".into()),
                ("deny-1".into(), "Reject".into()),
            ]
        );

        let selected = serde_json::to_value(RequestPermissionResponse {
            outcome: RequestPermissionOutcome::Selected {
                option_id: "allow-1".into(),
            },
        })
        .unwrap();
        assert_eq!(
            selected,
            json!({ "outcome": { "outcome": "selected", "optionId": "allow-1" } })
        );

        let denied = serde_json::to_value(RequestPermissionResponse {
            outcome: RequestPermissionOutcome::Cancelled,
        })
        .unwrap();
        assert_eq!(denied, json!({ "outcome": { "outcome": "cancelled" } }));
    }

    #[test]
    fn session_updates_handle_known_variants_unknown_variants_and_extra_fields() {
        let chunk: SessionUpdateParams = serde_json::from_value(json!({
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "hello", "annotations": { "priority": 1 } },
                "_meta": { "seq": 1 }
            },
            "extra": "ignored"
        }))
        .unwrap();
        assert_eq!(chunk.session_id.as_deref(), Some("sess-1"));
        assert!(matches!(
            chunk.update,
            Some(SessionUpdate::AgentMessageChunk { ref content }) if content.text.as_deref() == Some("hello")
        ));

        let tool: SessionUpdateParams = serde_json::from_value(json!({
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-9",
                "title": "Edit cell",
                "status": "in_progress",
                "content": [{ "type": "diff", "path": "a.py" }]
            }
        }))
        .unwrap();
        assert!(matches!(
            tool.update,
            Some(SessionUpdate::ToolCallUpdate {
                tool_call_id: Some(ref id),
                title: Some(ref title),
                status: Some(ToolCallStatus::InProgress),
            }) if id == "tc-9" && title == "Edit cell"
        ));

        let plan: SessionUpdateParams = serde_json::from_value(json!({
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "plan",
                "entries": [
                    { "content": "Inspect error", "priority": "high", "status": "pending" },
                    { "content": "Patch cell", "priority": "medium" }
                ]
            }
        }))
        .unwrap();
        assert!(matches!(
            plan.update,
            Some(SessionUpdate::Plan { ref entries }) if entries.len() == 2
        ));

        let unknown_update: SessionUpdateParams = serde_json::from_value(json!({
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "agent_thought_chunk",
                "content": { "type": "text", "text": "thinking" },
                "nested": { "a": [1, 2] }
            }
        }))
        .unwrap();
        assert_eq!(unknown_update.update, Some(SessionUpdate::Other));

        let missing_tag: SessionUpdateParams = serde_json::from_value(json!({
            "sessionId": "sess-1",
            "update": { "custom": true }
        }))
        .unwrap();
        assert_eq!(missing_tag.update, Some(SessionUpdate::Other));
    }
}
