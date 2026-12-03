"""Exercise the built Turbobook executable and its real session process."""

import base64
import concurrent.futures
import json
import os
import signal
import subprocess
import sys
import tempfile
import time
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any

import pytest


REPO = Path(__file__).resolve().parents[1]
BINARY = Path(os.environ.get("TURBOBOOK_TEST_BINARY", REPO / "target/debug/turbobook")).resolve()
PNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg=="


class App:
    def __init__(self, root: Path) -> None:
        self.root = root
        self.notebook = root / "analysis notebook.tb"
        self.env = {
            **os.environ,
            "TURBOBOOK_RUNTIME_DIR": str(root / "sock"),
            "TURBOBOOK_STATE_DIR": str(root / "state"),
        }

    def command(self, args: tuple[str, ...], attach: bool) -> list[str]:
        common = ["--notebook", str(self.notebook)] if attach else []
        return [str(BINARY), *common, *args]

    def call(
        self, *args: str, source: str | None = None, code: int = 0, attach: bool = True
    ) -> dict[str, Any] | list[Any] | None:
        complete = subprocess.run(
            self.command(args, attach),
            cwd=self.root,
            env=self.env,
            input=source or "",
            text=True,
            capture_output=True,
            timeout=12,
        )
        assert complete.returncode == code, (
            f"{args}: expected exit {code}, received {complete.returncode}\n"
            f"stdout: {complete.stdout}\nstderr: {complete.stderr}"
        )
        response = json.loads(complete.stdout)
        assert response["version"] == 1
        return response.get("data")

    def start(self) -> dict[str, Any]:
        return self.call("session", "start", str(self.notebook), "--python", sys.executable, attach=False)

    def status(self) -> dict[str, Any]:
        return self.call("session", "status")

    def launch(self, *args: str, source: str) -> subprocess.Popen:
        process = subprocess.Popen(
            self.command(args, True),
            cwd=self.root,
            env=self.env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        assert process.stdin is not None
        process.stdin.write(source)
        process.stdin.close()
        return process

    def wait_for(self, condition: Callable[[], Any]) -> Any:
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            result = condition()
            if result:
                return result
            time.sleep(0.03)
        pytest.fail("session did not reach the expected state")


@pytest.fixture
def cli() -> Iterator[App]:
    assert BINARY.is_file(), f"build the CLI before running integration tests: {BINARY}"
    with tempfile.TemporaryDirectory(prefix="tb-test-", dir="/tmp") as path:
        cli = App(Path(path).resolve())
        try:
            yield cli
        finally:
            sessions = cli.call("session", "list", attach=False)
            for session in sessions:
                cli.call("session", "stop", "--session", session["id"], "--force", attach=False)


def result_text(run: dict[str, Any]) -> str:
    return "".join(output.get("text", "") for output in run["outputs"])


def test_concurrent_opens_join_and_shared_globals_persist(cli: App) -> None:
    with concurrent.futures.ThreadPoolExecutor(2) as clients:
        starts = [clients.submit(cli.start) for _ in range(2)]
        first, second = [start.result() for start in starts]
    assert first["id"] == second["id"]
    assert first["lifetime"] == second["lifetime"] == "headless"
    assert len(cli.call("session", "list", attach=False)) == 1

    setup = cli.call("cell", "add", "--stdin", "--run", "--request-id", "setup", source="x = 41")
    assert setup["run"]["outcome"] == "succeeded"
    added = cli.call("cell", "add", "--stdin", "--run", "--request-id", "answer", source="x + 1")
    cell = cli.call("cell", "get", added["run"]["cell"])
    assert result_text(added["run"]) == "42"

    updated = cli.call(
        "cell", "edit", cell["id"], "--revision", str(cell["revision"]),
        "--stdin", "--run", "--request-id", "new-answer", source="x + 2",
    )
    assert updated["run"]["cell"] == cell["id"]
    assert result_text(updated["run"]) == "43"
    cells = cli.call("cell", "list")["cells"]
    assert len(cells) == 2
    assert cells[-1]["result_revision"] == updated["run"]["revision"]

    scratch = cli.call("eval", "--stdin", "--request-id", "scratch", source="x - 1")
    assert result_text(scratch["run"]) == "40"
    assert len(cli.call("cell", "list")["cells"]) == 2
    kept = cli.call("run", "keep", scratch["run"]["id"])
    assert kept["outputs"][0]["text"] == "40"
    assert len(cli.call("cell", "list")["cells"]) == 3


def test_queue_pauses_for_changed_source_and_python_failure(cli: App) -> None:
    cli.start()
    slow = cli.call(
        "eval", "--stdin", "--request-id", "block", "--detach",
        source="""from pathlib import Path
import sys, time
sys.stdout.write("waiting")
deadline = time.monotonic() + 10
while not Path("release").exists() and time.monotonic() < deadline:
    time.sleep(0.025)""",
    )
    observed = cli.wait_for(lambda: cli.call("run", "get", slow["id"])["outputs"])
    assert observed[0]["text"] == "waiting"
    assert cli.status()["active"] == slow["id"]

    cell = cli.call("cell", "add", "--stdin", source="100")
    queued = cli.call(
        "cell", "run", cell["id"], "--revision", str(cell["revision"]),
        "--request-id", "queued", "--detach",
    )
    current = cli.call("cell", "edit", cell["id"], "--revision", str(cell["revision"]), "--stdin", source="123")
    assert cli.call("queue")["pending"] == [queued["id"]]

    (cli.root / "release").touch()
    pause = cli.wait_for(lambda: cli.call("queue")["pause"])
    assert pause["reason"] == "source_changed"
    assert pause["run"] == queued["id"]
    assert pause["submitted_revision"] == cell["revision"]
    assert pause["current_revision"] == current["revision"]
    waiting = cli.call("run", "wait", queued["id"], code=3)
    assert waiting["run"]["outcome"] is None
    assert waiting["pause"]["id"] == pause["id"]

    cli.call("run", "resolve", pause["id"], "current", "--revision", str(current["revision"]))
    updated = cli.call("run", "wait", queued["id"])["run"]
    assert updated["cell"] == cell["id"]
    assert updated["revision"] == current["revision"]
    assert result_text(updated) == "123"

    failure = cli.call("eval", "--stdin", "--request-id", "fail", source="raise ValueError('stop')", code=1)
    assert failure["run"]["outcome"] == "failed"
    pause = cli.wait_for(lambda: cli.call("queue")["pause"])
    assert pause["reason"] == "run_failed"
    pending = cli.call("eval", "--stdin", "--request-id", "pending", "--detach", source="124")
    canceled = cli.call("eval", "--stdin", "--request-id", "cancel-me", "--detach", source="raise Exception('never')")
    cli.call("run", "cancel", canceled["id"])
    assert cli.call("run", "get", canceled["id"])["outcome"] == "canceled"
    cli.call("queue", "resume", pause["id"])
    assert result_text(cli.call("run", "wait", pending["id"])["run"]) == "124"


def test_client_disconnect_leaves_run_and_retry_does_not_execute_twice(cli: App) -> None:
    cli.start()
    source = """from pathlib import Path
import time
attempts = globals().get("attempts", 0) + 1
Path("started").touch()
deadline = time.monotonic() + 10
while not Path("release").exists() and time.monotonic() < deadline:
    time.sleep(0.025)
attempts"""
    with cli.launch("eval", "--stdin", "--request-id", "once", source=source) as client:
        cli.wait_for(lambda: (cli.root / "started").is_file())
        original = cli.status()["active"]
        assert original is not None
        client.kill()
        client.wait(timeout=3)
    (cli.root / "release").touch()

    repeated = cli.call("eval", "--stdin", "--request-id", "once", source=source)["run"]
    assert repeated["id"] == original
    assert result_text(repeated) == "1"
    rejected = cli.call("eval", "--stdin", "--request-id", "once", source="2", code=2)
    assert rejected["code"] == "conflict"
    assert result_text(cli.call("eval", "--stdin", "--request-id", "attempts", source="attempts")["run"]) == "1"


def test_interrupt_and_continue_in_the_same_interpreter(cli: App) -> None:
    cli.start()
    active = cli.call(
        "eval", "--stdin", "--request-id", "active", "--detach",
        source="""import time
from pathlib import Path
x = 41
Path("sleeping").touch()
time.sleep(20)""",
    )
    cli.wait_for(lambda: (cli.root / "sleeping").is_file())
    cli.call("run", "interrupt", active["id"])
    interrupted = cli.call("run", "wait", active["id"], code=1)["run"]
    assert interrupted["outcome"] == "interrupted"
    pause = cli.wait_for(lambda: cli.call("queue")["pause"])
    cli.call("queue", "resume", pause["id"])
    assert result_text(cli.call("eval", "--stdin", "--request-id", "next", source="x + 1")["run"]) == "42"


def test_legacy_save_reopen_and_independent_verification(cli: App) -> None:
    cli.notebook.write_text(json.dumps({
        "version": 1, "metadata": {"title": "Legacy"},
        "cells": [{
            "id": "legacy", "type": "", "source": "from pathlib import Path\nPath('executed').touch()\nx + 1",
            "outputs": None, "meta": {},
        }],
    }))
    snapshot = cli.start()
    assert snapshot["cells"][0]["id"] == "legacy"
    assert not (cli.root / "executed").exists()

    cli.call("eval", "--stdin", "--request-id", "scratch", source="x = 41")
    run = cli.call("cell", "run", "legacy", "--revision", "1", "--request-id", "legacy-run")["run"]
    assert result_text(run) == "42"
    stale = cli.call("save", "--revision", str(snapshot["revision"]), code=2)
    assert stale["code"] == "conflict"
    current = cli.status()
    cli.call("save", "--revision", str(current["revision"]))
    normalized = json.loads(cli.notebook.read_text())
    assert normalized["metadata"]["title"] == "Legacy"
    assert normalized["cells"][0]["type"] == "code"
    assert normalized["cells"][0]["outputs"][0]["text"] == "42"

    report = cli.call("verify", str(cli.notebook), "--python", sys.executable, code=1, attach=False)
    assert report["passed"] is False
    assert report["cells"][0]["cell"] == "legacy"
    assert report["cells"][0]["outputs"][-1]["ename"] == "NameError"

    cli.call("session", "stop")
    (cli.root / "executed").unlink()
    reopened = cli.start()
    assert reopened["id"] != snapshot["id"]
    assert reopened["cells"][0]["id"] == "legacy"
    assert reopened["cells"][0]["previous_session"]
    assert reopened["cells"][0]["outputs"][0]["text"] == "42"
    assert not (cli.root / "executed").exists()


def test_recovery_restores_cells_without_replaying_inflight_python(cli: App) -> None:
    first = cli.start()
    added = cli.call("cell", "add", "--stdin", source="x + 1")
    in_flight = cli.call(
        "eval", "--stdin", "--request-id", "side-effect", "--detach",
        source="""from pathlib import Path
import time
with Path("counter").open("a") as file:
    file.write("once")
time.sleep(20)""",
    )
    cli.wait_for(lambda: (cli.root / "counter").is_file() and (cli.root / "counter").read_text() == "once")
    processes = subprocess.run(["ps", "-axo", "pid=,command="], capture_output=True, text=True, check=True)
    suffix = f" __serve {first['id']}"
    owners = [int(line.split(None, 1)[0]) for line in processes.stdout.splitlines() if line.endswith(suffix)]
    assert len(owners) == 1, owners
    os.kill(owners[0], signal.SIGKILL)
    cli.wait_for(lambda: not cli.call("session", "list", attach=False))

    second = cli.start()
    assert second["id"] != first["id"]
    assert second["recovery_available"]
    assert second["unknown_runs"] == [in_flight["id"]]
    cli.call("recover", "restore")
    recovered = cli.status()
    assert recovered["cells"][0]["id"] == added["id"]
    assert recovered["cells"][0]["source"] == "x + 1"
    assert recovered["pending"] == []
    assert (cli.root / "counter").read_text() == "once"


def test_export_png_from_worker_without_shell_output_noise(cli: App) -> None:
    cli.start()
    source = f"""import base64
class Plot:
    def _repr_png_(self):
        return base64.b64decode({PNG!r})
Plot()"""
    run = cli.call("eval", "--stdin", "--request-id", "image", source=source)["run"]
    destination = cli.root / "plot.png"
    cli.call("run", "export", run["id"], "--output", "0", str(destination))
    assert destination.read_bytes() == base64.b64decode(PNG)

    cell = cli.call("run", "keep", run["id"])
    cli.call("save", "--revision", str(cli.status()["revision"]))
    cli.call("session", "stop")
    reopened = cli.start()
    assert reopened["cells"][0]["previous_session"]
    assert reopened["cells"][0]["result_revision"] == cell["revision"]
    saved = cli.root / "saved.png"
    cli.call("cell", "export", cell["id"], str(saved))
    assert saved.read_bytes() == destination.read_bytes()
