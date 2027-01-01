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


def test_container_worker_held_write_lock_and_blocked_input_enforces_original_deadline(
    tmp_path: Path,
) -> None:
    import sqlite3
    import threading

    db_path = tmp_path / "spy.sqlite"
    with sqlite3.connect(db_path) as con:
        con.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT)")
        con.commit()
    sqlite_conn = {"id": "spy-db", "type": "sqlite", "path": str(db_path)}

    ext: dict[str, Any] = {"__name__": "_tb_explore_repro_a"}
    exec(
        compile(
            (RUNTIME / "exploration_state.py").read_text()
            + "\n"
            + (RUNTIME / "checkpoints.py").read_text()
            + "\n"
            + (RUNTIME / "exploration.py").read_text(),
            "<explore_repro_a>",
            "exec",
        ),
        ext,
    )

    host_end, worker_end = socket.socketpair()
    peer_host_end, peer_worker_end = socket.socketpair()
    host_end.settimeout(15.0)

    proc = subprocess.Popen(
        [sys.executable, "-u", "-c", WORKER_SOURCE, str(peer_worker_end.fileno())],
        cwd=tmp_path,
        pass_fds=(peer_worker_end.fileno(),),
        stdin=subprocess.DEVNULL,
        start_new_session=True,
    )
    peer_worker_end.close()

    real_peer = ext["_Peer"](proc, peer_host_end)
    ext["_container_peer"] = lambda _launch, *, experiment=False: real_peer

    proxy_thread = threading.Thread(
        target=ext["run_container_worker"],
        args=(worker_end, ("", "", "")),
        daemon=True,
    )
    proxy_thread.start()

    host_reader = host_end.makefile("rb")
    try:
        def host_send(msg: dict[str, Any]) -> None:
            host_end.sendall((json.dumps(msg) + "\n").encode("utf-8"))

        def host_recv() -> dict[str, Any]:
            line = host_reader.readline()
            assert line, "container proxy disconnected"
            return json.loads(line.decode("utf-8"))

        def host_run(run: str, source: str) -> tuple[list[dict[str, Any]], str]:
            host_send({"command": "execute", "run": run, "source": source})
            outs: list[dict[str, Any]] = []
            while True:
                ev = host_recv()
                assert ev.get("run") == run, ev
                if ev["event"] == "finished":
                    return outs, ev["outcome"]
                assert ev["event"] == "output", ev
                outs.append(ev["output"])

        ready = host_recv()
        assert ready["event"] == "ready", ready

        outs, outcome = host_run(
            "setup-spy",
            (
                "repr_hits = 0\n"
                "dir_hits = 0\n"
                "class Spy:\n"
                "    def __repr__(self):\n"
                "        global repr_hits\n"
                "        repr_hits += 1\n"
                "        return f'spy-{repr_hits}'\n"
                "    def __dir__(self):\n"
                "        global dir_hits\n"
                "        dir_hits += 1\n"
                "        return ['alpha_attr']\n"
                "spy = Spy()\n"
            ),
        )
        assert outcome == "succeeded", outs

        # Block worker on input().
        host_send({"command": "execute", "run": "wait-input", "source": "answer = input('name: ')"})
        ev = host_recv()
        assert ev["event"] == "stdin_request" and ev["run"] == "wait-input"

        # Hold proxy write_lock for 320ms while submitting all 3 inspections with 600ms timeout.
        with real_peer.write_lock:
            t_submit = time.monotonic()
            host_send({"command": "inspect_vars", "request_id": "wl-v", "timeout_ms": 600})
            host_send({"command": "complete", "request_id": "wl-c", "code": "spy.", "line": 0, "col": 4, "timeout_ms": 600})
            host_send({"command": "introspect_schema", "request_id": "wl-s", "connection": sqlite_conn, "timeout_ms": 600})
            time.sleep(0.32)

        # Wait until ~100ms AFTER the original 600ms deadline (still well before buggy 920ms),
        # then release input().
        remaining_until_late = (t_submit + 0.72) - time.monotonic()
        if remaining_until_late > 0:
            time.sleep(remaining_until_late)
        host_send({"command": "stdin_reply", "run": "wait-input", "text": "Alice"})

        got: dict[str, dict[str, Any]] = {}
        finished = False
        while not finished or len(got) < 3:
            msg = host_recv()
            if msg["event"] == "finished" and msg.get("run") == "wait-input":
                assert msg["outcome"] == "succeeded"
                finished = True
            elif msg.get("request_id") in ("wl-v", "wl-c", "wl-s"):
                got[msg["request_id"]] = msg

        assert got["wl-v"] == {"event": "variables", "request_id": "wl-v", "variables": []}
        assert got["wl-c"] == {"event": "completions", "request_id": "wl-c", "items": []}
        assert got["wl-s"]["event"] == "schema" and got["wl-s"]["request_id"] == "wl-s"
        assert got["wl-s"]["tables"] == [] and "timed out" in got["wl-s"].get("error", "").lower()

        # Confirm ZERO __repr__ and ZERO __dir__ executions occurred after deadline!
        outs, outcome = host_run("check-counters", "(answer, repr_hits, dir_hits)")
        assert outcome == "succeeded", outs
        assert outs[0]["text"] == "('Alice', 0, 0)"

        # Confirm fresh non-expired inspections still succeed cleanly across all 3 types!
        host_send({"command": "inspect_vars", "request_id": "wl-v-ok", "timeout_ms": 5000})
        v_ok = host_recv()
        assert v_ok["event"] == "variables" and v_ok["request_id"] == "wl-v-ok"
        assert any(v["name"] == "spy" for v in v_ok["variables"])

        host_send({"command": "complete", "request_id": "wl-c-ok", "code": "spy.", "line": 0, "col": 4, "timeout_ms": 5000})
        c_ok = host_recv()
        assert c_ok["event"] == "completions" and c_ok["request_id"] == "wl-c-ok"
        assert any(item["label"] == "alpha_attr" for item in c_ok["items"])

        host_send({"command": "introspect_schema", "request_id": "wl-s-ok", "connection": sqlite_conn, "timeout_ms": 5000})
        s_ok = host_recv()
        assert s_ok["event"] == "schema" and s_ok["request_id"] == "wl-s-ok"
        assert [t["table"] for t in s_ok["tables"]] == ["items"]
    finally:
        host_reader.close()
        host_end.close()
        proxy_thread.join(timeout=5.0)
        worker_end.close()
        real_peer.close()


