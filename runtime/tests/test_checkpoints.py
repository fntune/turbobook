"""Check data durability and isolation across independent interpreter sessions."""

import hashlib
import json
import os
import socket
import subprocess
import sys
import threading
from collections.abc import Iterator
from contextlib import closing, contextmanager
from pathlib import Path
from typing import Any
from unittest.mock import Mock

import pytest

from runtime.tests.mock_colab_server import MockColabServer
from runtime.tests.test_exploration import RUNTIME, SOURCES, Notebook
from runtime.turbobook_runtime import colab_worker


CODEC = SOURCES[1] + "\n" + (RUNTIME / "checkpoints.py").read_text()
DOCKER = pytest.mark.skipif(
    os.getenv("TB_TEST_DOCKER") != "1", reason="requires local Docker image"
)


@contextmanager
def _worker(path: Path, mode: str = "") -> Iterator[Notebook]:
    parent, child = socket.socketpair()
    parent.settimeout(90)
    with subprocess.Popen(
        [sys.executable, "-u", "-c", SOURCES[0], str(child.fileno()), CODEC, SOURCES[2], mode],
        cwd=path,
        pass_fds=(child.fileno(),),
        start_new_session=True,
    ) as process:
        child.close()
        notebook = Notebook(parent, process.pid)
        try:
            ready = notebook.read()
            assert ready["event"] == "ready", ready
            yield notebook
        finally:
            notebook.close()
            process.wait(timeout=10)


def _checkpoint(worker: Notebook, operation: str, root: Path, **fields: Any) -> dict[str, Any]:
    worker.request(f"checkpoint_{operation}", request_id="test", root=str(root), **fields)
    event = worker.read()
    assert (event["event"], event["request_id"]) == ("checkpoint", "test"), event
    return event


def _run(worker: Notebook, source: str) -> None:
    output, outcome = worker.run("test", source)
    assert outcome == "succeeded", output


def _sql(worker: Notebook, query: str) -> None:
    worker.request("execute_sql", run="query", sql=query, into="result")
    while (event := worker.read())["event"] != "finished":
        assert event["output"]["type"] != "error", event
    assert event["outcome"] == "succeeded"


