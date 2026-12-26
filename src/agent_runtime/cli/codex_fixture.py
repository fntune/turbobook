#!/usr/bin/env python3
import json
import os
import sys
import time
from pathlib import Path


def receive(method: str) -> dict:
    packet = json.loads(sys.stdin.readline())
    assert packet["method"] == method
    return packet


def send(**packet: object) -> None:
    sys.stdout.write(f"{json.dumps(packet)}\n")
    sys.stdout.flush()


def notify(method: str, **params: object) -> None:
    send(method=method, params={"threadId": "thread", "turnId": "turn", **params})


def message(event: str, item: str, phase: str | None, text: str = "") -> None:
    notify(f"item/{event}", item={"type": "agentMessage", "id": item, "phase": phase, "text": text})


def delta(item: str, text: str) -> None:
    notify("item/agentMessage/delta", itemId=item, delta=text)


def complete(text: str) -> None:
    message("completed", "answer", "final_answer", text)
    notify("turn/completed", turn={"id": "turn", "status": "completed"})


def main() -> None:
    assert sys.argv[1:4] == ["app-server", "--listen", "stdio://"]
    args = sys.argv[4:]
    for setting in [
        "mcp_servers={}", "features.shell_tool=false", "features.hooks=false", "features.goals=false",
        "tools.experimental_request_user_input.enabled=false",
    ]:
        assert setting in args
    profile = Path(os.environ["CODEX_HOME"])
    assert profile.parent.samefile(Path.cwd())
    assert {path.name for path in profile.iterdir()} == {"auth.json", "auth.lock"}
    assert all(path.is_symlink() for path in profile.iterdir())
    assert "OPENAI_API_KEY" not in os.environ

    send(id=receive("initialize")["id"], result={})
    receive("initialized")
    thread = receive("thread/start")
    assert thread["params"] == {
        "ephemeral": True, "approvalPolicy": "never", "sandbox": "read-only", "environments": []
    }
    send(id=thread["id"], result={
        "thread": {"id": "thread", "ephemeral": True},
        "approvalPolicy": "never",
        "sandbox": {"type": "readOnly", "networkAccess": False},
    })
    turn = receive("turn/start")
    assert turn["params"]["threadId"] == "thread"
    prompt = turn["params"]["input"][0]["text"]
    assert "book.tb" not in prompt
    assert prompt not in sys.argv
    summary = prompt.startswith("The notebook has received your proposal.")
    planning = prompt.startswith("You are Turbobook Agent.")
    if planning:
        send(id=turn["id"], result={"turn": {"id": "turn"}})
    exe = Path(sys.argv[0])
    if "slow reply" in prompt:
        exe.with_suffix(".started").touch()
        time.sleep(30)
        return
    if "outside mode" in prompt:
        complete(json.dumps({"kind": "tool", "name": "run_experiment", "arguments": {}}))
        return
    if planning:
        assert "Matplotlib" in prompt and "interactive_chart" in prompt
        blocked = "import threading\nthreading.Event().wait(30)"
        if "interrupt live batch" in prompt:
            complete(json.dumps({"kind": "tool", "name": "propose_cells", "arguments": {
                "request_id": "batch", "run": True, "cells": [{"source": blocked}, {"source": "2 + 2"}],
            }}))
            return
        if "experiment receipt" in prompt:
            if "Completed operation:" not in prompt:
                complete(json.dumps({"kind": "tool", "name": "create_exploration", "arguments": {}}))
                return
            result = json.loads(prompt.rsplit("\nResult: ", 1)[1])
            if "results" in result:
                complete(json.dumps({"kind": "answer", "text": "Done"}))
                return
            source = blocked if "interrupt experiment" in prompt else "2 + 2"
            complete(json.dumps({"kind": "tool", "name": "run_experiment", "arguments": {
                "exploration": result["id"], "request_id": "experiment", "source": source,
            }}))
            return
        if "Completed operation:" not in prompt:
            complete(json.dumps({"kind": "tool", "name": "inspect_runtime", "arguments": {}}))
            return
        request = json.dumps({"kind": "tool", "name": "propose_cells", "arguments": {
            "cells": [{"source": "x = 2"}], "request_id": "proposal",
        }})
        message("started", "answer", "final_answer")
        delta("answer", request[:20])
        delta("answer", request[20:])
        complete(request)
        return

    if summary:
        assert "awaiting_user" in prompt
    notify("turn/started", turn={"id": "turn", "status": "inProgress"})
    notify("item/reasoning/textDelta", itemId="reasoning", delta="private reasoning")
    message("started", "commentary", "commentary")
    delta("commentary", "private commentary")
    message("completed", "commentary", "commentary", "private commentary")
    message("started", "answer", "final_answer")
    notify("item/agentMessage/delta", threadId="other", itemId="answer", delta="unrelated")
    delta("answer", "Proposed " if summary else "Epoch ")
    deadline = time.monotonic() + 4
    while not exe.with_suffix(".continue").is_file():
        assert time.monotonic() < deadline
        time.sleep(0.01)
    delta("answer", "one cell." if summary else "6")
    complete("Proposed one cell." if summary else "Epoch 6")
    send(id=turn["id"], result={"turn": {"id": "turn"}})
    assert sys.stdin.read() == ""


if __name__ == "__main__":
    main()
