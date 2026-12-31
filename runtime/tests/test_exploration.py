"""Verify the selective data transfer and experiment process."""

import base64
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import time
from collections.abc import Iterator
from typing import Any

import pytest

from runtime.tests.worker_source import RUNTIME, WORKER_SOURCE


SOURCES = [
    WORKER_SOURCE,
    (RUNTIME / "exploration_state.py").read_text(),
    (RUNTIME / "exploration.py").read_text(),
]


class Notebook:
    """Send commands to the specification's embedded Python worker."""

    def __init__(self, connection: socket.socket, pid: int) -> None:
        self.connection = connection
        self.reader = connection.makefile("rb")
        self.pid = pid

    def request(self, command: str, **fields: Any) -> None:
        self.connection.sendall(json.dumps({"command": command, **fields}).encode() + b"\n")

    def read(self) -> dict[str, Any]:
        frame = self.reader.readline()
        assert frame, "the worker disconnected"
        return json.loads(frame)

    def explore(self, op: str, **fields: Any) -> dict[str, Any]:
        self.request("exploration_request", request_id=op, action={"op": op, **fields})
        event = self.read()
        assert event["event"] == "exploration", event
        assert event["request_id"] == op, event
        assert "error" not in event, event
        return event["result"]

    def run(
        self, run: str, source: str, *, exploration: str | None = None, names: list[str] | None = None
    ) -> tuple[list[dict[str, Any]], str]:
        if exploration is None:
            self.request("execute", run=run, source=source)
        else:
            self.request(
                "execute_experiment", run=run, exploration=exploration, source=source, names=names or []
            )
        outputs = []
        while True:
            event = self.read()
            assert event["run"] == run
            if event["event"] == "finished":
                return outputs, event["outcome"]
            assert event["event"] == "output", event
            outputs.append(event["output"])

    def close(self) -> None:
        self.reader.close()
        self.connection.close()


@pytest.fixture
def notebook(tmp_path: Path, request: pytest.FixtureRequest) -> Iterator[Notebook]:
    connection, endpoint = socket.socketpair()
    connection.settimeout(20)
    mode = getattr(request, "param", "")
    worker, codec, runner = SOURCES
    with subprocess.Popen(
        [sys.executable, "-u", "-c", worker, str(endpoint.fileno()), codec, runner, mode],
        cwd=tmp_path,
        env={**os.environ, "TB_TEST_CREDENTIAL": "keep-on-host"},
        pass_fds=(endpoint.fileno(),),
        stdin=subprocess.DEVNULL,
        start_new_session=True,
    ) as process:
        endpoint.close()
        client = Notebook(connection, process.pid)
        try:
            ready = client.read()
            assert ready["event"] == "ready", ready
            yield client
        finally:
            client.close()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                raise
            if os.environ.get("TB_TEST_DOCKER") == "1":
                _wait_for_cleanup(client.pid)


def test_find_checkpoint_without_changing_live_state(notebook: Notebook) -> None:
    pytest.importorskip("matplotlib")
    _, outcome = notebook.run(
        "setup",
        """
history = {
    "loss": [0.82, 0.61, 0.46, 0.36, 0.29, 0.23, 0.19, 0.16, 0.13, 0.11],
    "val_loss": [0.87, 0.69, 0.54, 0.43, 0.38, 0.34, 0.36, 0.41, 0.47, 0.58],
}
ApiToken = "must-not-copy"
unrelated = "not-selected"
""",
    )
    assert outcome == "succeeded"
    variables = notebook.explore("inspect_runtime")["variables"]
    assert {variable["name"] for variable in variables} == {"history", "unrelated"}
    assert all("preview" not in variable for variable in variables)
    history = next(value for value in variables if value["name"] == "history")
    assert history["size_bytes"] > 0 and history["size_kind"] == "shallow"
    assert history["operations"] == ["inspect_variable", "import_variables"]
    assert notebook.explore("create_exploration", id="plots") == {"id": "plots", "isolation": "process"}
    receipt = notebook.explore("import_variables", id="plots", names=["history", "ApiToken"])
    assert receipt["imported"] == ["history"]
    assert [item["name"] for item in receipt["skipped"]] == ["ApiToken"]
    outputs, outcome = notebook.run(
        "plot",
        """
import os
import matplotlib.pyplot as plt
assert os.getenv("TB_TEST_CREDENTIAL") is None
assert "unrelated" not in globals()
plt.plot(range(1, 11), history["loss"], label="Training")
plt.plot(range(1, 11), history["val_loss"], label="Validation")
plt.legend()
epoch = 1 + history["val_loss"].index(min(history["val_loss"]))
print(f"Keep epoch {epoch}.")
history["val_loss"].clear()
""",
        exploration="plots",
    )
    assert outcome == "succeeded", outputs
    assert any("Keep epoch 6." in output.get("text", "") for output in outputs)
    figure = next(output["data"]["image/png"] for output in outputs if "image/png" in output.get("data", {}))
    assert base64.b64decode(figure).startswith(b"\x89PNG\r\n\x1a\n")
    outputs, outcome = notebook.run("check", 'len(history["val_loss"]), "epoch" in globals()')
    assert outcome == "succeeded" and outputs[-1]["text"] == "(10, False)"
    outputs, outcome = notebook.run("persistent", "epoch", exploration="plots")
    assert outcome == "succeeded" and outputs[-1]["text"] == "6"
    notebook.explore("close_exploration", id="plots")
    _, outcome = notebook.run("closed", "42", exploration="plots")
    assert outcome == "failed"


