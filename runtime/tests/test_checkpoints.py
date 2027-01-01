"""Check data durability and isolation across independent interpreter sessions."""

import base64
from collections.abc import Iterator
from contextlib import closing, contextmanager
import hashlib
import json
import os
from pathlib import Path
import socket
import time
from types import SimpleNamespace
from typing import Any
from unittest.mock import Mock

import pytest

from runtime.tests.conftest import (
    EXPLORATION_SRC,
    SNAPSHOT_CODEC_SRC,
    JsonLineClient,
    colab_bridge_session,
    container_proxy_harness,
    load_exploration_env,
    spawn_local_worker,
)
from runtime.tests.mock_colab_server import MockColabServer
from runtime.turbobook_runtime import checkpoints, colab_worker

DOCKER = pytest.mark.skipif(
    os.getenv("TB_TEST_DOCKER") != "1", reason="requires local Docker image"
)


@contextmanager
def _worker(path: Path, mode: str = "") -> Iterator[JsonLineClient]:
    with spawn_local_worker(
        path,
        args=(SNAPSHOT_CODEC_SRC, EXPLORATION_SRC, mode),
        timeout=90.0,
        wait_timeout=10.0,
    ) as client:
        yield client


def _sql(worker: JsonLineClient, query: str) -> None:
    worker.execute_sql("query", query, into="result")
    while (event := worker.recv())["event"] != "finished":
        assert event["output"]["type"] != "error", event
    assert event["outcome"] == "succeeded"


@pytest.mark.parametrize("mode", ["", pytest.param("--container", marks=DOCKER)])
def test_large_checkpoint_survives_source_exit(tmp_path: Path, mode: str) -> None:
    for library in ("pyarrow", "pandas", "numpy", "duckdb"):
        pytest.importorskip(library)
    root = tmp_path / "checkpoints"
    with _worker(tmp_path, mode) as source:
        source.exec_ok(
            "test",
            """
import numpy as np
import pandas as pd
table_data = pd.DataFrame({"score": np.arange(13_200_000)})
metrics = {"history": [0.1, (0.2, 4)]}
vector = np.array([1, 2, 3])
""",
        )
        _sql(source, "SELECT 7 AS value")
        capture = source.checkpoint(
            "capture",
            root,
            checkpoint_id="one",
            budget_bytes=128 * 1024 * 1024,
            names=["table_data", "metrics", "vector", "result"],
        )
        assert not capture.get("error"), capture
        receipt = capture["result"]
        environment = receipt["environment"]
        assert environment["runtime"] == ("docker" if mode else "local")
        assert environment["python"].startswith("3.")
        assert set(environment["packages"]) == {"pandas", "numpy", "pyarrow"}
        assert len(environment["id"]) == 64
        assert receipt["size_bytes"] > 100 * 1024 * 1024
        assert [item["format"] for item in receipt["items"]] == ["arrow", "json", "npy", "arrow"]
        for item in receipt["items"]:
            with (root / "one" / item["file"]).open("rb") as file:
                assert os.fstat(file.fileno()).st_size == item["size_bytes"]
                assert hashlib.file_digest(file, "sha256").hexdigest() == item["sha256"]
        source.exec_ok("test", "table_data.iloc[0, 0] = 41\nmetrics.clear()\nvector[0] = 0")
    saved = {"checkpoint_id": "one", "manifest_sha256": receipt["manifest_sha256"]}
    for _ in range(2):
        with _worker(tmp_path, mode) as branch:
            event = branch.checkpoint("restore", root, **saved)
            assert not event.get("error"), event
            branch.exec_ok(
                "test",
                """
assert table_data.iloc[0, 0] == 0
assert vector[0] == 1 and metrics["history"][1] == (0.2, 4)
assert result.iloc[0, 0] == 7
metrics.clear()
table_data.iloc[0, 0] = 11
vector[0] = 8
""",
            )
            _sql(branch, "SELECT max(score), min(score) FROM table_data")
            branch.exec_ok("test", "assert result.iloc[0, 0] == 13199999 and result.iloc[0, 1] == 1")
    with _worker(tmp_path, mode) as worker:
        assert worker.checkpoint("delete", root, **saved)["result"] == {"checkpoint_id": "one"}
        assert not (root / "one").exists()