def test_container_worker_utf8_rewrite_and_oversized_rewritten_frame_expiry() -> None:
    import threading
    from types import SimpleNamespace

    ext: dict[str, Any] = {"__name__": "_tb_explore_repro_b"}
    exec(
        compile(
            (RUNTIME / "exploration_state.py").read_text()
            + "\n"
            + (RUNTIME / "checkpoints.py").read_text()
            + "\n"
            + (RUNTIME / "exploration.py").read_text(),
            "<explore_repro_b>",
            "exec",
        ),
        ext,
    )

    host_end, worker_end = socket.socketpair()
    peer_host_end, peer_container_end = socket.socketpair()
    host_end.settimeout(15.0)
    peer_container_end.settimeout(15.0)

    fake_proc = SimpleNamespace(pid=0, kill=lambda: None, wait=lambda: 0)
    fake_peer = ext["_Peer"](fake_proc, peer_host_end)
    ext["_container_peer"] = lambda _launch, *, experiment=False: fake_peer

    work_blocked = threading.Event()
    unblock_work = threading.Event()

    def _blocking_relay(message: dict[str, Any], _rpc: Any, **_kw: Any) -> dict[str, Any]:
        work_blocked.set()
        assert unblock_work.wait(timeout=5.0)
        return {"id": message.get("checkpoint_id", "c-utf8"), "ok": True}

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
            host_end.sendall(
                (json.dumps(msg, ensure_ascii=False, separators=(",", ":")) + "\n").encode("utf-8")
            )

        def host_recv() -> dict[str, Any]:
            line = host_reader.readline()
            assert line, "container worker disconnected"
            return json.loads(line.decode("utf-8"))

        def peer_send(msg: dict[str, Any]) -> None:
            peer_container_end.sendall((json.dumps(msg) + "\n").encode("utf-8"))

        def peer_recv_raw() -> bytes:
            line = peer_reader.readline()
            assert line, "peer socket disconnected"
            return line

        peer_send({"event": "ready", "version": 1, "pid": 456, "python_version": "3.12.0", "rss_bytes": 1024})
        assert host_recv()["event"] == "ready"

        # 1. Queue a 2.8 MB 4-byte UTF-8 completion while checkpoint forwarding is held 320ms:
        #    MUST preserve raw UTF-8 (ensure_ascii=False, < 3 MB instead of 8.4 MB ASCII expansion)
        #    and forward decremented timeout_ms (< 400ms) + deadline_offset_ms!
        host_send({"command": "checkpoint_capture", "request_id": "cp-utf8", "checkpoint_id": "c-utf8"})
        assert work_blocked.wait(timeout=5.0)

        big_utf8_code = "spy." + ("\U0001f600" * 700_000)
        host_send({
            "command": "complete",
            "request_id": "utf8-c",
            "code": big_utf8_code,
            "line": 0,
            "col": 4,
            "timeout_ms": 600,
        })
        time.sleep(0.32)
        unblock_work.set()

        cp_ev = host_recv()
        assert cp_ev["event"] == "checkpoint" and cp_ev["request_id"] == "cp-utf8"

        raw_forwarded = peer_recv_raw()
        assert len(raw_forwarded) < 3_000_000, f"Expected compact UTF-8 frame, got {len(raw_forwarded)} bytes"
        forwarded = json.loads(raw_forwarded.decode("utf-8"))
        assert forwarded["command"] == "complete" and forwarded["request_id"] == "utf8-c"
        assert forwarded["code"] == big_utf8_code
        assert 0 < forwarded["timeout_ms"] < 400, f"Expected decremented timeout_ms, got {forwarded['timeout_ms']}"
        assert isinstance(forwarded.get("deadline_offset_ms"), (int, float)) and forwarded["deadline_offset_ms"] > 0

        # 2. Frames that fit on ingress (<= MAX_FRAME_BYTES) but exceed MAX_FRAME_BYTES after
        #    rewriting with deadline_offset_ms MUST return expiry responses immediately and
        #    NEVER fall back to forwarding the original un-decremented raw frame!
        max_frame = ext["MAX_FRAME_BYTES"]

        vars_base = {"command": "inspect_vars", "request_id": "ovf-v", "pad": "", "timeout_ms": 600}
        vars_pad = max_frame - 4 - len((json.dumps(vars_base, separators=(",", ":")) + "\n").encode("utf-8"))
        vars_base["pad"] = "v" * vars_pad
        vars_raw = (json.dumps(vars_base, separators=(",", ":")) + "\n").encode("utf-8")
        assert len(vars_raw) == max_frame - 4

        comp_base = {"command": "complete", "request_id": "ovf-c", "code": "", "line": 0, "col": 1, "timeout_ms": 600}
        comp_pad = max_frame - 4 - len((json.dumps(comp_base, separators=(",", ":")) + "\n").encode("utf-8"))
        comp_base["code"] = "a" * comp_pad
        comp_raw = (json.dumps(comp_base, separators=(",", ":")) + "\n").encode("utf-8")
        assert len(comp_raw) == max_frame - 4

        schema_base = {"command": "introspect_schema", "request_id": "ovf-s", "connection": {"type": "sqlite", "path": ""}, "timeout_ms": 600}
        schema_pad = max_frame - 4 - len((json.dumps(schema_base, separators=(",", ":")) + "\n").encode("utf-8"))
        schema_base["connection"]["path"] = "p" * schema_pad
        schema_raw = (json.dumps(schema_base, separators=(",", ":")) + "\n").encode("utf-8")
        assert len(schema_raw) == max_frame - 4

        host_end.sendall(vars_raw)
        host_end.sendall(comp_raw)
        host_end.sendall(schema_raw)
        host_send({"command": "execute", "run": "after-ovf", "source": "1"})

        ev_v = host_recv()
        ev_c = host_recv()
        ev_s = host_recv()
        assert ev_v == {"event": "variables", "request_id": "ovf-v", "variables": []}
        assert ev_c == {"event": "completions", "request_id": "ovf-c", "items": []}
        assert ev_s["event"] == "schema" and ev_s["request_id"] == "ovf-s"
        assert ev_s["tables"] == [] and "timed out" in ev_s.get("error", "").lower()

        # Very next frame received by peer MUST be the sentinel execute (neither oversized frame forwarded!).
        sentinel = json.loads(peer_recv_raw().decode("utf-8"))
        assert sentinel == {"command": "execute", "run": "after-ovf", "source": "1"}
    finally:
        host_reader.close()
        peer_reader.close()
        host_end.close()
        peer_container_end.close()
        worker_thread.join(timeout=5.0)
        worker_end.close()
        peer_host_end.close()