def test_selective_table_array_and_tuple_transfer(notebook: Notebook) -> None:
    for dependency in ("numpy", "pandas", "polars", "pyarrow"):
        pytest.importorskip(dependency)
    _, outcome = notebook.run(
        "setup",
        """
import numpy as np
import pandas as pd
import polars as pl
sample = np.array([[1, 2], [3, 4]])
pandas_table = pd.DataFrame({"x": [1, 2], "label": ["a", "b"]})
polars_table = pl.DataFrame({"y": [10, 20]})
vector = (1, 2)
custom = np.array([object()], dtype=object)
keys = {"secret": "do not copy"}
""",
    )
    assert outcome == "succeeded"
    notebook.explore("create_exploration", id="data")
    receipt = notebook.explore(
        "import_variables", id="data",
        names=["sample", "pandas_table", "polars_table", "vector", "custom", "keys"],
    )
    assert receipt["imported"] == ["sample", "pandas_table", "polars_table", "vector"], receipt
    assert [item["name"] for item in receipt["skipped"]] == ["custom", "keys"]
    outputs, outcome = notebook.run(
        "use_inputs",
        'int(sample[1, 0]), int(pandas_table["x"].sum()), polars_table["y"].sum(), type(vector).__name__',
        exploration="data",
    )
    assert outcome == "succeeded"
    assert outputs[-1]["text"] == "(3, 3, 30, 'tuple')"


def test_one_shot_does_not_reuse_a_namespace(notebook: Notebook) -> None:
    _, outcome = notebook.run("setup", "x = 4")
    assert outcome == "succeeded"
    outputs, outcome = notebook.run("copy", "x += 2\nx", exploration="", names=["x"])
    assert outcome == "succeeded" and outputs[-1]["text"] == "6"
    outputs, outcome = notebook.run("empty", '"x" in globals()', exploration="")
    assert outcome == "succeeded" and outputs[-1]["text"] == "False"
    outputs, outcome = notebook.run("check", "x")
    assert outcome == "succeeded" and outputs[-1]["text"] == "4"


@pytest.mark.skipif(sys.platform != "darwin", reason="Only Mac kernels need the font index")
def test_local_font_index_is_private_and_survives_a_malicious_edit(notebook: Notebook) -> None:
    pytest.importorskip("matplotlib")
    check = """
import hashlib
import os
from pathlib import Path
import sys
folder = Path(os.environ["MPLCONFIGDIR"])
index, = folder.glob("fontlist-v*.json")
assert "matplotlib" not in sys.modules
assert os.environ["PATH"] != os.devnull
assert not (folder / "matplotlibrc").exists()
digest = hashlib.sha256(index.read_bytes()).hexdigest()
"""
    outputs, outcome = notebook.run("first", check + """
index.write_bytes(b"corrupt")
(folder / "matplotlibrc").write_text("axes.facecolor: red")
digest
""", exploration="")
    assert outcome == "succeeded"
    second, outcome = notebook.run("second", check + "digest", exploration="")
    assert outcome == "succeeded"
    assert outputs[-1]["text"] == second[-1]["text"]
    live, outcome = notebook.run("verify", 'import sys\n"matplotlib" in sys.modules')
    assert outcome == "succeeded" and live[-1]["text"] == "False"


def test_repeated_one_shot_cleanup_keeps_live_worker_available(notebook: Notebook) -> None:
    notebook.run("setup", "live_value = 42")
    for index in range(30):
        outputs, outcome = notebook.run(f"scratch-{index}", str(index), exploration="")
        assert outcome == "succeeded" and outputs[-1]["text"] == str(index)
    outputs, outcome = notebook.run("live", "live_value")
    assert outcome == "succeeded" and outputs[-1]["text"] == "42"


