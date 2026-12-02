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
            send({"id": sequence, "result": {
                "protocolVersion": 1,
                "agentCapabilities": {"loadSession": mode not in {"live", "resume"}, "sessionCapabilities": {"resume": {}} if mode == "resume" else {}, "promptCapabilities": {"embeddedContext": True}},
                "authMethods": [{"id": "fixture", "name": "Fixture login"}],
            }})
        elif method == "authenticate":
            signed_in = params["methodId"] == "fixture"
            send({"id": sequence, "result": {}})
        elif method in {"session/new", "session/load", "session/resume"}:
            if mode == "auth" and not signed_in:
                send({"id": sequence, "error": {"code": -32000, "message": "login"}})
                continue
            session = params.get("sessionId", str(uuid.uuid4()))
            scope = Path(params["mcpServers"][0]["args"][-1])
            if method == "session/load":
                send({"method": "session/update", "params": {"sessionId": session, "update": {
                    "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "old history"},
                }}})
            send({"id": sequence, "result": {"sessionId": session} if method == "session/new" else {}})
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
                    "sessionId": session, "toolCall": {"toolCallId": "id", "title": "Read fixture"},
                    "options": [{"optionId": "one", "name": "Allow once", "kind": "allow_once"}],
                }})
                continue
            if text == "edit":
                receipt = {"notebook": active["notebook"], "session": "kernel", "cell": active["cell"],
                           "revision": active["revision"] + 1, "edit": "edit-1"}
                with Path(f"{scope}.{active['turn_id']}.jsonl").open("a") as links:
                    links.write((json.dumps(receipt) + "\n") * 2)
                send({"method": "session/update", "params": {"sessionId": session, "update": {
                    "sessionUpdate": "tool_call", "toolCallId": "one", "title": "Edit cell", "status": "completed",
                }}})
            send({"method": "session/update", "params": {"sessionId": session, "update": {
                "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text},
            }}})
            if text == "unwritable history":
                scope.parent.parent.chmod(0o500)
            send({"id": sequence, "result": {"stopReason": "end_turn"}})
        elif method == "session/cancel":
            send({"id": pending, "result": {"stopReason": "cancelled"}})
            pending = None
        elif sequence == "approval" and pending is not None:
            send({"id": pending, "result": {"stopReason": "end_turn"}})
            pending = None


if __name__ == "__main__":
    run(sys.argv[1])
