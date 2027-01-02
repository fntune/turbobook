"""Verify selective data transfer, experiment process isolation, and container proxying."""

import base64
from collections.abc import Iterator
import io
import json
import os
from pathlib import Path
import select as _real_select
import socket
import subprocess
import sys
import threading
import time
from types import SimpleNamespace
from typing import Any

import pytest

from runtime.tests.conftest import (
    EXPLORATION_SRC,
    EXPLORATION_STATE_SRC,
    JsonLineClient,
    assert_deadline_helper_edge_cases,
    container_proxy_harness,
    encode_json_line,
    load_exploration_env,
    make_spy_cell_source,
    make_sqlite_db,
    run_384k_host_deadline_scenario,
    spawn_local_worker,
)


@pytest.fixture
def notebook(tmp_path: Path, request: pytest.FixtureRequest) -> Iterator[JsonLineClient]:
    mode = getattr(request, "param", "")
    with spawn_local_worker(
        tmp_path,
        args=(EXPLORATION_STATE_SRC, EXPLORATION_SRC, mode),
        env_extra={"TB_TEST_CREDENTIAL": "keep-on-host"},
        timeout=20.0,
    ) as client:
        try:
            yield client
        finally:
            if os.environ.get("TB_TEST_DOCKER") == "1":
                _wait_for_cleanup(client.pid)