def test_inspection_does_not_call_user_representation(notebook: Notebook) -> None:
    notebook.run(
        "setup",
        """
calls = []
class Example:
    def __repr__(self):
        calls.append("repr")
        return "unexpected call"
item = Example()
""",
    )
    info = notebook.explore("inspect_variable", name="item")["variable"]
    assert info["type_name"] == "Example"
    assert info["transferable"] is False
    assert "preview" not in info
    notebook.explore("create_exploration", id="inspect-only")
    copied = notebook.explore("import_variables", id="inspect-only", names=["item"])
    assert copied["imported"] == []
    outputs, outcome = notebook.run("check", "len(calls)")
    assert outcome == "succeeded" and outputs[-1]["text"] == "0"


def test_interrupt_experiment_leaves_live_worker_available(notebook: Notebook) -> None:
    notebook.explore("create_exploration", id="independent")
    notebook.request(
        "execute_experiment", run="sleeping", exploration="independent", names=[],
        source='import time\nprint("running")\nwhile True: time.sleep(0.1)',
    )
    assert notebook.read()["event"] == "output"
    notebook.request("interrupt", run="sleeping")
    while True:
        event = notebook.read()
        if event["event"] == "finished":
            assert event["outcome"] == "interrupted"
            break
    outputs, outcome = notebook.run("live", "1 + 2")
    assert outcome == "succeeded" and outputs[-1]["text"] == "3"


@pytest.mark.skipif(os.environ.get("TB_TEST_DOCKER") != "1", reason="requires the local Docker image")
@pytest.mark.parametrize("notebook", ["--container"], indirect=True)
def test_main_sandbox_uses_no_host_mounts_or_network(notebook: Notebook, tmp_path: Path) -> None:
    path = tmp_path / "host-data"
    path.write_text("host only")
    outputs, outcome = notebook.run(
        "check",
        f"""
import os
from pathlib import Path
import socket
assert not Path({str(path)!r}).exists()
assert os.getenv("TB_TEST_CREDENTIAL") is None
assert os.geteuid() != 0
assert list(Path("/sys/class/net").iterdir()) == [Path("/sys/class/net/lo")]
try:
    Path("/forbidden").write_text("x")
except OSError:
    pass
else:
    raise AssertionError("root filesystem was writable")
Path("/tmp/work").write_text("container data")
numbers = [1, 2, 3]
sum(numbers)
""",
    )
    assert outcome == "succeeded", outputs
    assert outputs[-1]["text"] == "6"
    assert notebook.explore("create_exploration", id="in-sandbox", sandbox=True)["isolation"] == "sandbox_process"
    assert notebook.explore("import_variables", id="in-sandbox", names=["numbers"])["imported"] == ["numbers"]
    outputs, outcome = notebook.run("copy", "sum(numbers)", exploration="in-sandbox")
    assert outcome == "succeeded" and outputs[-1]["text"] == "6"


@pytest.mark.skipif(os.environ.get("TB_TEST_DOCKER") != "1", reason="requires the local Docker image")
def test_explore_sandbox_receives_data_without_host_mounts(notebook: Notebook, tmp_path: Path) -> None:
    notebook.run("setup", "values = (20, 22)")
    path = tmp_path / "host-secret"
    path.write_text("host only")
    notebook.explore("create_exploration", id="sandbox", sandbox=True)
    assert notebook.explore("import_variables", id="sandbox", names=["values"])["imported"] == ["values"]
    outputs, outcome = notebook.run(
        "sandboxed",
        f"from pathlib import Path\nassert not Path({str(path)!r}).exists()\nsum(values)",
        exploration="sandbox",
    )
    assert outcome == "succeeded", outputs
    assert outputs[-1]["text"] == "42"
    notebook.explore("close_exploration", id="sandbox")


def _sandbox_containers(pid: int) -> list[str]:
    return subprocess.check_output(
        ["docker", "ps", "--all", "--quiet", "--filter", f"label=org.fntune.turbobook.worker={pid}"],
        text=True,
    ).splitlines()