@pytest.mark.parametrize("mode", ["", pytest.param("--container", marks=DOCKER)])
def test_large_checkpoint_survives_source_exit(tmp_path: Path, mode: str) -> None:
    for library in ("pyarrow", "pandas", "numpy", "duckdb"):
        pytest.importorskip(library)
    root = tmp_path / "checkpoints"
    with _worker(tmp_path, mode) as source:
        _run(
            source,
            """
import numpy as np
import pandas as pd
table_data = pd.DataFrame({"score": np.arange(13_200_000)})
metrics = {"history": [0.1, (0.2, 4)]}
vector = np.array([1, 2, 3])
""",
        )
        _sql(source, "SELECT 7 AS value")
        capture = _checkpoint(
            source,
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
        _run(source, "table_data.iloc[0, 0] = 41\nmetrics.clear()\nvector[0] = 0")
    saved = {"checkpoint_id": "one", "manifest_sha256": receipt["manifest_sha256"]}
    for _ in range(2):
        with _worker(tmp_path, mode) as branch:
            event = _checkpoint(branch, "restore", root, **saved)
            assert not event.get("error"), event
            _run(
                branch,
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
            _run(branch, "assert result.iloc[0, 0] == 13199999 and result.iloc[0, 1] == 1")
    with _worker(tmp_path, mode) as worker:
        assert _checkpoint(worker, "delete", root, **saved)["result"] == {"checkpoint_id": "one"}
        assert not (root / "one").exists()


def test_capture_rejection_and_atomic_restore(tmp_path: Path) -> None:
    root = tmp_path / "checkpoints"
    with _worker(tmp_path) as worker:
        _run(
            worker,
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
        for bad in ("secret_key", "custom", "invalid", "missing", "metric"):
            rejected = _checkpoint(
                worker,
                "capture",
                root,
                checkpoint_id="one",
                budget_bytes=1024,
                names=["metric", bad],
            )
            assert rejected["error"] and "do-not-copy" not in json.dumps(rejected)
            assert not (root / "one").exists()
        args = {"checkpoint_id": "one", "names": ["metric", "second"]}
        assert _checkpoint(worker, "capture", root, **args, budget_bytes=1)["error"]
        captured = _checkpoint(worker, "capture", root, **args, budget_bytes=1024)["result"]
        saved = {"checkpoint_id": "one", "manifest_sha256": captured["manifest_sha256"]}
        _run(worker, "metric = 99")
        assert _checkpoint(worker, "capture", root, **args, budget_bytes=1024)["error"]
        assert _checkpoint(worker, "restore", root, checkpoint_id="one", manifest_sha256="0" * 64)[
            "error"
        ]
        (root / "one" / "1.json").write_bytes(b"broken")
        assert "checksum" in _checkpoint(worker, "restore", root, **saved)["error"]
        _run(worker, "assert metric == 99")
        assert _checkpoint(worker, "delete", root, **saved)["result"]
        assert "missing" in _checkpoint(worker, "restore", root, **saved)["error"]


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
        bridge = colab_worker._ColabKernelBridge(channel, CODEC)
        bridge.ws = Mock()
        bridge._active_done.wait = Mock(return_value=True)
        bridge._handle_execute_sql("unsafe", "select 42", connection, None)
        bridge.ws.send_text.assert_not_called()
        error = bridge.events.get_nowait()
        assert error is not None
        assert error["output"]["type"] == "error"
        assert "do-not-send" not in json.dumps(error)
        finished = bridge.events.get_nowait()
        assert finished is not None and finished["outcome"] == "failed"


@contextmanager
def _colab(runtime: str, *, branch: bool) -> Iterator[Notebook]:
    host, channel = socket.socketpair()
    host.settimeout(20)
    with channel:
        bridge = colab_worker._ColabKernelBridge(channel, CODEC)
        thread = threading.Thread(target=bridge.serve, daemon=True)
        thread.start()
        session = Notebook(host, os.getpid())
        try:
            session.request("connect", runtime_name=runtime, branch=branch)
            first = session.read()
            assert first["event"] == "ready", first
            yield session
        finally:
            session.close()
            thread.join(timeout=8)
            assert not thread.is_alive()


def test_attached_colab_branch_and_explicit_download(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    for library in ("numpy", "pyarrow", "pandas", "duckdb"):
        pytest.importorskip(library)
    with closing(MockColabServer()) as server:
        runtime = server.create_runtime_record({"variant": "VARIANT_CPU"})
        monkeypatch.setattr(
            colab_worker,
            "api_get_runtime",
            Mock(
                return_value={
                    "runtime": runtime,
                    "personal": True,
                }
            ),
        )
        host_root = tmp_path / "downloaded"
        with _colab(runtime["name"], branch=False) as parent:
            _run(parent, "import pandas as pd\nscores = pd.DataFrame({'value': range(150000)})")
            checkpoint_id = os.urandom(16).hex()
            captured = _checkpoint(
                parent,
                "capture",
                host_root,
                checkpoint_id=checkpoint_id,
                names=["scores"],
                budget_bytes=2 * 1024 * 1024,
            )
            assert not captured.get("error"), captured
            saved = {
                "checkpoint_id": checkpoint_id,
                "manifest_sha256": captured["result"]["manifest_sha256"],
            }
            try:
                assert not host_root.exists()
                with _colab(runtime["name"], branch=True) as child:
                    assert len(server.runtimes) == 1 and len(server.kernels) == 2
                    _run(child, 'assert "scores" not in globals()')
                    assert _checkpoint(child, "restore", host_root, **saved)["result"]
                    _run(child, "scores.iloc[0, 0] = -10")
                    _sql(child, "SELECT min(value) FROM scores")
                    _run(child, "assert result.iloc[0, 0] == -10")
                assert len(server.kernels) == 1
                _run(parent, "assert scores.iloc[0, 0] == 0")
                assert not host_root.exists()
                assert _checkpoint(parent, "download", host_root, **saved)["result"]
            finally:
                assert _checkpoint(parent, "delete", host_root, **saved)["result"]
            with _worker(tmp_path) as local:
                assert _checkpoint(local, "restore", host_root, **saved)["result"]
                _run(local, "assert len(scores) == 150000 and scores.iloc[0, 0] == 0")
        assert not server.deleted_runtimes


def test_nested_branch_tables_have_no_application_metadata(tmp_path: Path) -> None:
    for library in ("pyarrow", "polars", "numpy", "duckdb", "pandas"):
        pytest.importorskip(library)
    root = tmp_path / "checkpoints"
    with _worker(tmp_path) as source:
        _run(
            source,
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
        for name in (
            "bad_columns",
            "bad_text",
            "bad_array",
            "bad_metadata",
            "bad_arrow",
            "ambiguous",
        ):
            failed = _checkpoint(
                source, "capture", root, checkpoint_id="invalid", names=[name], budget_bytes=8192
            )
            assert failed["error"] and not (root / "invalid").exists()
        captured = _checkpoint(
            source,
            "capture",
            root,
            checkpoint_id="one",
            names=["batch_a", "batch_b"],
            budget_bytes=8192,
        )
        assert not captured.get("error"), captured
        assert b"do-not-copy" not in (root / "one" / "0.arrow").read_bytes()
    with _worker(tmp_path) as branch:
        assert _checkpoint(
            branch,
            "restore",
            root,
            checkpoint_id="one",
            manifest_sha256=captured["result"]["manifest_sha256"],
        )["result"]
        _run(branch, "assert batch_a.schema.metadata is None and batch_b.height == 2")
        _sql(branch, "SELECT sum(a.score + b.score) FROM batch_a a CROSS JOIN batch_b b")
        _run(branch, "assert result.iloc[0, 0] == 44")
        nested = _checkpoint(
            branch, "capture", root, checkpoint_id="two", names=["result"], budget_bytes=8192
        )
        assert not nested.get("error"), nested
    with _worker(tmp_path) as child:
        assert _checkpoint(
            child,
            "restore",
            root,
            checkpoint_id="two",
            manifest_sha256=nested["result"]["manifest_sha256"],
        )["result"]
        _run(child, 'assert result.iloc[0, 0] == 44 and "batch_a" not in globals()')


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
        _run(source, setup)
        captured = _checkpoint(
            source, "capture", root, checkpoint_id="typed", names=["frame"], budget_bytes=16384
        )
        assert not captured.get("error"), captured
        saved = {"checkpoint_id": "typed", "manifest_sha256": captured["result"]["manifest_sha256"]}
    with _worker(tmp_path) as missing:
        _run(missing, 'import sys\nsys.modules["pyarrow"] = None')
        assert "Install pyarrow" in _checkpoint(missing, "restore", root, **saved)["error"]
        _run(missing, 'assert "frame" not in globals()')
    with _worker(tmp_path) as target:
        _run(target, setup + "expected = frame\ndel frame")
        restored = _checkpoint(target, "restore", root, **saved)
        assert not restored.get("error"), restored
        _run(target, "pd.testing.assert_frame_equal(frame, expected, check_exact=True)")
        _run(target, 'assert frame.loc[12, "legacy_text"] is None')


def test_manifest_integrity_and_disallowed_locations(tmp_path: Path) -> None:
    root = tmp_path / "checkpoints"
    with _worker(tmp_path) as worker:
        _run(worker, "x = 1")
        for identifier in ("", "..", "../outside", "/tmp/invalid", "a/b"):
            rejected = _checkpoint(
                worker, "capture", root, checkpoint_id=identifier, names=["x"], budget_bytes=4096
            )
            assert rejected["error"]
        assert not root.exists()
        captured = _checkpoint(
            worker, "capture", root, checkpoint_id="one", names=["x"], budget_bytes=4096
        )
        saved = {"checkpoint_id": "one", "manifest_sha256": captured["result"]["manifest_sha256"]}
        manifest = root / "one" / "manifest.json"
        manifest.write_bytes(manifest.read_bytes().replace(b"0.json", b"1.json"))
        assert "checksum" in _checkpoint(worker, "restore", root, **saved)["error"]
        assert "checksum" in _checkpoint(worker, "delete", root, **saved)["error"]
        assert manifest.exists()


def test_checkpoint_picker_distinguishes_explore_limits_without_values(tmp_path: Path) -> None:
    for library in ("numpy", "pyarrow", "pandas", "polars"):
        pytest.importorskip(library)
    with _worker(tmp_path) as worker:
        _run(
            worker,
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
            "large",
            "small",
            "objects",
            "arrow_table",
            "arrow_metadata",
            "arrow_nested",
            "arrow_sensitive",
            "pandas_table",
            "polars_table",
            "opaque",
        }
        assert {name for name, entry in variables.items() if entry["checkpointable"]} == {
            "large",
            "small",
            "arrow_table",
            "pandas_table",
            "polars_table",
        }
        assert {name for name, entry in variables.items() if entry["transferable"]} == {"small"}
        assert variables["large"]["size_bytes"] == 4_800_000
        assert variables["arrow_table"]["shape"] == "(1, 1)"
        assert variables["arrow_table"]["size_bytes"] > 0
        assert all(
            "columns" not in entry and "preview" not in entry for entry in variables.values()
        )
        encoded = json.dumps(listing)
        for text in (
            "ordinary_label",
            "private row text",
            "private metadata",
            "access_token",
            "api_key",
        ):
            assert text not in encoded