def test_container_worker_host_anchored_deadline_offset_384k_stdin_reply_cpu_work(
    tmp_path: Path,
) -> None:
    import sqlite3
    import threading
    from worker_source import WORKER_SOURCE

    db_path = tmp_path / "astra_proxy.sqlite"
    with sqlite3.connect(db_path) as con:
        con.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT)")
        con.commit()
    sqlite_conn = {"id": "proxy-spy-db", "type": "sqlite", "path": str(db_path)}

    ext: dict[str, Any] = {"__name__": "_tb_explore_host_offset"}
    exec(
        compile(
            (RUNTIME / "exploration_state.py").read_text()
            + "\n"
            + (RUNTIME / "checkpoints.py").read_text()
            + "\n"
            + (RUNTIME / "exploration.py").read_text(),
            "<explore_host_offset>",
            "exec",
        ),
        ext,
    )

    host_end, worker_end = socket.socketpair()
    peer_host_end, peer_worker_end = socket.socketpair()
    for s in (host_end, peer_host_end):
        s.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 16384)
    for s in (worker_end, peer_worker_end):
        s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 16384)
    host_end.settimeout(15.0)

    proc = subprocess.Popen(
        [sys.executable, "-u", "-c", WORKER_SOURCE, str(peer_worker_end.fileno())],
        cwd=tmp_path,
        pass_fds=(peer_worker_end.fileno(),),
        stdin=subprocess.DEVNULL,
        start_new_session=True,
    )
    peer_worker_end.close()

    real_peer = ext["_Peer"](proc, peer_host_end)
    ext["_container_peer"] = lambda _launch, *, experiment=False: real_peer

    proxy_thread = threading.Thread(
        target=ext["run_container_worker"],
        args=(worker_end, ("", "", "")),
        daemon=True,
    )
    proxy_thread.start()

    host_reader = host_end.makefile("rb")
    try:
        def encode(msg: dict[str, Any]) -> bytes:
            return (json.dumps(msg, separators=(",", ":")) + "\n").encode("utf-8")

        def host_send(msg: dict[str, Any]) -> None:
            host_end.sendall(encode(msg))

        def host_recv() -> dict[str, Any]:
            line = host_reader.readline()
            assert line, "container proxy disconnected"
            return json.loads(line.decode("utf-8"))

        def host_run(run: str, source: str) -> tuple[list[dict[str, Any]], str]:
            host_send({"command": "execute", "run": run, "source": source})
            outs: list[dict[str, Any]] = []
            while True:
                ev = host_recv()
                assert ev.get("run") == run, ev
                if ev["event"] == "finished":
                    return outs, ev["outcome"]
                assert ev["event"] == "output", ev
                outs.append(ev["output"])

        ready = host_recv()
        assert ready["event"] == "ready", ready
        host_ready_at = time.monotonic()

        outs, outcome = host_run(
            "setup-spy",
            (
                "import sqlite3, time\n"
                "repr_hits = 0\n"
                "dir_hits = 0\n"
                "sql_hits = 0\n"
                "_orig_connect = sqlite3.connect\n"
                "def _counted_connect(*a, **kw):\n"
                "    global sql_hits\n"
                "    sql_hits += 1\n"
                "    return _orig_connect(*a, **kw)\n"
                "sqlite3.connect = _counted_connect\n"
                "class Spy:\n"
                "    def __repr__(self):\n"
                "        global repr_hits\n"
                "        repr_hits += 1\n"
                "        return f'spy-{repr_hits}'\n"
                "    def __dir__(self):\n"
                "        global dir_hits\n"
                "        dir_hits += 1\n"
                "        return ['alpha_attr']\n"
                "spy = Spy()\n"
            ),
        )
        assert outcome == "succeeded", outs

        big_reply = "A" * (384 * 1024)

        # Round 1: Block on input(), then run ~320ms CPU sum(range(...)); immediately push
        # 384 KiB stdin_reply + 3 inspections (timeout_ms=120 + host-anchored deadline_offset_ms)
        # through the 16 KiB send buffer.
        host_send(
            {
                "command": "execute",
                "run": "r-cpu",
                "source": (
                    "answer = input('prompt: ')\n"
                    "_end = time.monotonic() + 0.32\n"
                    "_acc = 0\n"
                    "while time.monotonic() < _end:\n"
                    "    _acc += sum(range(2_000_000))\n"
                ),
            }
        )
        ev = host_recv()
        assert ev["event"] == "stdin_request" and ev["run"] == "r-cpu"

        dl1 = time.monotonic() + 0.12
        off1 = round((dl1 - host_ready_at) * 1000.0, 3)
        batch1 = (
            encode({"command": "stdin_reply", "run": "r-cpu", "text": big_reply})
            + encode({"command": "inspect_vars", "request_id": "p1-v", "timeout_ms": 120, "deadline_offset_ms": off1})
            + encode({"command": "complete", "request_id": "p1-c", "code": "spy.", "line": 0, "col": 4, "timeout_ms": 120, "deadline_offset_ms": off1})
            + encode({"command": "introspect_schema", "request_id": "p1-s", "connection": sqlite_conn, "timeout_ms": 120, "deadline_offset_ms": off1})
        )
        host_end.sendall(batch1)

        got1: dict[str, dict[str, Any]] = {}
        fin1 = False
        while not fin1 or len(got1) < 3:
            msg = host_recv()
            if msg["event"] == "finished" and msg.get("run") == "r-cpu":
                assert msg["outcome"] == "succeeded"
                fin1 = True
            elif msg.get("request_id") in ("p1-v", "p1-c", "p1-s"):
                got1[msg["request_id"]] = msg

        assert got1["p1-v"] == {"event": "variables", "request_id": "p1-v", "variables": []}
        assert got1["p1-c"] == {"event": "completions", "request_id": "p1-c", "items": []}
        assert got1["p1-s"]["event"] == "schema" and got1["p1-s"]["tables"] == []
        assert "timed out" in got1["p1-s"].get("error", "").lower()

        outs, outcome = host_run("chk-1", "(len(answer), repr_hits, dir_hits, sql_hits)")
        assert outcome == "succeeded" and outs[0]["text"] == f"({384 * 1024}, 0, 0, 0)"

        # Round 2: Delayed 384 KiB stdin_reply delivery (~170ms across 16 KiB buffer) followed
        # by short CPU sum(range(100_000)): if exploration.py ignored incoming deadline_offset_ms
        # and minted a fresh 120ms deadline at proxy receipt, all 3 inspections would execute!
        host_send(
            {
                "command": "execute",
                "run": "r-stall",
                "source": "answer2 = input('prompt2: ')\n_acc2 = sum(range(100_000))\n",
            }
        )
        ev2 = host_recv()
        assert ev2["event"] == "stdin_request" and ev2["run"] == "r-stall"

        dl2 = time.monotonic() + 0.12
        off2 = round((dl2 - host_ready_at) * 1000.0, 3)
        reply_bytes = encode({"command": "stdin_reply", "run": "r-stall", "text": big_reply})
        chunk_sz = 16384
        for i in range(0, len(reply_bytes), chunk_sz):
            host_end.sendall(reply_bytes[i : i + chunk_sz])
            if i == 0:
                time.sleep(0.17)
        host_end.sendall(
            encode({"command": "inspect_vars", "request_id": "p2-v", "timeout_ms": 120, "deadline_offset_ms": off2})
            + encode({"command": "complete", "request_id": "p2-c", "code": "spy.", "line": 0, "col": 4, "timeout_ms": 120, "deadline_offset_ms": off2})
            + encode({"command": "introspect_schema", "request_id": "p2-s", "connection": sqlite_conn, "timeout_ms": 120, "deadline_offset_ms": off2})
        )

        got2: dict[str, dict[str, Any]] = {}
        fin2 = False
        while not fin2 or len(got2) < 3:
            msg = host_recv()
            if msg["event"] == "finished" and msg.get("run") == "r-stall":
                assert msg["outcome"] == "succeeded"
                fin2 = True
            elif msg.get("request_id") in ("p2-v", "p2-c", "p2-s"):
                got2[msg["request_id"]] = msg

        assert got2["p2-v"] == {"event": "variables", "request_id": "p2-v", "variables": []}
        assert got2["p2-c"] == {"event": "completions", "request_id": "p2-c", "items": []}
        assert got2["p2-s"]["event"] == "schema" and got2["p2-s"]["tables"] == []
        assert "timed out" in got2["p2-s"].get("error", "").lower()

        outs, outcome = host_run("chk-2", "(len(answer2), repr_hits, dir_hits, sql_hits)")
        assert outcome == "succeeded" and outs[0]["text"] == f"({384 * 1024}, 0, 0, 0)"

        # Verify fresh non-expired inspections still execute and trigger all 3 spies.
        ok_off = round((time.monotonic() + 5.0 - host_ready_at) * 1000.0, 3)
        host_send({"command": "inspect_vars", "request_id": "p-ok-v", "timeout_ms": 5000, "deadline_offset_ms": ok_off})
        assert any(v["name"] == "spy" for v in host_recv()["variables"])
        host_send({"command": "complete", "request_id": "p-ok-c", "code": "spy.", "line": 0, "col": 4, "timeout_ms": 5000, "deadline_offset_ms": ok_off})
        assert any(i["label"] == "alpha_attr" for i in host_recv()["items"])
        host_send({"command": "introspect_schema", "request_id": "p-ok-s", "connection": sqlite_conn, "timeout_ms": 5000, "deadline_offset_ms": ok_off})
        assert [t["table"] for t in host_recv()["tables"]] == ["items"]

        outs, outcome = host_run("chk-3", "(repr_hits >= 1, dir_hits >= 1, sql_hits >= 1)")
        assert outcome == "succeeded" and outs[0]["text"] == "(True, True, True)"
    finally:
        host_reader.close()
        host_end.close()
        proxy_thread.join(timeout=5.0)
        worker_end.close()
        real_peer.close()