@pytest.mark.skipif(os.environ.get("TB_TEST_DOCKER") != "1", reason="requires the local Docker image")
@pytest.mark.parametrize("disconnect", [False, True], ids=["interrupt", "disconnect"])
def test_active_docker_experiment_is_removed(notebook: Notebook, disconnect: bool) -> None:
    notebook.explore("create_exploration", id="cleanup", sandbox=True)
    assert len(_sandbox_containers(notebook.pid)) == 1
    notebook.request(
        "execute_experiment", run="sleeping", exploration="cleanup", names=[],
        source='import time\nprint("running")\nwhile True: time.sleep(0.1)',
    )
    assert notebook.read()["event"] == "output"
    if disconnect:
        notebook.close()
    else:
        notebook.request("interrupt", run="sleeping")
        while True:
            event = notebook.read()
            if event["event"] == "finished":
                assert event["outcome"] == "interrupted"
                break
        notebook.explore("close_exploration", id="cleanup")
    _wait_for_cleanup(notebook.pid)


def _wait_for_cleanup(pid: int) -> None:
    # Docker may still list a container while it finishes automatic removal after worker exit.
    until = time.monotonic() + 5
    while containers := _sandbox_containers(pid):
        assert time.monotonic() < until, f"Test containers remained after shutdown: {containers}"
        time.sleep(0.05)


def test_named_exploration_survives_presend_validation_error(notebook: Notebook) -> None:
    notebook.run("setup", "x = 10")
    notebook.explore("create_exploration", id="durable")
    notebook.explore("import_variables", id="durable", names=["x"])

    # Passing `names` to a named exploration raises ValueError before send -> must NOT close peer.
    outputs, outcome = notebook.run("bad-args", "x + 1", exploration="durable", names=["x"])
    assert outcome == "failed"
    assert "Import variables before running a named exploration" in outputs[0]["text"]

    # The healthy named exploration remains open and keeps its imported state.
    outputs, outcome = notebook.run("still-alive", "x + 32", exploration="durable")
    assert outcome == "succeeded", outputs
    assert outputs[-1]["text"] == "42"
    notebook.explore("close_exploration", id="durable")


def test_container_endpoint_closed_when_forwarding_threads_exit() -> None:
    import io
    import threading

    ext: dict[str, Any] = {"__name__": "_tb_explore_unit"}
    exec(compile(SOURCES[1] + "\n" + SOURCES[2], "<explore>", "exec"), ext)

    a, endpoint = socket.socketpair()
    try:
        r_fd, w_fd = os.pipe()
        os.write(w_fd, b"hello")
        os.close(w_fd)
        stdout_pipe = os.fdopen(r_fd, "rb", buffering=0)
        stdin_sink = io.BytesIO()
        remaining = [2]
        lock = threading.Lock()
        t_out = threading.Thread(
            target=ext["_pipe_to_socket"], args=(stdout_pipe, endpoint, remaining, lock)
        )
        t_in = threading.Thread(
            target=ext["_socket_to_pipe"], args=(endpoint, stdin_sink, remaining, lock)
        )
        t_out.start()
        t_in.start()
        assert a.recv(16) == b"hello"
        a.sendall(b"world")
        a.close()
        t_out.join(timeout=3)
        t_in.join(timeout=3)
        assert not t_out.is_alive() and not t_in.is_alive()
        assert endpoint.fileno() == -1
    finally:
        a.close()
        if endpoint.fileno() != -1:
            endpoint.close()