def test_capture_rejection_and_atomic_restore(tmp_path: Path) -> None:
    root = tmp_path / "checkpoints"
    with _worker(tmp_path) as worker:
        worker.exec_ok(
            "test",
            """
metric = 3
second = [4]
secret_key = "do-not-copy"
invalid = {"password": "do-not-copy"}
class Custom:
    def __reduce__(self):
        raise AssertionError("untrusted reduction")
custom = Custom()
""",
        )
        for bad, expected in (
            ("secret_key", "credential"),
            ("custom", "Select Python data"),
            ("invalid", "credential"),
            ("missing", "available variables"),
            ("metric", "distinct"),
        ):
            rejected = worker.checkpoint(
                "capture", root, checkpoint_id="one", budget_bytes=1024, names=["metric", bad],
            )
            assert expected in rejected["error"] and "do-not-copy" not in json.dumps(rejected)
            assert not (root / "one").exists()
        args = {"checkpoint_id": "one", "names": ["metric", "second"]}
        assert worker.checkpoint("capture", root, **args, budget_bytes=1)["error"]
        captured = worker.checkpoint("capture", root, **args, budget_bytes=1024)["result"]
        saved = {"checkpoint_id": "one", "manifest_sha256": captured["manifest_sha256"]}
        worker.exec_ok("test", "metric = 99")
        assert worker.checkpoint("capture", root, **args, budget_bytes=1024)["error"]
        assert worker.checkpoint("restore", root, checkpoint_id="one", manifest_sha256="0" * 64)["error"]
        (root / "one" / "1.json").write_bytes(b"broken")
        assert "checksum" in worker.checkpoint("restore", root, **saved)["error"]
        worker.exec_ok("test", "assert metric == 99")
        assert worker.checkpoint("delete", root, **saved)["result"]
        assert "missing" in worker.checkpoint("restore", root, **saved)["error"]


@pytest.mark.parametrize(
    "connection",
    [
        {"type": "postgres", "password": "do-not-send"},
        {"type": "duckdb", "extra": {"dsn": "do-not-send"}},
        {"type": "sqlite", "path": "postgres://user:do-not-send@host"},
        {"type": "duckdb", "password": "do-not-send"},
        {"name": "do-not-send"},
    ],
)
def test_unsupported_connection_stays_local(connection: dict[str, Any]) -> None:
    with socket.socket() as channel:
        bridge = colab_worker._ColabKernelBridge(channel, SNAPSHOT_CODEC_SRC)
        bridge.ws = Mock()
        bridge._active_done.wait = Mock(return_value=True)
        bridge._handle_execute_sql("unsafe", "select 42", connection, None)
        bridge.ws.send_text.assert_not_called()
        error = bridge.events.get_nowait()
        assert error is not None and error["output"]["type"] == "error"
        assert "do-not-send" not in json.dumps(error)
        finished = bridge.events.get_nowait()
        assert finished is not None and finished["outcome"] == "failed"


