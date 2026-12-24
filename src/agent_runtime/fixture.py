"""ACP peer for desktop protocol tests. The mode is an explicit fixture argument."""
import json
import sys
import time
import uuid
from pathlib import Path
from typing import Any


def send(message: dict[str, Any]) -> None:
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", **message}) + "\n")
    sys.stdout.flush()


def run(mode: str) -> None:
    session = ""
    scope = Path()
    pending = None
    signed_in = False
    for line in sys.stdin:
        packet = json.loads(line)
        with Path("wire.jsonl").open("a") as trace:
            trace.write(json.dumps(packet) + "\n")
        method = packet.get("method")
        params = packet.get("params", {})
        sequence = packet.get("id")
        if method == "initialize":
            if mode == "auth_types":
                auth_methods = [
                    {"id": "env-only", "name": "Env login", "type": "env_var", "vars": [{"name": "API_KEY"}]},
                    {"id": "term-only", "name": "Terminal login", "type": "terminal", "args": ["--login"]},
                    {"id": "custom-agent", "name": "Custom SSO", "type": "oauth_pkce", "extraHint": True},
                    {"id": "std-agent", "name": "Agent login", "type": "agent"},
                    {"id": "legacy-agent", "name": "Legacy login"},
                ]
            else:
                auth_methods = [{"id": "fixture", "name": "Fixture login"}]
            result: dict[str, Any] = {
                "protocolVersion": 1,
                "agentCapabilities": {
                    "loadSession": mode not in {"live", "resume"},
                    "sessionCapabilities": {"resume": {}} if mode == "resume" else {},
                    "promptCapabilities": {"embeddedContext": True},
                    "experimentalExtra": {"nested": [1, 2, 3]},
                },
                "authMethods": auth_methods,
                "agentInfo": {"name": "fixture", "version": "1.0.0"},
                "_meta": {"traceId": "init-extra"},
            }
            send({"id": sequence, "result": result})
        elif method == "authenticate":
            signed_in = params["methodId"] in {"fixture", "custom-agent", "std-agent", "legacy-agent"}
            send({"id": sequence, "result": {"_meta": {"ok": True}}})
        elif method in {"session/new", "session/load", "session/resume"}:
            if mode in {"auth", "auth_types"} and not signed_in:
                send({"id": sequence, "error": {"code": -32000, "message": "login", "data": {"extra": 1}}})
                continue
            session = params.get("sessionId", str(uuid.uuid4()))
            arguments = params["mcpServers"][0]["args"]
            scope = Path(arguments[arguments.index("--scope-file") + 1])
            if method == "session/load":
                send({"method": "session/update", "params": {"sessionId": session, "update": {
                    "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "old history"},
                }}})
            send({"id": sequence, "result": {"sessionId": session, "modes": {"currentModeId": "default"}} if method == "session/new" else {"_meta": {}}})
            if mode == "stalled":
                time.sleep(60)
        elif method == "session/prompt":
            assert params["sessionId"] == session
            active = json.loads(scope.read_text())
            text = params["prompt"][-1]["text"]
            if text == "disconnect":
                sys.stderr.write("a" * 1048576 + "\nfixture exited\n")
                return
            if text == "broken history":
                Path(f"{scope}.{active['turn_id']}.jsonl").write_text("{\n")
            if text == "permission":
                pending = sequence
                send({"id": "approval", "method": "session/request_permission", "params": {
                    "sessionId": session,
                    "toolCall": {"toolCallId": "id", "title": "Read fixture", "kind": "read", "extra": 42},
                    "options": [{"optionId": "one", "name": "Allow once", "kind": "allow_once", "extra": True}],
                    "_meta": {"source": "fixture"},
                }})
                continue
            if text == "extra-updates":
                send({"method": "session/update", "params": {"sessionId": session, "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {"type": "text", "text": "internal thought"},
                    "extraField": {"ignored": True},
                }}})
                send({"method": "session/update", "params": {"sessionId": session, "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "image", "data": "AA==", "mimeType": "image/png"},
                }}})
            if text == "edit":
                receipt = {"notebook": active["notebook"], "session": "kernel", "cell": active["cell"],
                           "revision": active["revision"] + 1, "edit": "edit-1"}
                with Path(f"{scope}.{active['turn_id']}.jsonl").open("a") as links:
                    links.write((json.dumps(receipt) + "\n") * 2)
                send({"method": "session/update", "params": {"sessionId": session, "update": {
                    "sessionUpdate": "tool_call", "toolCallId": "one", "title": "Edit cell", "status": "completed",
                }}})
            send({"method": "session/update", "params": {"sessionId": session, "update": {
                "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text, "annotations": {"audience": ["user"]}},
            }}})
            if text == "unwritable history":
                scope.parent.parent.chmod(0o500)
            send({"id": sequence, "result": {"stopReason": "end_turn", "usage": {"inputTokens": 10}}})
        elif method == "session/cancel":
            send({"id": pending, "result": {"stopReason": "cancelled"}})
            pending = None
        elif sequence == "approval" and pending is not None:
            outcome = params if "outcome" in params else packet.get("result", {}).get("outcome", {})
            if outcome.get("outcome") == "cancelled":
                send({"method": "session/update", "params": {"sessionId": session, "update": {
                    "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "denied"},
                }}})
            send({"id": pending, "result": {"stopReason": "end_turn"}})
            pending = None


if __name__ == "__main__":
    run(sys.argv[1])