def test_container_worker_drops_expired_inspections_without_forwarding_and_clamps_timeout() -> None:
    import threading
    from types import SimpleNamespace

    ext: dict[str, Any] = {"__name__": "_tb_explore_container_queue"}
    exec(
        compile(
            (RUNTIME / "exploration_state.py").read_text()
            + "\n"
            + (RUNTIME / "checkpoints.py").read_text()
            + "\n"
            + (RUNTIME / "exploration.py").read_text(),
            "<explore_container>",
            "exec",
        ),
        ext,
    )

    host_end, worker_end = socket.socketpair()
    peer_host_end, peer_container_end = socket.socketpair()
    host_end.settimeout(10.0)
    peer_container_end.settimeout(10.0)

    fake_proc = SimpleNamespace(pid=0, kill=lambda: None, wait=lambda: 0)
    fake_peer = ext["_Peer"](fake_proc, peer_host_end)
    ext["_container_peer"] = lambda _launch, *, experiment=False: fake_peer

    work_blocked = threading.Event()
    unblock_work = threading.Event()

    def _blocking_relay(message: dict[str, Any], _rpc: Any, **_kw: Any) -> dict[str, Any]:
        work_blocked.set()
        assert unblock_work.wait(timeout=5.0)
        return {"id": message.get("checkpoint_id", "c1"), "ok": True}

    ext["relay_checkpoint"] = _blocking_relay

    worker_thread = threading.Thread(
        target=ext["run_container_worker"],
        args=(worker_end, ("", "", "")),
        daemon=True,
    )
    worker_thread.start()

    host_reader = host_end.makefile("rb")
    peer_reader = peer_container_end.makefile("rb")
    try:
        def host_send(msg: dict[str, Any]) -> None:
            host_end.sendall((json.dumps(msg) + "\n").encode("utf-8"))

        def host_recv() -> dict[str, Any]:
            line = host_reader.readline()
            assert line, "container worker disconnected"
            return json.loads(line.decode("utf-8"))

        def peer_send(msg: dict[str, Any]) -> None:
            peer_container_end.sendall((json.dumps(msg) + "\n").encode("utf-8"))

        def peer_recv() -> dict[str, Any]:
            line = peer_reader.readline()
            assert line, "peer socket disconnected"
            return json.loads(line.decode("utf-8"))

        # Complete container ready handshake.
        peer_send({"event": "ready", "version": 1, "pid": 123, "python_version": "3.12.0", "rss_bytes": 1024})
        assert host_recv()["event"] == "ready"

        # Block work_loop inside relay_checkpoint.
        host_send({"command": "checkpoint_capture", "request_id": "cp-block", "checkpoint_id": "c1"})
        assert work_blocked.wait(timeout=5.0)

        # Zero-timeout inspection expires immediately while work_loop is blocked!
        host_send({"command": "inspect_vars", "request_id": "dq-v0", "timeout_ms": 0})
        assert host_recv() == {"event": "variables", "request_id": "dq-v0", "variables": []}

        # Queue inspect_vars, complete, and introspect_schema with timeout_ms=40 behind blocked checkpoint.
        host_send({"command": "inspect_vars", "request_id": "dq-v40", "timeout_ms": 40})
        host_send({"command": "complete", "request_id": "dq-c40", "code": "x.", "line": 0, "col": 2, "timeout_ms": 40})
        host_send({"command": "introspect_schema", "request_id": "dq-s40", "connection": {"type": "sqlite", "path": ":memory:"}, "timeout_ms": 40})

        # Hold checkpoint for 250ms so all 3 queued inspections expire before work_loop pops them.
        time.sleep(0.25)
        unblock_work.set()

        got: dict[str, dict[str, Any]] = {}
        while len(got) < 4:
            ev = host_recv()
            if ev.get("request_id") in ("cp-block", "dq-v40", "dq-c40", "dq-s40"):
                got[ev["request_id"]] = ev

        assert got["cp-block"]["event"] == "checkpoint" and got["cp-block"].get("error") is None
        assert got["dq-v40"] == {"event": "variables", "request_id": "dq-v40", "variables": []}
        assert got["dq-c40"] == {"event": "completions", "request_id": "dq-c40", "items": []}
        assert got["dq-s40"]["event"] == "schema" and got["dq-s40"]["request_id"] == "dq-s40"
        assert got["dq-s40"]["tables"] == [] and "timed out" in got["dq-s40"].get("error", "").lower()

        # Send a sentinel execute command and fresh non-expired inspections with large timeout_ms ->
        # peer MUST receive ZERO expired inspections, then the sentinel, then clamped fresh inspections!
        host_send({"command": "execute", "run": "after-exp", "source": "1"})
        host_send({"command": "inspect_vars", "request_id": "dq-vok", "timeout_ms": 60000})
        host_send({"command": "complete", "request_id": "dq-cok", "code": "x", "line": 0, "col": 1, "timeout_ms": 60000})
        host_send({"command": "introspect_schema", "request_id": "dq-sok", "connection": None, "timeout_ms": 60000})

        forwarded = [peer_recv() for _ in range(4)]
        assert forwarded[0]["command"] == "execute" and forwarded[0]["run"] == "after-exp"
        assert forwarded[1]["command"] == "inspect_vars" and forwarded[1]["request_id"] == "dq-vok"
        assert 0 < forwarded[1]["timeout_ms"] <= 8000
        assert forwarded[2]["command"] == "complete" and forwarded[2]["request_id"] == "dq-cok"
        assert 0 < forwarded[2]["timeout_ms"] <= 8000
        assert forwarded[3]["command"] == "introspect_schema" and forwarded[3]["request_id"] == "dq-sok"
        assert 0 < forwarded[3]["timeout_ms"] <= 10000
    finally:
        host_reader.close()
        peer_reader.close()
        host_end.close()
        peer_container_end.close()
        worker_thread.join(timeout=5.0)
        worker_end.close()
        peer_host_end.close()
