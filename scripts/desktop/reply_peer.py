"""Return a controlled ACP reply after a real notebook cell run."""

import json
import subprocess
import sys
import time
from pathlib import Path


PROMPT = "Check reply recovery"
CHUNKS = ("River sample ready.", "\n\nFinal count is seven.")
SESSION = "reply-recovery-session"
RUN_TITLE = "Run recovery fixture"


def _packet(**fields: object) -> str:
    return json.dumps({"jsonrpc": "2.0", **fields}) + "\n"


def _send(**fields: object) -> None:
    sys.stdout.write(_packet(**fields))
    sys.stdout.flush()


def _update(**fields: object) -> None:
    _send(method="session/update", params={"sessionId": SESSION, "update": fields})


def _run_cell(server: dict) -> dict:
    scope = json.loads(Path(server["args"][-1]).read_text(encoding="utf-8"))
    wire = _packet(id=1, method="initialize", params={"protocolVersion": "2025-06-18"})
    wire += _packet(id=2, method="tools/call", params={
        "name": "run_cell",
        "arguments": {
            "notebook": scope["notebook"],
            "cell": scope["cell"],
            "revision": scope["revision"],
            "request_id": "reply-recovery-run",
        },
    })
    output = subprocess.check_output(
        [server["command"], *server["args"]],
        env={item["name"]: item["value"] for item in server["env"]},
        input=wire, text=True, timeout=10,
    )
    _, reply = map(json.loads, output.splitlines())
    result = reply["result"]
    if result.get("isError"):
        raise RuntimeError(result["content"][0]["text"])
    return result["structuredContent"]


def main() -> None:
    """Run the local agent fixture."""
    server = None
    for line in sys.stdin:
        request = json.loads(line)
        method = request["method"]
        with Path("agent-wire.jsonl").open("a", encoding="utf-8") as trace:
            trace.write(line)
        if method == "initialize":
            result = {"protocolVersion": 1, "agentCapabilities": {"loadSession": True}}
        elif method in {"session/new", "session/load"}:
            server, = request["params"]["mcpServers"]
            result = {"sessionId": SESSION} if method == "session/new" else {}
        elif method == "session/prompt" and server is not None:
            assert request["params"]["prompt"][-1]["text"] == PROMPT
            run = _run_cell(server)
            _update(sessionUpdate="tool_call", toolCallId="recovery-run",
                    title=RUN_TITLE, status="completed")
            Path("run-receipt.json").write_text(json.dumps(run), encoding="utf-8")
            release = Path("complete-reply")
            deadline = time.monotonic() + 30
            while not release.is_file():
                if time.monotonic() >= deadline:
                    raise TimeoutError("The harness did not release the reply")
                time.sleep(0.05)
            for chunk in CHUNKS:
                _update(sessionUpdate="agent_message_chunk", content={"type": "text", "text": chunk})
            result = {"stopReason": "end_turn"}
        else:
            raise ValueError(f"Unexpected ACP request {method}")
        _send(id=request["id"], result=result)


if __name__ == "__main__":
    main()