def test_container_worker_honors_and_preserves_host_deadline_offset_ms() -> None:
    import threading
    from types import SimpleNamespace

    ext: dict[str, Any] = {"__name__": "_tb_explore_preserve_off"}
    exec(
        compile(
            (RUNTIME / "exploration_state.py").read_text()
            + "\n"
            + (RUNTIME / "checkpoints.py").read_text()
            + "\n"
            + (RUNTIME / "exploration.py").read_text(),
            "<explore_preserve_off>",
            "exec",
        ),
        ext,
    )

    # Unit check invalid / non-finite deadline_offset_ms values do not crash or falsely expire.
    insp_dl = ext["_inspection_deadline"]
    t0 = time.monotonic() - 1.0
    for bad in (True, False, None, "10", float("nan"), float("inf"), float("-inf"), 10**400):
        dl = insp_dl({"timeout_ms": 500, "deadline_offset_ms": bad}, 8.0, t0)
        assert dl > time.monotonic() + 0.35
    for expired in (0, -1, -250.5):
        dl = insp_dl({"timeout_ms": 5000, "deadline_offset_ms": expired}, 8.0, t0)
        assert dl <= time.monotonic()

    host_end, worker_end = socket.socketpair()
    peer_host_end, peer_container_end = socket.socketpair()
    host_end.settimeout(15.0)
    peer_container_end.settimeout(15.0)

    fake_proc = SimpleNamespace(pid=0, kill=lambda: None, wait=lambda: 0)
    fake_peer = ext["_Peer"](fake_proc, peer_host_end)
    ext["_container_peer"] = lambda _launch, *, experiment=False: fake_peer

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
            host_end.sendall((json.dumps(msg, separators=(",", ":")) + "\n").encode("utf-8"))

        def host_recv() -> dict[str, Any]:
            line = host_reader.readline()
            assert line
            return json.loads(line.decode("utf-8"))

        peer_container_end.sendall(
            (json.dumps({"event": "ready", "version": 1, "pid": 789, "python_version": "3.12.0", "rss_bytes": 1024}) + "\n").encode("utf-8")
        )
        assert host_recv()["event"] == "ready"
        host_ready_at = time.monotonic()
        time.sleep(0.08)

        # 1. Zero, negative, and already-elapsed host deadline_offset_ms expire immediately
        #    at proxy receipt without ever reaching peer.
        for suffix, off in (("zero", 0), ("neg", -15), ("past", 10)):
            host_send({"command": "inspect_vars", "request_id": f"ex-v-{suffix}", "timeout_ms": 5000, "deadline_offset_ms": off})
            assert host_recv() == {"event": "variables", "request_id": f"ex-v-{suffix}", "variables": []}
            host_send({"command": "complete", "request_id": f"ex-c-{suffix}", "code": "x", "line": 0, "col": 1, "timeout_ms": 5000, "deadline_offset_ms": off})
            assert host_recv() == {"event": "completions", "request_id": f"ex-c-{suffix}", "items": []}
            host_send({"command": "introspect_schema", "request_id": f"ex-s-{suffix}", "connection": None, "timeout_ms": 5000, "deadline_offset_ms": off})
            sev = host_recv()
            assert sev["event"] == "schema" and sev["request_id"] == f"ex-s-{suffix}" and sev["tables"] == []

        # 2. Earlier incoming host deadline_offset_ms (< local timeout_ms) is preserved across
        #    write_lock contention in BOTH forwarded timeout_ms AND forwarded deadline_offset_ms!
        with fake_peer.write_lock:
            target_off = round((time.monotonic() + 0.35 - host_ready_at) * 1000.0, 3)
            host_send(
                {
                    "command": "inspect_vars",
                    "request_id": "keep-earlier",
                    "timeout_ms": 5000,
                    "deadline_offset_ms": target_off,
                }
            )
            time.sleep(0.15)

        forwarded = json.loads(peer_reader.readline().decode("utf-8"))
        assert forwarded["command"] == "inspect_vars" and forwarded["request_id"] == "keep-earlier"
        assert forwarded["deadline_offset_ms"] == pytest.approx(target_off, abs=15.0)
        assert 0 < forwarded["timeout_ms"] < 260, f"Expected remaining budget ~200ms, got {forwarded['timeout_ms']}"
    finally:
        host_reader.close()
        peer_reader.close()
        host_end.close()
        peer_container_end.close()
        worker_thread.join(timeout=5.0)
        worker_end.close()
        peer_host_end.close()