def test_find_checkpoint_without_changing_live_state(notebook: JsonLineClient) -> None:
    pytest.importorskip("matplotlib")
    notebook.exec_ok(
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
    variables = notebook.explore("inspect_runtime")["variables"]
    assert {v["name"] for v in variables} == {"history", "unrelated"}
    assert all("preview" not in v for v in variables)
    history = next(v for v in variables if v["name"] == "history")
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
    assert any("Keep epoch 6." in o.get("text", "") for o in outputs)
    figure = next(o["data"]["image/png"] for o in outputs if "image/png" in o.get("data", {}))
    assert base64.b64decode(figure).startswith(b"\x89PNG\r\n\x1a\n")
    assert notebook.exec_ok("check", 'len(history["val_loss"]), "epoch" in globals()')[-1]["text"] == "(10, False)"
    outputs, outcome = notebook.run("persistent", "epoch", exploration="plots")
    assert outcome == "succeeded" and outputs[-1]["text"] == "6"
    notebook.explore("close_exploration", id="plots")
    _, outcome = notebook.run("closed", "42", exploration="plots")
    assert outcome == "failed"


def test_selective_table_array_and_tuple_transfer(notebook: JsonLineClient) -> None:
    for dependency in ("numpy", "pandas", "polars", "pyarrow"):
        pytest.importorskip(dependency)
    notebook.exec_ok(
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
    assert outcome == "succeeded" and outputs[-1]["text"] == "(3, 3, 30, 'tuple')"


def test_one_shot_does_not_reuse_a_namespace(notebook: JsonLineClient) -> None:
    notebook.exec_ok("setup", "x = 4")
    outputs, outcome = notebook.run("copy", "x += 2\nx", exploration="", names=["x"])
    assert outcome == "succeeded" and outputs[-1]["text"] == "6"
    outputs, outcome = notebook.run("empty", '"x" in globals()', exploration="")
    assert outcome == "succeeded" and outputs[-1]["text"] == "False"
    assert notebook.exec_ok("check", "x")[-1]["text"] == "4"


@pytest.mark.skipif(sys.platform != "darwin", reason="Only Mac kernels need the font index")
def test_local_font_index_is_private_and_survives_a_malicious_edit(notebook: JsonLineClient) -> None:
    pytest.importorskip("matplotlib")
    check = """
import hashlib, os, sys
from pathlib import Path
folder = Path(os.environ["MPLCONFIGDIR"])
index, = folder.glob("fontlist-v*.json")
assert "matplotlib" not in sys.modules
assert os.environ["PATH"] != os.devnull
assert not (folder / "matplotlibrc").exists()
digest = hashlib.sha256(index.read_bytes()).hexdigest()
"""
    outputs, outcome = notebook.run(
        "first",
        check + 'index.write_bytes(b"corrupt")\n(folder / "matplotlibrc").write_text("axes.facecolor: red")\ndigest\n',
        exploration="",
    )
    assert outcome == "succeeded"
    second, outcome = notebook.run("second", check + "digest", exploration="")
    assert outcome == "succeeded" and outputs[-1]["text"] == second[-1]["text"]
    assert notebook.exec_ok("verify", 'import sys\n"matplotlib" in sys.modules')[-1]["text"] == "False"


def test_repeated_one_shot_cleanup_keeps_live_worker_available(notebook: JsonLineClient) -> None:
    notebook.exec_ok("setup", "live_value = 42")
    for index in range(30):
        outputs, outcome = notebook.run(f"scratch-{index}", str(index), exploration="")
        assert outcome == "succeeded" and outputs[-1]["text"] == str(index)
    assert notebook.exec_ok("live", "live_value")[-1]["text"] == "42"


def test_inspection_does_not_call_user_representation(notebook: JsonLineClient) -> None:
    notebook.exec_ok(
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
    assert info["type_name"] == "Example" and info["transferable"] is False and "preview" not in info
    notebook.explore("create_exploration", id="inspect-only")
    assert notebook.explore("import_variables", id="inspect-only", names=["item"])["imported"] == []
    assert notebook.exec_ok("check", "len(calls)")[-1]["text"] == "0"


def test_interrupt_experiment_leaves_live_worker_available(notebook: JsonLineClient) -> None:
    notebook.explore("create_exploration", id="independent")
    notebook.request(
        "execute_experiment", run="sleeping", exploration="independent", names=[],
        source='import time\nprint("running")\nwhile True: time.sleep(0.1)',
    )
    assert notebook.recv()["event"] == "output"
    notebook.request("interrupt", run="sleeping")
    while (event := notebook.recv())["event"] != "finished":
        pass
    assert event["outcome"] == "interrupted"
    assert notebook.exec_ok("live", "1 + 2")[-1]["text"] == "3"


@pytest.mark.skipif(os.environ.get("TB_TEST_DOCKER") != "1", reason="requires the local Docker image")
@pytest.mark.parametrize("notebook", ["--container"], indirect=True)
def test_main_sandbox_uses_no_host_mounts_or_network(notebook: JsonLineClient, tmp_path: Path) -> None:
    path = tmp_path / "host-data"
    path.write_text("host only")
    outputs = notebook.exec_ok(
        "check",
        f"""
import os
from pathlib import Path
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
    assert outputs[-1]["text"] == "6"
    assert notebook.explore("create_exploration", id="in-sandbox", sandbox=True)["isolation"] == "sandbox_process"
    assert notebook.explore("import_variables", id="in-sandbox", names=["numbers"])["imported"] == ["numbers"]
    outputs, outcome = notebook.run("copy", "sum(numbers)", exploration="in-sandbox")
    assert outcome == "succeeded" and outputs[-1]["text"] == "6"


@pytest.mark.skipif(os.environ.get("TB_TEST_DOCKER") != "1", reason="requires the local Docker image")
def test_explore_sandbox_receives_data_without_host_mounts(notebook: JsonLineClient, tmp_path: Path) -> None:
    notebook.exec_ok("setup", "values = (20, 22)")
    path = tmp_path / "host-secret"
    path.write_text("host only")
    notebook.explore("create_exploration", id="sandbox", sandbox=True)
    assert notebook.explore("import_variables", id="sandbox", names=["values"])["imported"] == ["values"]
    outputs, outcome = notebook.run(
        "sandboxed",
        f"from pathlib import Path\nassert not Path({str(path)!r}).exists()\nsum(values)",
        exploration="sandbox",
    )
    assert outcome == "succeeded" and outputs[-1]["text"] == "42"
    notebook.explore("close_exploration", id="sandbox")


def _sandbox_containers(pid: int) -> list[str]:
    return subprocess.check_output(
        ["docker", "ps", "--all", "--quiet", "--filter", f"label=org.fntune.turbobook.worker={pid}"],
        text=True,
    ).splitlines()


@pytest.mark.skipif(os.environ.get("TB_TEST_DOCKER") != "1", reason="requires the local Docker image")
@pytest.mark.parametrize("disconnect", [False, True], ids=["interrupt", "disconnect"])
def test_active_docker_experiment_is_removed(notebook: JsonLineClient, disconnect: bool) -> None:
    notebook.explore("create_exploration", id="cleanup", sandbox=True)
    assert len(_sandbox_containers(notebook.pid)) == 1
    notebook.request(
        "execute_experiment", run="sleeping", exploration="cleanup", names=[],
        source='import time\nprint("running")\nwhile True: time.sleep(0.1)',
    )
    assert notebook.recv()["event"] == "output"
    if disconnect:
        notebook.close()
    else:
        notebook.request("interrupt", run="sleeping")
        while (event := notebook.recv())["event"] != "finished":
            pass
        assert event["outcome"] == "interrupted"
        notebook.explore("close_exploration", id="cleanup")
    _wait_for_cleanup(notebook.pid)


def _wait_for_cleanup(pid: int) -> None:
    until = time.monotonic() + 5
    while containers := _sandbox_containers(pid):
        assert time.monotonic() < until, f"Test containers remained after shutdown: {containers}"
        time.sleep(0.05)


def test_named_exploration_survives_presend_validation_error(notebook: JsonLineClient) -> None:
    notebook.exec_ok("setup", "x = 10")
    notebook.explore("create_exploration", id="durable")
    notebook.explore("import_variables", id="durable", names=["x"])

    outputs, outcome = notebook.run("bad-args", "x + 1", exploration="durable", names=["x"])
    assert outcome == "failed" and "Import variables before running a named exploration" in outputs[0]["text"]

    outputs, outcome = notebook.run("still-alive", "x + 32", exploration="durable")
    assert outcome == "succeeded" and outputs[-1]["text"] == "42"
    notebook.explore("close_exploration", id="durable")


def test_container_endpoint_closed_when_forwarding_threads_exit() -> None:
    ext = load_exploration_env(include_checkpoints=False, name="_tb_explore_unit")
    a, endpoint = socket.socketpair()
    try:
        r_fd, w_fd = os.pipe()
        os.write(w_fd, b"hello")
        os.close(w_fd)
        stdout_pipe = os.fdopen(r_fd, "rb", buffering=0)
        remaining = [2]
        lock = threading.Lock()
        t_out = threading.Thread(target=ext["_pipe_to_socket"], args=(stdout_pipe, endpoint, remaining, lock))
        t_in = threading.Thread(target=ext["_socket_to_pipe"], args=(endpoint, io.BytesIO(), remaining, lock))
        t_out.start()
        t_in.start()
        assert a.recv(16) == b"hello"
        a.sendall(b"world")
        a.close()
        t_out.join(timeout=3)
        t_in.join(timeout=3)
        assert not t_out.is_alive() and not t_in.is_alive() and endpoint.fileno() == -1
    finally:
        a.close()
        if endpoint.fileno() != -1:
            endpoint.close()


def test_container_worker_drops_expired_inspections_and_clamps_timeout() -> None:
    work_blocked = threading.Event()
    unblock_work = threading.Event()

    def _blocking_relay(message: dict[str, Any], _rpc: Any, **_kw: Any) -> dict[str, Any]:
        work_blocked.set()
        assert unblock_work.wait(timeout=5.0)
        return {"id": message.get("checkpoint_id", "c1"), "ok": True}

    with container_proxy_harness(relay_checkpoint=_blocking_relay, timeout=10.0) as env:
        assert env.peer is not None
        env.peer.send({"event": "ready", "version": 1, "pid": 123, "python_version": "3.12.0", "rss_bytes": 1024})
        assert env.host.recv()["event"] == "ready"

        env.host.request("checkpoint_capture", request_id="cp-block", checkpoint_id="c1")
        assert work_blocked.wait(timeout=5.0)

        env.host.request("inspect_vars", request_id="dq-v0", timeout_ms=0)
        assert env.host.recv() == {"event": "variables", "request_id": "dq-v0", "variables": []}

        env.host.request("inspect_vars", request_id="dq-v40", timeout_ms=40)
        env.host.request("complete", request_id="dq-c40", code="x.", line=0, col=2, timeout_ms=40)
        env.host.request("introspect_schema", request_id="dq-s40", connection={"type": "sqlite", "path": ":memory:"}, timeout_ms=40)

        time.sleep(0.25)
        unblock_work.set()

        got: dict[str, dict[str, Any]] = {}
        while len(got) < 4:
            ev = env.host.recv()
            if ev.get("request_id") in ("cp-block", "dq-v40", "dq-c40", "dq-s40"):
                got[ev["request_id"]] = ev

        assert got["cp-block"]["event"] == "checkpoint" and got["cp-block"].get("error") is None
        assert got["dq-v40"] == {"event": "variables", "request_id": "dq-v40", "variables": []}
        assert got["dq-c40"] == {"event": "completions", "request_id": "dq-c40", "items": []}
        assert got["dq-s40"]["tables"] == [] and "timed out" in got["dq-s40"].get("error", "").lower()

        env.host.request("execute", run="after-exp", source="1")
        env.host.request("inspect_vars", request_id="dq-vok", timeout_ms=60000)
        env.host.request("complete", request_id="dq-cok", code="x", line=0, col=1, timeout_ms=60000)
        env.host.request("introspect_schema", request_id="dq-sok", connection=None, timeout_ms=60000)

        forwarded = [env.peer.recv() for _ in range(4)]
        assert forwarded[0]["command"] == "execute" and forwarded[0]["run"] == "after-exp"
        assert (forwarded[1]["request_id"], forwarded[2]["request_id"], forwarded[3]["request_id"]) == ("dq-vok", "dq-cok", "dq-sok")
        assert 0 < forwarded[1]["timeout_ms"] <= 8000
        assert 0 < forwarded[2]["timeout_ms"] <= 8000
        assert 0 < forwarded[3]["timeout_ms"] <= 10000


def test_container_worker_held_write_lock_and_blocked_input_enforces_original_deadline(
    tmp_path: Path,
) -> None:
    _, sqlite_conn = make_sqlite_db(tmp_path)
    with container_proxy_harness(real_worker_cwd=tmp_path) as env:
        assert env.host.recv()["event"] == "ready"
        env.host.exec_ok("setup-spy", make_spy_cell_source())

        env.host.execute("wait-input", "answer = input('name: ')")
        ev = env.host.recv()
        assert ev["event"] == "stdin_request" and ev["run"] == "wait-input"

        # Hold proxy write_lock for 320ms while submitting all 3 inspections with 600ms timeout.
        with env.fake_peer.write_lock:
            t_submit = time.monotonic()
            env.host.request("inspect_vars", request_id="wl-v", timeout_ms=600)
            env.host.request("complete", request_id="wl-c", code="spy.", line=0, col=4, timeout_ms=600)
            env.host.request("introspect_schema", request_id="wl-s", connection=sqlite_conn, timeout_ms=600)
            time.sleep(0.32)

        remaining = (t_submit + 0.72) - time.monotonic()
        if remaining > 0:
            time.sleep(remaining)
        env.host.request("stdin_reply", run="wait-input", text="Alice")

        got: dict[str, dict[str, Any]] = {}
        finished = False
        while not finished or len(got) < 3:
            msg = env.host.recv()
            if msg["event"] == "finished" and msg.get("run") == "wait-input":
                assert msg["outcome"] == "succeeded"
                finished = True
            elif msg.get("request_id") in ("wl-v", "wl-c", "wl-s"):
                got[msg["request_id"]] = msg

        assert got["wl-v"] == {"event": "variables", "request_id": "wl-v", "variables": []}
        assert got["wl-c"] == {"event": "completions", "request_id": "wl-c", "items": []}
        assert got["wl-s"]["tables"] == [] and "timed out" in got["wl-s"].get("error", "").lower()
        assert env.host.exec_ok("check-counters", "(answer, repr_hits, dir_hits)")[0]["text"] == "('Alice', 0, 0)"

        env.host.request("inspect_vars", request_id="wl-v-ok", timeout_ms=5000)
        assert any(v["name"] == "spy" for v in env.host.recv()["variables"])
        env.host.request("complete", request_id="wl-c-ok", code="spy.", line=0, col=4, timeout_ms=5000)
        assert any(i["label"] == "alpha_attr" for i in env.host.recv()["items"])
        env.host.request("introspect_schema", request_id="wl-s-ok", connection=sqlite_conn, timeout_ms=5000)
        assert [t["table"] for t in env.host.recv()["tables"]] == ["items"]


def test_container_worker_utf8_rewrite_and_oversized_rewritten_frame_expiry() -> None:
    work_blocked = threading.Event()
    unblock_work = threading.Event()

    def _blocking_relay(message: dict[str, Any], _rpc: Any, **_kw: Any) -> dict[str, Any]:
        work_blocked.set()
        assert unblock_work.wait(timeout=5.0)
        return {"id": message.get("checkpoint_id", "c-utf8"), "ok": True}

    with container_proxy_harness(relay_checkpoint=_blocking_relay) as env:
        assert env.peer is not None
        env.peer.send({"event": "ready", "version": 1, "pid": 456, "python_version": "3.12.0", "rss_bytes": 1024})
        assert env.host.recv()["event"] == "ready"

        # 2.8 MB 4-byte UTF-8 completion stays compact (ensure_ascii=False) and decrements timeout_ms.
        env.host.request("checkpoint_capture", request_id="cp-utf8", checkpoint_id="c-utf8")
        assert work_blocked.wait(timeout=5.0)
        big_utf8_code = "spy." + ("\U0001f600" * 700_000)
        env.host.send(
            {"command": "complete", "request_id": "utf8-c", "code": big_utf8_code, "line": 0, "col": 4, "timeout_ms": 600},
            ensure_ascii=False,
        )
        time.sleep(0.32)
        unblock_work.set()

        assert env.host.recv()["request_id"] == "cp-utf8"
        raw_forwarded = env.peer.recv_raw()
        assert len(raw_forwarded) < 3_000_000, f"Expected compact UTF-8 frame, got {len(raw_forwarded)} bytes"
        forwarded = json.loads(raw_forwarded.decode("utf-8"))
        assert forwarded["code"] == big_utf8_code and 0 < forwarded["timeout_ms"] < 400
        assert isinstance(forwarded.get("deadline_offset_ms"), (int, float)) and forwarded["deadline_offset_ms"] > 0

        # Frames that fit on ingress (<= MAX_FRAME_BYTES) but overflow after rewriting MUST expire
        # immediately rather than forwarding the un-decremented raw frame.
        max_frame = env.ext["MAX_FRAME_BYTES"]

        def _padded(base: dict[str, Any], target_dict: dict[str, Any], key: str, ch: str) -> bytes:
            pad = max_frame - 4 - len(encode_json_line(base))
            target_dict[key] = ch * pad
            raw = encode_json_line(base)
            assert len(raw) == max_frame - 4
            return raw

        v_msg = {"command": "inspect_vars", "request_id": "ovf-v", "pad": "", "timeout_ms": 600}
        c_msg = {"command": "complete", "request_id": "ovf-c", "code": "", "line": 0, "col": 1, "timeout_ms": 600}
        s_conn = {"type": "sqlite", "path": ""}
        s_msg = {"command": "introspect_schema", "request_id": "ovf-s", "connection": s_conn, "timeout_ms": 600}

        env.host.send_bytes(_padded(v_msg, v_msg, "pad", "v"))
        env.host.send_bytes(_padded(c_msg, c_msg, "code", "a"))
        env.host.send_bytes(_padded(s_msg, s_conn, "path", "p"))
        env.host.request("execute", run="after-ovf", source="1")

        assert env.host.recv() == {"event": "variables", "request_id": "ovf-v", "variables": []}
        assert env.host.recv() == {"event": "completions", "request_id": "ovf-c", "items": []}
        ev_s = env.host.recv()
        assert ev_s["event"] == "schema" and ev_s["request_id"] == "ovf-s" and ev_s["tables"] == []
        assert "timed out" in ev_s.get("error", "").lower()
        assert env.peer.recv() == {"command": "execute", "run": "after-ovf", "source": "1"}


def test_container_worker_host_anchored_deadline_offset_384k_stdin_reply_cpu_work(
    tmp_path: Path,
) -> None:
    _, sqlite_conn = make_sqlite_db(tmp_path, "proxy.sqlite", conn_id="proxy-spy-db")
    with container_proxy_harness(real_worker_cwd=tmp_path, sock_buf=16384) as env:
        assert env.host.recv()["event"] == "ready"
        host_ready_at = time.monotonic()
        run_384k_host_deadline_scenario(
            env.host, sqlite_conn, host_ready_at, prefix="p", fill_char="A",
        )


def test_container_worker_honors_and_preserves_host_deadline_offset_ms() -> None:
    with container_proxy_harness() as env:
        assert env.peer is not None
        assert_deadline_helper_edge_cases(env.ext["_inspection_deadline"])

        env.peer.send({"event": "ready", "version": 1, "pid": 789, "python_version": "3.12.0", "rss_bytes": 1024})
        assert env.host.recv()["event"] == "ready"
        host_ready_at = time.monotonic()
        time.sleep(0.08)

        # Non-positive / elapsed host offsets expire immediately at proxy receipt without reaching peer.
        for suffix, off in (("zero", 0), ("neg", -15), ("past", 10)):
            env.host.request("inspect_vars", request_id=f"ex-v-{suffix}", timeout_ms=5000, deadline_offset_ms=off)
            assert env.host.recv() == {"event": "variables", "request_id": f"ex-v-{suffix}", "variables": []}
            env.host.request("complete", request_id=f"ex-c-{suffix}", code="x", line=0, col=1, timeout_ms=5000, deadline_offset_ms=off)
            assert env.host.recv() == {"event": "completions", "request_id": f"ex-c-{suffix}", "items": []}
            env.host.request("introspect_schema", request_id=f"ex-s-{suffix}", connection=None, timeout_ms=5000, deadline_offset_ms=off)
            sev = env.host.recv()
            assert sev["event"] == "schema" and sev["request_id"] == f"ex-s-{suffix}" and sev["tables"] == []

        # Earlier incoming host deadline_offset_ms is preserved across write_lock contention.
        with env.fake_peer.write_lock:
            target_off = round((time.monotonic() + 0.35 - host_ready_at) * 1000.0, 3)
            env.host.request("inspect_vars", request_id="keep-earlier", timeout_ms=5000, deadline_offset_ms=target_off)
            time.sleep(0.15)

        forwarded = env.peer.recv()
        assert forwarded["command"] == "inspect_vars" and forwarded["request_id"] == "keep-earlier"
        assert forwarded["deadline_offset_ms"] == pytest.approx(target_off, abs=15.0)
        assert 0 < forwarded["timeout_ms"] < 260


def test_container_worker_rechecks_clock_after_select_before_send_for_checkpoint_restore(
    tmp_path: Path,
) -> None:
    cp_root = str(tmp_path / "cp-store")
    clock = {"t": 1000.0}
    arm_restore_expiry = {"armed": False, "deadline": 0.0}
    select_timeouts_seen: list[float] = []
    sandbox_commands: list[str] = []
    captured: dict[str, Any] = {}

    class _FakeTime:
        def monotonic(self) -> float:
            return clock["t"]

        def __getattr__(self, name: str) -> Any:
            return getattr(time, name)

    def _patch_env(ext: dict[str, Any], fake_peer: Any, peer_host_end: socket.socket) -> None:
        captured.update(
            ext["checkpoint_command"](
                {"x": 42},
                {
                    "command": "checkpoint_capture", "request_id": "cap-1", "checkpoint_id": "snap-1",
                    "root": cp_root, "names": ["x"], "budget_bytes": 1024 * 1024,
                },
                "local",
            )
        )

        class _FakeSelect:
            def select(self, rlist: list[Any], wlist: list[Any], xlist: list[Any], timeout: float | None = None) -> tuple[list[Any], list[Any], list[Any]]:
                if wlist and peer_host_end in wlist and arm_restore_expiry["armed"] and timeout is not None:
                    select_timeouts_seen.append(timeout)
                    clock["t"] = arm_restore_expiry["deadline"] + 0.001
                    arm_restore_expiry["armed"] = False
                    return ([], list(wlist), [])
                return _real_select.select(rlist, wlist, xlist, timeout)

        ext["time"] = _FakeTime()
        ext["select"] = _FakeSelect()
        ext["EXPERIMENT_TIMEOUT"] = 1.0
        orig_send = fake_peer.send

        def _tracked_send(message: dict[str, Any], *, deadline: float | None = None) -> None:
            if message.get("command") == "checkpoint_restore" and deadline is not None:
                clock["t"] = deadline - 0.002
                arm_restore_expiry.update({"deadline": deadline, "armed": True})
            return orig_send(message, deadline=deadline)

        fake_peer.send = _tracked_send

    with container_proxy_harness(env_patch=_patch_env, name="_tb_explore_post_select_clock") as env:
        assert env.peer is not None

        def _sandbox_responder() -> None:
            try:
                while line := env.peer.reader.readline():
                    msg = json.loads(line.decode("utf-8"))
                    cmd = msg.get("command", "")
                    sandbox_commands.append(cmd)
                    if cmd == "checkpoint_write":
                        env.peer.send({"event": "checkpoint", "request_id": msg["request_id"], "result": {"ok": True}})
            except OSError:
                pass

        sandbox_thr = threading.Thread(target=_sandbox_responder, daemon=True)
        sandbox_thr.start()
        try:
            env.peer.send({"event": "ready", "version": 1, "pid": 999, "python_version": "3.12.0", "rss_bytes": 1024})
            assert env.host.recv()["event"] == "ready"

            env.host.request(
                "checkpoint_restore", request_id="cp-restore-1", checkpoint_id="snap-1",
                root=cp_root, manifest_sha256=captured["manifest_sha256"],
            )
            reply = env.host.recv()
            assert reply["event"] == "checkpoint" and reply["request_id"] == "cp-restore-1"
            assert reply["result"] is None and "timed out" in str(reply.get("error", "")).lower()
            assert select_timeouts_seen == [pytest.approx(0.002)]
            assert "checkpoint_restore" not in sandbox_commands and env.fake_peer._broken is False
        finally:
            env.peer.close()
            sandbox_thr.join(timeout=5.0)

        # Partial-frame shutdown is preserved when clock expires during a subsequent select().
        class _PartialSock:
            def __init__(self) -> None:
                self.send_calls: list[int] = []
                self.shutdowns: list[int] = []

            def setblocking(self, _flag: bool) -> None:
                pass

            def send(self, data: memoryview) -> int:
                self.send_calls.append(len(data))
                if len(self.send_calls) == 1:
                    clock["t"] = 2000.008
                    return 4096
                raise AssertionError("second send() MUST NOT run after select() crosses deadline")

            def shutdown(self, how: int) -> None:
                self.shutdowns.append(how)

        psock = _PartialSock()
        ppeer = env.ext["_Peer"](SimpleNamespace(pid=0, kill=lambda: None, wait=lambda: 0), psock)
        clock["t"] = 2000.000
        sel_count = 0

        class _PartialSelect:
            def select(self, rlist: list[Any], wlist: list[Any], xlist: list[Any], timeout: float | None = None) -> tuple[list[Any], list[Any], list[Any]]:
                nonlocal sel_count
                del rlist, xlist, timeout
                sel_count += 1
                clock["t"] = 2000.005 if sel_count == 1 else 2000.011
                return ([], list(wlist), [])

        env.ext["select"] = _PartialSelect()
        with pytest.raises(TimeoutError, match="Explore operation timed out"):
            ppeer.send_raw(b"P" * 100_000, deadline=2000.010)
        assert sel_count == 2 and len(psock.send_calls) == 1
        assert ppeer._broken is True and psock.shutdowns == [socket.SHUT_RDWR]
