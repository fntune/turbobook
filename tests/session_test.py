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


@pytest.mark.parametrize("example", ["demo", "checkpoints"])
def test_installed_example_is_complete_and_never_overwrites(cli: App, example: str) -> None:
    filename = f"{example}.tb"
    result = cli.call("example", example, attach=False)
    assert result["path"] == filename
    path = cli.root / filename
    assert path.read_bytes() == (REPO / "examples" / filename).read_bytes()
    path.write_text("user data")
    cli.call("example", example, code=4, attach=False)
    assert path.read_text() == "user data"


def test_live_revision_is_saved_before_dispatch_and_kept_after_delete(cli: App) -> None:
    cli.start()
    source = (
        "import json\n"
        "from pathlib import Path\n"
        "doc = json.loads(Path('analysis notebook.tb').read_text())\n"
        "doc['cells'][0]['meta']['turbobook_source_revision']\n"
    )
    cell = cli.call("cell", "add", "--stdin", source="0")
    run = cli.call(
        "cell", "edit", cell["id"], "--revision", str(cell["revision"]),
        "--stdin", "--run", "--request-id", "read-saved", source=source,
    )["run"]
    assert result_text(run) == "2"
    disk = json.loads(cli.notebook.read_text(encoding="utf-8"))
    assert disk["cells"][0]["source"] == source
    cli.call("cell", "delete", cell["id"], "--revision", "2")
    cli.call("save", "--revision", str(cli.status()["revision"]))
    cli.call("session", "stop")

    cli.start()
    history = cli.call("run", "history", "--cell", cell["id"])
    assert [row["id"] for row in history["executions"]] == [run["id"]]
    archived = cli.call("run", "history", run["id"])
    assert archived["source"] == source
    assert archived["revision"] == 2
    assert archived["actor"] == {"kind": "cli", "id": "cli"}
    assert archived["outcome"] == "succeeded"
    assert archived["output_count"] == 1
    assert archived["output_previews"][0]["output"]["text"] == "2"
    assert json.loads(cli.notebook.read_text(encoding="utf-8"))["cells"] == []


def test_live_run_stops_before_dispatch_when_notebook_changes_on_disk(cli: App) -> None:
    cli.start()
    source = "from pathlib import Path\nPath('executed').touch()"
    cell = cli.call("cell", "add", "--stdin", source=source)
    cli.call("save", "--revision", str(cli.status()["revision"]))
    original = cli.notebook.read_bytes()
    cli.notebook.write_bytes(original + b"\n")

    run = cli.call(
        "cell", "run", cell["id"], "--revision", str(cell["revision"]),
        "--request-id", "refuse-unsaved", code=1,
    )["run"]
    assert run["outcome"] == "failed"
    assert not run["started"]
    assert "changed on disk" in result_text(run)
    assert not (cli.root / "executed").exists()
    assert cli.call("run", "history")["executions"] == []


def test_untitled_live_execution_uses_private_notebook_and_preserves_save_as(cli: App) -> None:
    session = cli.call("session", "start", "--python", sys.executable, attach=False)

    def untitled(*args: str, source: str | None = None) -> Any:
        return cli.call("--session", session["id"], *args, source=source, attach=False)

    run = untitled(
        "cell", "add", "--stdin", "--run", "--request-id", "private", source="6 * 7",
    )["run"]
    assert result_text(run) == "42"
    assert untitled("session", "status")["path"] is None
    private, = (cli.root / "state" / "recovery").glob("untitled-*.tb")
    assert private.stat().st_mode & 0o077 == 0
    assert json.loads(private.read_text(encoding="utf-8"))["cells"][0]["source"] == "6 * 7"

    untitled("save", "--revision", str(untitled("session", "status")["revision"]), "--path", str(cli.notebook))
    assert not private.exists()
    assert cli.call("run", "history", run["id"])["source"] == "6 * 7"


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

    scratch = cli.call("eval", "--stdin", "--import", "x", "--request-id", "scratch",
                       source="x -= 1\nx")
    assert result_text(scratch["run"]) == "40"
    assert len(cli.call("cell", "list")["cells"]) == 2
    kept = cli.call("run", "keep", scratch["run"]["id"])
    assert kept["outputs"] == []
    assert cli.call("cell", "get", kept["id"]).get("result_revision") is None
    assert len(cli.call("cell", "list")["cells"]) == 3
    main = cli.call("eval", "--stdin", "--import", "x", "--request-id", "check-main", source="x")
    assert result_text(main["run"]) == "41"