def test_container_worker_rechecks_clock_after_select_before_send_for_checkpoint_restore(
    tmp_path: Path,
) -> None:
    import select as _real_select
    import threading
    from types import SimpleNamespace

    ext: dict[str, Any] = {"__name__": "_tb_explore_post_select_clock"}
    exec(
        compile(
            (RUNTIME / "exploration_state.py").read_text()
            + "\n"
            + (RUNTIME / "checkpoints.py").read_text()
            + "\n"
            + (RUNTIME / "exploration.py").read_text(),
            "<explore_post_select_clock>",
            "exec",
        ),
        ext,
    )

    # Create a real on-disk checkpoint so relay_checkpoint uploads manifest then issues checkpoint_restore.
    cp_root = str(tmp_path / "cp-store")
    capture_req = {
        "command": "checkpoint_capture",
        "request_id": "cap-1",
        "checkpoint_id": "snap-1",
        "root": cp_root,
        "names": ["x"],
        "budget_bytes": 1024 * 1024,
    }
    captured = ext["checkpoint_command"]({"x": 42}, capture_req, "local")
    assert captured["checkpoint_id"] == "snap-1"

    host_end, worker_end = socket.socketpair()
    peer_host_end, peer_container_end = socket.socketpair()
    host_end.settimeout(15.0)
    peer_container_end.settimeout(15.0)

    clock = {"t": 1000.0}
    arm_restore_expiry = {"armed": False, "deadline": 0.0}
    select_timeouts_seen: list[float] = []

    class _FakeTime:
        def monotonic(self) -> float:
            return clock["t"]

        def __getattr__(self, name: str) -> Any:
            return getattr(time, name)

    class _FakeSelect:
        def select(
            self,
            rlist: list[Any],
            wlist: list[Any],
            xlist: list[Any],
            timeout: float | None = None,
        ) -> tuple[list[Any], list[Any], list[Any]]:
            if wlist and peer_host_end in wlist and arm_restore_expiry["armed"] and timeout is not None:
                select_timeouts_seen.append(timeout)
                # Advance fake clock by 3 ms from (deadline - 2 ms) -> 1 ms AFTER deadline,
                # while still reporting the socket writable!
                clock["t"] = arm_restore_expiry["deadline"] + 0.001
                arm_restore_expiry["armed"] = False
                return ([], list(wlist), [])
            return _real_select.select(rlist, wlist, xlist, timeout)

    ext["time"] = _FakeTime()
    ext["select"] = _FakeSelect()
    ext["EXPERIMENT_TIMEOUT"] = 1.0

    fake_proc = SimpleNamespace(pid=0, kill=lambda: None, wait=lambda: 0)
    fake_peer = ext["_Peer"](fake_proc, peer_host_end)
    orig_send = fake_peer.send
    sandbox_commands: list[str] = []

    def _tracked_peer_send(message: dict[str, Any], *, deadline: float | None = None) -> None:
        if message.get("command") == "checkpoint_restore" and deadline is not None:
            # 2 ms remaining before select() readiness wait!
            clock["t"] = deadline - 0.002
            arm_restore_expiry["deadline"] = deadline
            arm_restore_expiry["armed"] = True
        return orig_send(message, deadline=deadline)

    fake_peer.send = _tracked_peer_send  # type: ignore[method-assign]
    ext["_container_peer"] = lambda _launch, *, experiment=False: fake_peer

    worker_thread = threading.Thread(
        target=ext["run_container_worker"],
        args=(worker_end, ("", "", "")),
        daemon=True,
    )
    worker_thread.start()

    host_reader = host_end.makefile("rb")
    peer_reader = peer_container_end.makefile("rb")

    def _sandbox_responder() -> None:
        try:
            while line := peer_reader.readline():
                msg = json.loads(line.decode("utf-8"))
                cmd = msg.get("command", "")
                sandbox_commands.append(cmd)
                if cmd == "checkpoint_write":
                    peer_container_end.sendall(
                        (
                            json.dumps(
                                {
                                    "event": "checkpoint",
                                    "request_id": msg["request_id"],
                                    "result": {"ok": True},
                                }
                            )
                            + "\n"
                        ).encode("utf-8")
                    )
        except OSError:
            pass

    sandbox_thr = threading.Thread(target=_sandbox_responder, daemon=True)
    sandbox_thr.start()
    try:
        peer_container_end.sendall(
            (
                json.dumps(
                    {
                        "event": "ready",
                        "version": 1,
                        "pid": 999,
                        "python_version": "3.12.0",
                        "rss_bytes": 1024,
                    }
                )
                + "\n"
            ).encode("utf-8")
        )
        assert json.loads(host_reader.readline().decode("utf-8"))["event"] == "ready"

        restore_req = {
            "command": "checkpoint_restore",
            "request_id": "cp-restore-1",
            "checkpoint_id": "snap-1",
            "root": cp_root,
            "manifest_sha256": captured["manifest_sha256"],
        }
        host_end.sendall((json.dumps(restore_req, separators=(",", ":")) + "\n").encode("utf-8"))

        reply = json.loads(host_reader.readline().decode("utf-8"))
        assert reply["event"] == "checkpoint" and reply["request_id"] == "cp-restore-1"
        assert reply["result"] is None
        assert "timed out" in str(reply.get("error", "")).lower()
        assert select_timeouts_seen == [pytest.approx(0.002)]
        assert "checkpoint_restore" not in sandbox_commands
        assert fake_peer._broken is False
    finally:
        host_reader.close()
        host_end.close()
        worker_thread.join(timeout=5.0)
        worker_end.close()
        peer_host_end.close()
        peer_reader.close()
        peer_container_end.close()
        sandbox_thr.join(timeout=5.0)

    # Verify partial-frame shutdown is preserved when clock expires during a subsequent select().
    class _PartialSock:
        def __init__(self) -> None:
            self.send_calls: list[int] = []
            self.shutdowns: list[int] = []

        def setblocking(self, _flag: bool) -> None:
            pass

        def send(self, data: memoryview) -> int:
            self.send_calls.append(len(data))
            if len(self.send_calls) == 1:
                clock["t"] = 2000.008  # 2 ms before 2000.010 deadline
                return 4096
            raise AssertionError("second send() MUST NOT run after select() crosses deadline")

        def shutdown(self, how: int) -> None:
            self.shutdowns.append(how)

    psock = _PartialSock()
    ppeer = ext["_Peer"](fake_proc, psock)
    clock["t"] = 2000.000
    sel_count = 0

    class _PartialSelect:
        def select(
            self,
            rlist: list[Any],
            wlist: list[Any],
            xlist: list[Any],
            timeout: float | None = None,
        ) -> tuple[list[Any], list[Any], list[Any]]:
            nonlocal sel_count
            del rlist, xlist, timeout
            sel_count += 1
            if sel_count == 1:
                clock["t"] = 2000.005
            else:
                clock["t"] = 2000.011  # 1 ms past 2000.010 deadline while reporting writable!
            return ([], list(wlist), [])

    ext["select"] = _PartialSelect()
    with pytest.raises(TimeoutError, match="Explore operation timed out"):
        ppeer.send_raw(b"P" * 100_000, deadline=2000.010)
    assert sel_count == 2
    assert len(psock.send_calls) == 1
    assert ppeer._broken is True
    assert psock.shutdowns == [socket.SHUT_RDWR]