def test_attached_colab_branch_and_explicit_download(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    for library in ("numpy", "pyarrow", "pandas", "duckdb"):
        pytest.importorskip(library)
    with closing(MockColabServer()) as server:
        runtime = server.create_runtime_record({"variant": "VARIANT_CPU"})
        monkeypatch.setattr(
            colab_worker, "api_get_runtime", Mock(return_value={"runtime": runtime, "personal": True}),
        )
        host_root = tmp_path / "downloaded"
        with colab_bridge_session(
            server, runtime=runtime, snapshot_codec=SNAPSHOT_CODEC_SRC, timeout=20.0,
        ) as parent_env:
            parent = parent_env.client
            parent.exec_ok("test", "import pandas as pd\nscores = pd.DataFrame({'value': range(150000)})")
            checkpoint_id = os.urandom(16).hex()
            captured = parent.checkpoint(
                "capture", host_root, checkpoint_id=checkpoint_id, names=["scores"], budget_bytes=2 * 1024 * 1024,
            )
            assert not captured.get("error"), captured
            saved = {"checkpoint_id": checkpoint_id, "manifest_sha256": captured["result"]["manifest_sha256"]}
            try:
                assert not host_root.exists()
                with colab_bridge_session(
                    server, runtime=runtime, branch=True, snapshot_codec=SNAPSHOT_CODEC_SRC, timeout=20.0,
                ) as child_env:
                    child = child_env.client
                    assert len(server.runtimes) == 1 and len(server.kernels) == 2
                    child.exec_ok("test", 'assert "scores" not in globals()')
                    assert child.checkpoint("restore", host_root, **saved)["result"]
                    child.exec_ok("test", "scores.iloc[0, 0] = -10")
                    _sql(child, "SELECT min(value) FROM scores")
                    child.exec_ok("test", "assert result.iloc[0, 0] == -10")
                assert len(server.kernels) == 1
                parent.exec_ok("test", "assert scores.iloc[0, 0] == 0")
                assert not host_root.exists()
                assert parent.checkpoint("download", host_root, **saved)["result"]
            finally:
                assert parent.checkpoint("delete", host_root, **saved)["result"]
            with _worker(tmp_path) as local:
                assert local.checkpoint("restore", host_root, **saved)["result"]
                local.exec_ok("test", "assert len(scores) == 150000 and scores.iloc[0, 0] == 0")
        assert not server.deleted_runtimes


def test_nested_branch_tables_have_no_application_metadata(tmp_path: Path) -> None:
    for library in ("pyarrow", "polars", "numpy", "duckdb", "pandas"):
        pytest.importorskip(library)
    root = tmp_path / "checkpoints"
    with _worker(tmp_path) as source:
        source.exec_ok(
            "test",
            """
import numpy as np
import pandas as pd
import polars as pl
import pyarrow as pa
batch_a = pa.table({"score": [3, 4]})
bad_arrow = batch_a.replace_schema_metadata({"credential": "do-not-copy"})
batch_b = pl.DataFrame({"score": [7, 8]})
bad_columns = pa.table({"api_key": ["do-not-copy"]})
bad_text = pl.DataFrame({"comment": ["Bearer do-not-copy"]})
bad_array = np.array([object()], dtype=object)
ambiguous = pd.DataFrame({"text": pd.Series(["abc", pd.NA], dtype=object)})
bad_metadata = pd.DataFrame({"scores": [1]})
bad_metadata.attrs["credential"] = "do-not-copy"
""",
        )
        for name, expected in (
            ("bad_columns", "column names"),
            ("bad_text", "credential"),
            ("bad_array", "numeric, boolean or date array"),
            ("bad_metadata", "attributes"),
            ("bad_arrow", "application metadata"),
            ("ambiguous", "string dtype"),
        ):
            failed = source.checkpoint("capture", root, checkpoint_id="invalid", names=[name], budget_bytes=8192)
            assert expected in failed["error"] and not (root / "invalid").exists()
        captured = source.checkpoint("capture", root, checkpoint_id="one", names=["batch_a", "batch_b"], budget_bytes=8192)
        assert not captured.get("error"), captured
        assert b"do-not-copy" not in (root / "one" / "0.arrow").read_bytes()
    with _worker(tmp_path) as branch:
        assert branch.checkpoint("restore", root, checkpoint_id="one", manifest_sha256=captured["result"]["manifest_sha256"])["result"]
        branch.exec_ok("test", "assert batch_a.schema.metadata is None and batch_b.height == 2")
        _sql(branch, "SELECT sum(a.score + b.score) FROM batch_a a CROSS JOIN batch_b b")
        branch.exec_ok("test", "assert result.iloc[0, 0] == 44")
        nested = branch.checkpoint("capture", root, checkpoint_id="two", names=["result"], budget_bytes=8192)
        assert not nested.get("error"), nested
    with _worker(tmp_path) as child:
        assert child.checkpoint("restore", root, checkpoint_id="two", manifest_sha256=nested["result"]["manifest_sha256"])["result"]
        child.exec_ok("test", 'assert result.iloc[0, 0] == 44 and "batch_a" not in globals()')


def test_nullable_table_and_package_compatibility(tmp_path: Path) -> None:
    for library in ("numpy", "pyarrow", "pandas"):
        pytest.importorskip(library)
    root = tmp_path / "checkpoints"
    setup = """
import pandas as pd
frame = pd.DataFrame({
    "id": pd.array([2**60 + 1, None, -1], dtype="Int64"),
    "score": pd.array([1.25, None, 2.5], dtype="Float64"),
    "label": pd.array(["alpha", None, "β"], dtype="string"),
    "legacy_text": pd.Series(["north", None, "south"], index=[10, 12, 14], dtype=object),
    "flag": pd.array([True, None, False], dtype="boolean"),
    "date": pd.to_datetime(["2024-02-01", None, "2024-04-05"]),
}, index=pd.RangeIndex(10, 16, 2))
"""
    with _worker(tmp_path) as source:
        source.exec_ok("test", setup)
        captured = source.checkpoint("capture", root, checkpoint_id="typed", names=["frame"], budget_bytes=16384)
        assert not captured.get("error"), captured
        saved = {"checkpoint_id": "typed", "manifest_sha256": captured["result"]["manifest_sha256"]}
    with _worker(tmp_path) as missing:
        missing.exec_ok("test", 'import sys\nsys.modules["pyarrow"] = None')
        assert "Install pyarrow" in missing.checkpoint("restore", root, **saved)["error"]
        missing.exec_ok("test", 'assert "frame" not in globals()')
    with _worker(tmp_path) as target:
        target.exec_ok("test", setup + "expected = frame\ndel frame")
        assert not target.checkpoint("restore", root, **saved).get("error")
        target.exec_ok("test", "pd.testing.assert_frame_equal(frame, expected, check_exact=True)")
        target.exec_ok("test", 'assert frame.loc[12, "legacy_text"] is None')


def test_manifest_integrity_and_disallowed_locations(tmp_path: Path) -> None:
    root = tmp_path / "checkpoints"
    with _worker(tmp_path) as worker:
        worker.exec_ok("test", "x = 1")
        for identifier in ("", "..", "../outside", "/tmp/invalid", "a/b"):
            assert worker.checkpoint("capture", root, checkpoint_id=identifier, names=["x"], budget_bytes=4096)["error"]
        assert not root.exists()
        captured = worker.checkpoint("capture", root, checkpoint_id="one", names=["x"], budget_bytes=4096)
        saved = {"checkpoint_id": "one", "manifest_sha256": captured["result"]["manifest_sha256"]}
        manifest = root / "one" / "manifest.json"
        manifest.write_bytes(manifest.read_bytes().replace(b"0.json", b"1.json"))
        assert "checksum" in worker.checkpoint("restore", root, **saved)["error"]
        assert "checksum" in worker.checkpoint("delete", root, **saved)["error"]
        assert manifest.exists()


def test_checkpoint_picker_distinguishes_explore_limits_without_values(tmp_path: Path) -> None:
    for library in ("numpy", "pyarrow", "pandas", "polars"):
        pytest.importorskip(library)
    with _worker(tmp_path) as worker:
        worker.exec_ok(
            "test",
            """
import numpy as np
import pandas as pd
import polars as pl
import pyarrow as pa
large = np.zeros(600000, dtype=np.float64)
small = np.array([42])
objects = np.array([object()], dtype=object)
arrow_table = pa.table({"ordinary_label": ["private row text"]})
arrow_metadata = arrow_table.replace_schema_metadata({"key": "private metadata"})
arrow_nested = pa.table({"nested": [[1, 2]]})
arrow_sensitive = pa.table({"access_token": ["private row text"]})
pandas_table = pd.DataFrame({"x": large})
polars_table = pl.DataFrame({"x": large})
opaque = object()
api_key = "do not expose"
""",
        )
        listing = worker.explore("inspect_runtime")
        variables = {entry["name"]: entry for entry in listing["variables"]}
        assert set(variables) == {
            "large", "small", "objects", "arrow_table", "arrow_metadata",
            "arrow_nested", "arrow_sensitive", "pandas_table", "polars_table", "opaque",
        }
        assert {n for n, e in variables.items() if e["checkpointable"]} == {
            "large", "small", "arrow_table", "pandas_table", "polars_table",
        }
        assert {n for n, e in variables.items() if e["transferable"]} == {"small"}
        assert variables["large"]["size_bytes"] == 4_800_000
        assert variables["arrow_table"]["shape"] == "(1, 1)" and variables["arrow_table"]["size_bytes"] > 0
        assert all("columns" not in e and "preview" not in e for e in variables.values())
        encoded = json.dumps(listing)
        for text in ("ordinary_label", "private row text", "private metadata", "access_token", "api_key"):
            assert text not in encoded


def test_local_checkpoint_download_returns_explicit_error(tmp_path: Path) -> None:
    root = tmp_path / "checkpoints"
    with _worker(tmp_path) as worker:
        worker.exec_ok("test", "x = 7")
        captured = worker.checkpoint("capture", root, checkpoint_id="local_one", names=["x"], budget_bytes=4096)
        assert not captured.get("error"), captured
        download = worker.checkpoint(
            "download", root, checkpoint_id="local_one", manifest_sha256=captured["result"]["manifest_sha256"],
        )
        assert download["result"] is None
        assert "Local checkpoints do not require a remote download" in download["error"]


def test_sandbox_relay_unique_sub_ids_bounded_discard_and_local_publish_preserved(
    tmp_path: Path,
) -> None:
    root = tmp_path / "host_checkpoints"
    source_root = tmp_path / "remote_staging"
    real_receipt = checkpoints.checkpoint_command(
        {"x": 42},
        {
            "command": "checkpoint_capture", "request_id": "seed", "root": str(source_root),
            "checkpoint_id": "cp1", "names": ["x"], "budget_bytes": 4096,
        },
        "docker",
    )
    item_bytes = (source_root / "cp1" / "0.json").read_bytes()

    seen_ids: list[str] = []
    seen_cmds: list[str] = []

    def rpc_publish_ok_discard_fails(msg: dict[str, Any]) -> dict[str, Any]:
        seen_ids.append(msg["request_id"])
        seen_cmds.append(msg["command"])
        if msg["command"] == "checkpoint_capture":
            return {"event": "checkpoint", "request_id": msg["request_id"], "result": real_receipt}
        if msg["command"] == "checkpoint_read":
            return {"event": "checkpoint", "request_id": msg["request_id"], "result": {"part": base64.b64encode(item_bytes).decode("ascii")}}
        if msg["command"] == "checkpoint_discard":
            raise TimeoutError("discard timed out")
        raise AssertionError(f"Unexpected command: {msg}")

    result = checkpoints.relay_checkpoint(
        {
            "command": "checkpoint_capture", "request_id": "base-req", "root": str(root),
            "checkpoint_id": "cp1", "names": ["x"], "budget_bytes": 4096,
        },
        rpc_publish_ok_discard_fails,
        sandbox=True,
    )
    assert result == real_receipt
    assert seen_cmds == ["checkpoint_capture", "checkpoint_read", "checkpoint_discard"]
    assert seen_ids == ["base-req:1", "base-req:2", "base-req:3"]
    assert (root / "cp1" / "manifest.json").is_file()

    # On transport TimeoutError, checkpoint_discard is skipped and original TimeoutError propagates.
    timeout_cmds: list[str] = []

    def rpc_times_out(msg: dict[str, Any]) -> dict[str, Any]:
        timeout_cmds.append(msg["command"])
        raise TimeoutError("capture stalled")

    with pytest.raises(TimeoutError, match="capture stalled"):
        checkpoints.relay_checkpoint(
            {
                "command": "checkpoint_capture", "request_id": "timeout-req", "root": str(root),
                "checkpoint_id": "cp2", "names": ["x"], "budget_bytes": 4096,
            },
            rpc_times_out,
            sandbox=True,
        )
    assert timeout_cmds == ["checkpoint_capture"]


def test_run_container_worker_drains_late_replies_and_forwards_interrupt_during_checkpoint(
    tmp_path: Path,
) -> None:
    with container_proxy_harness(timeout=5.0, name="_tb_container_test") as env:
        assert env.peer is not None
        env.peer.send({"event": "ready", "version": 1})
        assert env.host.recv()["event"] == "ready"

        env.host.request(
            "checkpoint_capture", request_id="cp-main", root=str(tmp_path / "cp_root"),
            checkpoint_id="cp1", names=["x"], budget_bytes=4096,
        )
        sub_req = env.peer.recv()
        assert sub_req["command"] == "checkpoint_capture" and sub_req["request_id"] == "cp-main:1"

        # While checkpoint waits for reply, interrupt is forwarded immediately.
        env.host.request("interrupt", run="active-run")
        assert env.peer.recv() == {"command": "interrupt", "run": "active-run"}

        # Stale late reply is drained before the matching error reply.
        env.peer.send({"event": "checkpoint", "request_id": "stale-old-id:99", "result": {"checkpoint_id": "wrong"}})
        env.peer.send({"event": "checkpoint", "request_id": "cp-main:1", "result": None, "error": "budget too small"})

        discard_req = env.peer.recv()
        assert discard_req["command"] == "checkpoint_discard" and discard_req["request_id"] == "cp-main:2"
        env.peer.send({"event": "checkpoint", "request_id": "cp-main:2", "result": {}})

        assert env.host.recv() == {
            "event": "checkpoint", "request_id": "cp-main", "result": None, "error": "budget too small",
        }


def test_sandbox_stalled_socket_write_enforces_deadline_releases_lock_and_closes_transport(
    tmp_path: Path,
) -> None:
    ext = load_exploration_env(include_checkpoints=True, name="_tb_container_stall_unit")
    a_sock, b_sock = socket.socketpair()
    peer = ext["_Peer"](SimpleNamespace(pid=os.getpid(), kill=lambda: None, wait=lambda: 0), a_sock)
    try:
        peer.write_lock.acquire()
        t0 = time.monotonic()
        with pytest.raises(TimeoutError):
            peer.send_raw(b'{"command":"interrupt"}\n', deadline=time.monotonic() + 0.1)
        assert time.monotonic() - t0 < 0.8
        peer.write_lock.release()

        # Partial write to stalled peer socket times out within deadline and aborts transport.
        t1 = time.monotonic()
        with pytest.raises(TimeoutError):
            peer.send_raw(b'{"pad":"' + (b"x" * (512 * 1024)) + b'"}\n', deadline=time.monotonic() + 0.15)
        assert time.monotonic() - t1 < 1.0 and peer._broken is True
        assert peer.write_lock.acquire(timeout=0.1)
        peer.write_lock.release()
        with pytest.raises(ConnectionError):
            peer.send_raw(b'{"command":"ping"}\n', deadline=time.monotonic() + 0.5)
    finally:
        peer.close()
        b_sock.close()

    # End-to-end run_container_worker checkpoint_restore with stalled peer socket.
    root = tmp_path / "cp_root"
    receipt = checkpoints.checkpoint_command(
        {"blob": "A" * (400 * 1024)},
        {
            "command": "checkpoint_capture", "request_id": "seed-stall", "root": str(root),
            "checkpoint_id": "cp-stall", "names": ["blob"], "budget_bytes": 1024 * 1024,
        },
        "local",
    )

    def _shorten_timeouts(env_ext: dict[str, Any], _peer: Any, _sock: socket.socket) -> None:
        env_ext["EXPERIMENT_TIMEOUT"] = 0.25
        env_ext["_DISCARD_TIMEOUT"] = 0.15

    with container_proxy_harness(timeout=5.0, env_patch=_shorten_timeouts, name="_tb_container_stall_e2e") as env:
        assert env.peer is not None
        env.peer.send({"event": "ready", "version": 1})
        assert env.host.recv()["event"] == "ready"

        t_start = time.monotonic()
        env.host.request(
            "checkpoint_restore", request_id="cp-stall-req", root=str(root),
            checkpoint_id="cp-stall", manifest_sha256=receipt["manifest_sha256"],
        )
        ev = env.host.recv()
        elapsed = time.monotonic() - t_start
        assert elapsed < 1.5, f"stalled checkpoint write took too long: {elapsed:.2f}s"
        assert ev["event"] == "checkpoint" and ev["request_id"] == "cp-stall-req"
        assert ev["result"] is None and "timed out" in ev["error"].lower()
        env.thread.join(timeout=2.0)
        assert not env.thread.is_alive() and env.fake_peer.closed is True