def test_queue_pauses_for_changed_source_and_python_failure(cli: App) -> None:
    cli.start()
    slow = cli.call(
        "cell", "add", "--run", "--stdin", "--request-id", "block", "--detach",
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

    # Solo failure does not pause the queue when nothing else is pending (FNT-246a).
    solo_failure = cli.call("eval", "--stdin", "--request-id", "solo-fail", source="raise ValueError('solo')", code=1)
    assert solo_failure["run"]["outcome"] == "failed"
    assert solo_failure["pause"] is None
    assert cli.call("queue")["pause"] is None

    # Failure WITH a pending run in the queue pauses with run_failed.
    gate = cli.root / "fail-gate"
    gated_fail = cli.call(
        "cell", "add", "--run", "--stdin", "--request-id", "fail", "--detach",
        source="""from pathlib import Path
import time
Path("fail-started").touch()
deadline = time.monotonic() + 10
while not Path("fail-gate").exists() and time.monotonic() < deadline:
    time.sleep(0.025)
raise ValueError('stop')""",
    )
    cli.wait_for(lambda: (cli.root / "fail-started").is_file())
    pending = cli.call("eval", "--stdin", "--request-id", "pending", "--detach", source="124")
    canceled = cli.call("eval", "--stdin", "--request-id", "cancel-me", "--detach", source="raise Exception('never')")
    gate.touch()
    failure = cli.call("run", "wait", gated_fail["id"], code=1)
    assert failure["run"]["outcome"] == "failed"
    pause = cli.wait_for(lambda: cli.call("queue")["pause"])
    assert pause["reason"] == "run_failed"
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
    submit = ("cell", "add", "--run", "--stdin", "--request-id", "once")
    with cli.launch(*submit, source=source) as client:
        cli.wait_for(lambda: (cli.root / "started").is_file())
        original = cli.status()["active"]
        assert original is not None
        client.kill()
        client.wait(timeout=3)
    (cli.root / "release").touch()

    repeated = cli.call(*submit, source=source)["run"]
    assert repeated["id"] == original
    assert result_text(repeated) == "1"
    rejected = cli.call(*submit, source="2", code=2)
    assert rejected["code"] == "conflict"
    assert result_text(cli.call("eval", "--stdin", "--import", "attempts",
                                "--request-id", "attempts", source="attempts")["run"]) == "1"


def test_interrupt_and_continue_in_the_same_interpreter(cli: App) -> None:
    cli.start()
    active = cli.call(
        "cell", "add", "--run", "--stdin", "--request-id", "active", "--detach",
        source="""import time
from pathlib import Path
x = 41
Path("sleeping").touch()
time.sleep(20)""",
    )
    cli.wait_for(lambda: (cli.root / "sleeping").is_file())
    cli.call("run", "interrupt", active["id"])
    interrupted = cli.call("run", "wait", active["id"], code=1)
    assert interrupted["run"]["outcome"] == "interrupted"
    assert interrupted["pause"] is None
    assert cli.call("queue")["pause"] is None
    following = cli.call("cell", "add", "--run", "--stdin", "--request-id", "next", source="x + 1")
    assert result_text(following["run"]) == "42"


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

    cli.call("cell", "add", "--run", "--stdin", "--request-id", "setup", source="x = 41")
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
    in_flight = cli.call(
        "cell", "add", "--run", "--stdin", "--request-id", "side-effect", "--detach",
        source="""from pathlib import Path
import time
with Path("counter").open("a") as file:
    file.write("once")
time.sleep(20)""",
    )
    cli.wait_for(lambda: (cli.root / "counter").is_file() and (cli.root / "counter").read_text() == "once")
    added = cli.call("cell", "add", "--stdin", source="x + 1")
    proc_root = Path("/proc")
    if proc_root.is_dir():
        owners = []
        for entry in proc_root.iterdir():
            if not entry.name.isdigit():
                continue
            try:
                raw = (entry / "cmdline").read_bytes()
            except OSError:
                continue
            args = [part.decode("utf-8", errors="replace") for part in raw.split(b"\0") if part]
            if len(args) >= 2 and args[-2] == "__serve" and args[-1] == first["id"]:
                owners.append(int(entry.name))
    else:
        processes = subprocess.run(
            ["ps", "-axww", "-o", "pid=,command="], capture_output=True, text=True, check=True
        )
        suffix = f" __serve {first['id']}"
        owners = [
            int(line.split(None, 1)[0])
            for line in processes.stdout.splitlines()
            if line.rstrip().endswith(suffix)
        ]
    assert len(owners) == 1, owners
    os.kill(owners[0], signal.SIGKILL)
    cli.wait_for(lambda: not cli.call("session", "list", attach=False))

    second = cli.start()
    assert second["id"] != first["id"]
    assert second["recovery_available"]
    assert second["unknown_runs"] == [in_flight["id"]]
    cli.call("recover", "restore")
    recovered = cli.status()
    assert recovered["cells"][1]["id"] == added["id"]
    assert recovered["cells"][1]["source"] == "x + 1"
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
    assert cell["outputs"] == []
    cli.call("cell", "run", cell["id"], "--revision", str(cell["revision"]), "--request-id", "keep-plot")
    cli.call("save", "--revision", str(cli.status()["revision"]))
    cli.call("session", "stop")
    reopened = cli.start()
    assert reopened["cells"][0]["previous_session"]
    assert reopened["cells"][0]["result_revision"] == cell["revision"]
    saved = cli.root / "saved.png"
    cli.call("cell", "export", cell["id"], str(saved))
    assert saved.read_bytes() == destination.read_bytes()


def test_core_notebook_operations_via_cli(cli: App) -> None:
    cli.start()
    c1 = cli.call("cell", "add", "--stdin", source="a = 10\na")
    md = cli.call("cell", "add", "--stdin", "--type", "markdown", source="# Notes")
    c2 = cli.call("cell", "add", "--stdin", source="b = a + 5\nb")
    c3 = cli.call("cell", "add", "--stdin", source="c = b * 2\nc")
    assert md["type"] == "markdown"

    # Run All skips markdown cells and executes code cells in order.
    ran_all = cli.call("cell", "run-all", "--request-id", "all-1")
    assert ran_all["pause"] is None
    assert [r["cell"] for r in ran_all["runs"]] == [c1["id"], c2["id"], c3["id"]]
    assert [result_text(r) for r in ran_all["runs"]] == ["10", "15", "30"]
    assert all(r.get("duration_ms") is not None for r in ran_all["runs"])

    # Deduplication of RunRange returns identical run IDs; different scope conflicts.
    again = cli.call("cell", "run-all", "--request-id", "all-1")
    assert [r["id"] for r in again["runs"]] == [r["id"] for r in ran_all["runs"]]
    conflict = cli.call("cell", "run-below", c2["id"], "--request-id", "all-1", code=2)
    assert conflict["code"] == "conflict"

    # Check exec telemetry on cells.
    c3_view = cli.call("cell", "get", c3["id"])
    assert c3_view["exec_count"] == 3
    assert c3_view["exec_ms"] is not None

    # Run Above / Run Below target exact slices (skipping markdown).
    above = cli.call("cell", "run-above", c2["id"], "--request-id", "above-1")
    assert [r["cell"] for r in above["runs"]] == [c1["id"]]
    below = cli.call("cell", "run-below", c2["id"], "--request-id", "below-1")
    assert [r["cell"] for r in below["runs"]] == [c2["id"], c3["id"]]

    # Clear single cell output, then clear all outputs.
    cli.call("cell", "clear", c2["id"])
    c2_cleared = cli.call("cell", "get", c2["id"])
    assert c2_cleared["outputs"] == []
    assert "exec_count" not in c2_cleared
    assert cli.call("cell", "get", c3["id"])["outputs"] != []

    cli.call("cell", "clear", "--all")
    for cid in (c1["id"], c2["id"], c3["id"]):
        assert cli.call("cell", "get", cid)["outputs"] == []

    # Move cells up, down, and to explicit index.
    cli.call("cell", "move", c3["id"], "--revision", "1", "--up")
    assert [c["id"] for c in cli.call("cell", "list")["cells"]] == [c1["id"], md["id"], c3["id"], c2["id"]]
    cli.call("cell", "move", c3["id"], "--revision", "1", "--down")
    assert [c["id"] for c in cli.call("cell", "list")["cells"]] == [c1["id"], md["id"], c2["id"], c3["id"]]
    cli.call("cell", "move", c3["id"], "--revision", "1", "--to", "0")
    assert [c["id"] for c in cli.call("cell", "list")["cells"]] == [c3["id"], c1["id"], md["id"], c2["id"]]
    assert cli.call("cell", "move", c3["id"], "--revision", "1", "--to", "99", code=2)["code"] == "invalid"

    # Duplicate code and markdown cells right below original.
    dup = cli.call("cell", "duplicate", md["id"], "--revision", "1")
    assert dup["id"] != md["id"]
    assert dup["type"] == "markdown"
    assert dup["source"] == "# Notes"
    ids = [c["id"] for c in cli.call("cell", "list")["cells"]]
    assert ids.index(dup["id"]) == ids.index(md["id"]) + 1

    # Restart kernel: invalid python fails without destroying running kernel globals.
    bad = cli.call("session", "restart", "--python", str(cli.root / "missing-py"), code=2)
    assert bad["code"] == "session_error"
    assert result_text(cli.call("eval", "--stdin", "--import", "a",
                                "--request-id", "still-alive", source="a")["run"]) == "10"

    # Valid restart kills worker, resets globals & exec_count, marks existing outputs previous_session.
    cli.call("cell", "run", c1["id"], "--revision", "1", "--request-id", "before-restart")
    cli.call("session", "restart", "--python", sys.executable)
    assert cli.call("cell", "get", c1["id"])["previous_session"] is True
    missing_global = cli.call("cell", "add", "--run", "--stdin", "--request-id",
                              "after-restart", source="a", code=1)
    assert missing_global["run"]["outcome"] == "failed"
    assert missing_global["run"]["outputs"][-1]["ename"] == "NameError"

    # Restart during an active + queued run interrupts active and cancels pending without pausing.
    blocker = cli.call(
        "cell", "add", "--run", "--stdin", "--request-id", "block-restart", "--detach",
        source="from pathlib import Path\nimport time\nPath('r-active').touch()\ntime.sleep(20)",
    )
    cli.wait_for(lambda: (cli.root / "r-active").is_file())
    queued = cli.call("eval", "--stdin", "--request-id", "queued-restart", "--detach", source="99")
    cli.call("session", "restart")
    assert cli.call("run", "get", blocker["id"])["outcome"] == "interrupted"
    assert cli.call("run", "get", queued["id"])["outcome"] == "canceled"
    assert cli.call("queue")["pause"] is None
    assert result_text(cli.call("eval", "--stdin", "--request-id", "post-restart", source="1 + 1")["run"]) == "2"


def test_deferred_python_probe_allows_fast_open_and_late_interpreter_switch(cli: App) -> None:
    missing_py = cli.root / "does-not-exist-python"
    started = cli.call(
        "session", "start", str(cli.notebook), "--python", str(missing_py), attach=False,
    )
    assert started["id"]
    # Editing and saving work with zero Python subprocesses.
    cell = cli.call("cell", "add", "--stdin", source="40 + 2")
    cli.call("save", "--revision", str(cli.status()["revision"]))
    # First execution probes Python and fails cleanly without crashing the session.
    failed = cli.call(
        "cell", "run", cell["id"], "--revision", "1", "--request-id", "bad-py", code=1,
    )
    assert failed["run"]["outcome"] == "failed"
    assert failed["pause"] is None
    # Switching interpreter via session restart unlocks execution.
    cli.call("session", "restart", "--python", sys.executable)
    ok = cli.call("cell", "run", cell["id"], "--revision", "1", "--request-id", "good-py")
    assert ok["run"]["outcome"] == "succeeded"
    assert result_text(ok["run"]) == "42"


def test_markdown_cells_and_ipynb_import_export_round_trip(cli: App) -> None:
    cli.start()
    # Reject running a markdown cell on add or run.
    rejected = cli.call(
        "cell", "add", "--stdin", "--type", "markdown", "--run", "--request-id", "bad-md",
        source="# Heading", code=2,
    )
    assert rejected["code"] == "invalid"
    md = cli.call("cell", "add", "--stdin", "--type", "markdown", source="# Heading\n\nBody")
    assert md["type"] == "markdown"
    run_md = cli.call("cell", "run", md["id"], "--revision", "1", "--request-id", "run-md", code=2)
    assert run_md["code"] == "invalid"

    code_cell = cli.call("cell", "add", "--stdin", source="x = 21\nx * 2")
    cli.call("cell", "run", code_cell["id"], "--revision", "1", "--request-id", "run-code")
    assert cli.call("cell", "get", code_cell["id"])["outputs"][0]["text"] == "42"

    # Converting code -> markdown clears outputs and bumps revision; converting back works.
    as_md = cli.call("cell", "set-type", code_cell["id"], "--revision", "1", "markdown")
    assert as_md["type"] == "markdown"
    assert as_md["revision"] == 2
    assert as_md["outputs"] == []
    as_code = cli.call("cell", "set-type", code_cell["id"], "--revision", "2", "code")
    assert as_code["type"] == "code"
    assert as_code["revision"] == 3
    cli.call("cell", "run", code_cell["id"], "--revision", "3", "--request-id", "run-code-2")

    # Save and verify skips markdown cells cleanly.
    cli.call("save", "--revision", str(cli.status()["revision"]))
    report = cli.call("verify", str(cli.notebook), "--python", sys.executable, attach=False)
    assert report["passed"] is True
    assert [c["cell"] for c in report["cells"]] == [code_cell["id"]]

    # Export .tb -> .ipynb, check noclobber & --force, then re-import -> .tb.
    ipynb_path = cli.root / "exported.ipynb"
    exported = cli.call("export", str(cli.notebook), "-o", str(ipynb_path), attach=False)
    assert exported["cells"] == 2
    assert Path(exported["path"]) == ipynb_path
    # Noclobber refuses overwrite without --force.
    cli.call("export", str(cli.notebook), "-o", str(ipynb_path), code=4, attach=False)
    cli.call("export", str(cli.notebook), "-o", str(ipynb_path), "--force", attach=False)

    doc = json.loads(ipynb_path.read_text(encoding="utf-8"))
    assert doc["nbformat"] == 4
    assert doc["nbformat_minor"] == 5
    assert doc["cells"][0]["cell_type"] == "markdown"
    assert doc["cells"][0]["source"] == ["# Heading\n", "\n", "Body"]
    assert doc["cells"][1]["cell_type"] == "code"
    assert doc["cells"][1]["outputs"][0]["data"]["text/plain"] == ["42"]

    reimported_tb = cli.root / "reimported.tb"
    imported = cli.call("import", str(ipynb_path), "-o", str(reimported_tb), attach=False)
    assert imported["cells"] == 2
    cli.call("import", str(ipynb_path), "-o", str(reimported_tb), code=4, attach=False)

    reopened = cli.call("session", "start", str(reimported_tb), "--python", sys.executable, attach=False)
    assert len(reopened["cells"]) == 2
    assert reopened["cells"][0]["type"] == "markdown"
    assert reopened["cells"][0]["source"] == "# Heading\n\nBody"
    assert reopened["cells"][1]["type"] == "code"
    assert reopened["cells"][1]["outputs"][0]["text"] == "42"
    cli.call("--notebook", str(reimported_tb), "session", "stop", "--force", attach=False)


def test_converting_cell_to_markdown_blocks_current_resolve_and_output_leak(cli: App) -> None:
    cli.start()
    c1 = cli.call("cell", "add", "--stdin", source="123")
    # Hold the worker busy so c1's run stays queued while we convert c1 to markdown.
    gate = cli.root / "md-gate"
    cli.call(
        "cell", "add", "--stdin", "--run", "--request-id", "md-block", "--detach",
        source="""from pathlib import Path
import time
Path("md-blocked").touch()
deadline = time.monotonic() + 10
while not Path("md-gate").exists() and time.monotonic() < deadline:
    time.sleep(0.025)""",
    )
    cli.wait_for(lambda: (cli.root / "md-blocked").is_file())
    queued = cli.call(
        "cell", "run", c1["id"], "--revision", "1", "--request-id", "queued-before-md", "--detach",
    )
    converted = cli.call("cell", "set-type", c1["id"], "--revision", "1", "markdown")
    assert converted["revision"] == 2
    gate.touch()

    pause = cli.wait_for(lambda: cli.call("queue")["pause"])
    assert pause["reason"] == "source_changed"
    assert pause["run"] == queued["id"]
    # Resolving with `current` must refuse to execute Markdown as Python.
    rejected = cli.call(
        "run", "resolve", pause["id"], "current", "--revision", "2", code=2,
    )
    assert rejected["code"] == "invalid"
    # Old protocol callers cannot bypass the saved-cell rule.
    cli.call("run", "resolve", pause["id"], "submitted", code=2)
    cli.call("run", "resolve", pause["id"], "cancel")
    canceled = cli.call("run", "wait", queued["id"], code=1)["run"]
    assert canceled["outcome"] == "canceled"
    assert not canceled["started"]
    cell_after = cli.call("cell", "get", c1["id"])
    assert cell_after["type"] == "markdown"
    assert cell_after["outputs"] == []
    assert "exec_count" not in cell_after
    assert "exec_ms" not in cell_after


def test_restart_kernel_resolves_relative_python_against_caller_cwd(cli: App) -> None:
    cli.start()
    caller_dir = cli.root / "caller-subdir"
    caller_dir.mkdir()
    rel_py = caller_dir / "rel-python"
    rel_py.symlink_to(sys.executable)
    completed = subprocess.run(
        [str(BINARY), "--notebook", str(cli.notebook), "session", "restart", "--python", "./rel-python"],
        cwd=caller_dir,
        env=cli.env,
        text=True,
        capture_output=True,
        timeout=12,
    )
    assert completed.returncode == 0, completed.stdout + completed.stderr
    assert result_text(cli.call("eval", "--stdin", "--request-id", "rel-ok", source="6 * 7")["run"]) == "42"


def test_direct_ipynb_clean_save_multi_export_and_structure_ops(cli: App) -> None:
    ipynb = cli.root / "live.ipynb"
    cli.call("session", "start", str(ipynb), "--python", sys.executable, attach=False)

    def nb(*args: str, source: str | None = None) -> Any:
        return cli.call("--notebook", str(ipynb), *args, source=source, attach=False)

    # Add code, sql, and markdown cells; split/merge/collapse/sql-meta/undo/redo
    c1 = nb("cell", "add", "--stdin", source="a = 10\nb = a + 5\nb")
    lower = nb("cell", "split", c1["id"], "--offset", "6", "--revision", "1")
    assert lower["source"] == "b = a + 5\nb"
    merged = nb("cell", "merge", c1["id"], "--revision", "2")
    assert merged["source"] == "a = 10\nb = a + 5\nb"

    # Undo merge -> 2 cells, Redo merge -> 1 cell
    assert len(nb("cell", "undo")["cells"]) == 2
    assert len(nb("cell", "redo")["cells"]) == 1

    # Collapse flags & SQL metadata
    collapsed = nb("cell", "collapse", c1["id"], "--collapsed", "true", "--output-collapsed", "true")
    assert collapsed["collapsed"] is True and collapsed["output_collapsed"] is True
    sql = nb("cell", "add", "--stdin", "--type", "sql", source="SELECT 1")
    sql = nb("cell", "sql-meta", sql["id"], "--connection", "local", "--into", "df_sql")
    assert sql["sql_connection"] == "local" and sql["sql_into"] == "df_sql"
    nb("cell", "delete", sql["id"], "--revision", str(sql["revision"]))

    # Run via restart --run-all and check vars command
    runs = nb("session", "restart", "--run-all")["runs"]
    assert len(runs) == 1
    assert result_text(runs[0]) == "15"
    assert isinstance(nb("vars"), list)

    # Clean save writes stripped .ipynb while keeping live outputs intact
    rev = nb("session", "status")["revision"]
    nb("save", "--revision", str(rev), "--clean")
    disk = json.loads(ipynb.read_text(encoding="utf-8"))
    assert disk["nbformat"] == 4
    assert disk["cells"][0]["outputs"] == []
    assert disk["cells"][0]["execution_count"] is None
    live_cell = nb("cell", "get", c1["id"])
    assert len(live_cell["outputs"]) == 1
    assert live_cell["exec_count"] == 1

    # Full save persists outputs directly in .ipynb
    nb("save", "--revision", str(rev))
    disk_full = json.loads(ipynb.read_text(encoding="utf-8"))
    assert disk_full["cells"][0]["execution_count"] == 1
    assert len(disk_full["cells"][0]["outputs"]) == 1
    saved_meta = disk_full["cells"][0]["metadata"]["turbobook"]
    assert saved_meta["source_revision"] == saved_meta["result_revision"] == runs[0]["revision"]

    # Multi-format export (.py, .md, .html, .ipynb) directly from .ipynb
    for fmt, needle in [
        ("py", "# %%"),
        ("md", "```python"),
        ("html", "border-radius: 0;"),
        ("ipynb", '"nbformat": 4'),
    ]:
        out_path = cli.root / f"out.{fmt}"
        report = cli.call("export", str(ipynb), "--format", fmt, "-o", str(out_path), attach=False)
        assert report["format"] == fmt
        assert needle in out_path.read_text(encoding="utf-8")

    nb("session", "stop")
    cli.call("session", "start", str(ipynb), "--python", sys.executable, attach=False)
    archived = nb("run", "history", runs[0]["id"])
    assert archived["source"] == merged["source"]
    assert archived["revision"] == runs[0]["revision"]
