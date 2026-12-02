import base64
import importlib.util
import json
import socket
import subprocess
import sys
import time
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import pytest


SCRIPT = Path(__file__).parents[1] / "turbobook_runtime" / "worker.py"
TABLE_MIME = "application/vnd.turbobook.table+json"


class Session:
    def __init__(self, connection: socket.socket) -> None:
        self.connection = connection
        self.reader = connection.makefile("rb")

    def send(self, command: str, run: str, **fields: str) -> None:
        message = {"command": command, "run": run, **fields}
        self.connection.sendall(json.dumps(message).encode("utf-8") + b"\n")

    def read(self) -> dict[str, Any]:
        frame = self.reader.readline()
        assert frame, "worker disconnected"
        return json.loads(frame)

    def collect(self, run: str) -> tuple[list[dict[str, Any]], str]:
        outputs = []
        while True:
            event = self.read()
            assert event["run"] == run
            if event["event"] == "finished":
                return outputs, event["outcome"]
            assert event["event"] == "output"
            outputs.append(event["output"])

    def close(self) -> None:
        self.reader.close()
        self.connection.close()


@pytest.fixture
def session(tmp_path: Path) -> Iterator[Session]:
    connection, endpoint = socket.socketpair()
    connection.settimeout(12)
    with subprocess.Popen(
        [sys.executable, "-u", "-c", SCRIPT.read_text(), str(endpoint.fileno())],
        cwd=tmp_path,
        pass_fds=(endpoint.fileno(),),
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    ) as process:
        endpoint.close()
        client = Session(connection)
        try:
            assert client.read() == {"event": "ready", "version": 1}
            yield client
        finally:
            client.close()
            try:
                process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                process.kill()
                raise


def test_streams_in_order_before_run_completes(session: Session, tmp_path: Path) -> None:
    session.send(
        "execute",
        "a",
        source="""import sys, time
from pathlib import Path
x = 41
sys.stdout.write("first")
deadline = time.monotonic() + 5
while not Path("continue").exists() and time.monotonic() < deadline:
    time.sleep(0.025)
if not Path("continue").exists():
    raise RuntimeError("output did not stream")
sys.stderr.write("second")
sys.stdout.buffer.write(b"third")
x + 1""",
    )
    initial = session.read()
    assert initial["run"] == "a"
    assert initial["output"]["text"] == "first"
    (tmp_path / "continue").touch()
    output, outcome = session.collect("a")
    assert outcome == "succeeded"
    assert [(item["type"], item["text"]) for item in output] == [
        ("stderr", "second"),
        ("stdout", "third"),
        ("execute_result", "42"),
    ]

    session.send("execute", "b", source="x + 2")
    output, outcome = session.collect("b")
    assert outcome == "succeeded"
    assert output[0]["text"] == "43"


def test_interrupt_targets_only_the_requested_run(session: Session) -> None:
    session.send("execute", "a", source="import time, sys\nsys.stdout.write('started')\ntime.sleep(25)")
    assert session.read()["output"]["text"] == "started"
    start = time.monotonic()
    session.send("interrupt", "a")
    outputs, outcome = session.collect("a")
    assert time.monotonic() - start < 3
    assert outcome == "interrupted"
    assert outputs[-1]["ename"] == "KeyboardInterrupt"

    session.send("interrupt", "a")
    session.send("execute", "b", source="6 * 7")
    outputs, outcome = session.collect("b")
    assert outcome == "succeeded"
    assert outputs[0]["text"] == "42"


def test_compile_error_and_system_exit_leave_worker_usable(session: Session) -> None:
    for run, source, exception in [
        ("compile", "return 1", "SyntaxError"),
        ("exit", "raise SystemExit(5)", "SystemExit"),
    ]:
        session.send("execute", run, source=source)
        output, outcome = session.collect(run)
        assert outcome == "failed"
        assert output[0]["ename"] == exception

    session.send("execute", "next", source="42")
    output, outcome = session.collect("next")
    assert outcome == "succeeded"
    assert output[0]["text"] == "42"


@pytest.mark.skipif(importlib.util.find_spec("pandas") is None, reason="pandas is optional")
def test_pandas_table_bounds_and_duplicate_column_names(session: Session) -> None:
    session.send(
        "execute",
        "a",
        source="""import pandas as pd
frame = pd.DataFrame([[7, "é" * 3000, *range(40)]] * 110, columns=["v"] * 42)
frame""",
    )
    outputs, outcome = session.collect("a")
    assert outcome == "succeeded", outputs
    raw = outputs[0]["data"][TABLE_MIME]
    table = json.loads(raw)
    assert table["total_rows"] == 110
    assert table["total_columns"] == 42
    assert table["omitted_rows"] == 10
    assert table["omitted_columns"] == 10
    assert table["truncated_values"] == 100
    assert table["columns"][0] == {"name": "v", "dtype": "int64"}
    assert table["columns"][1]["name"] == "v"
    assert table["columns"][1]["dtype"] in {"object", "str"}
    assert len(table["rows"]) == 100
    assert table["rows"][0][0] == 7
    assert table["rows"][0][1].endswith("…")
    assert len(raw.encode("utf-8")) <= 256 * 1024


@pytest.mark.skipif(importlib.util.find_spec("polars") is None, reason="Polars is optional")
def test_polars_table_values_and_schema(session: Session) -> None:
    session.send("execute", "a", source="import polars as pl\npl.DataFrame({'flag': [True, None]})")
    outputs, outcome = session.collect("a")
    assert outcome == "succeeded"
    table = json.loads(outputs[0]["data"][TABLE_MIME])
    assert table["columns"] == [{"name": "flag", "dtype": "Boolean"}]
    assert table["rows"] == [[True], [None]]
    assert table["omitted_rows"] == 0


@pytest.mark.skipif(importlib.util.find_spec("matplotlib") is None, reason="Matplotlib is optional")
def test_display_matplotlib_figure_as_png(session: Session) -> None:
    session.send(
        "execute",
        "a",
        source="""from matplotlib.figure import Figure
fig = Figure()
fig.subplots().plot([1, 2], [3, 5])
display(fig)""",
    )
    outputs, outcome = session.collect("a")
    assert outcome == "succeeded"
    assert len(outputs) == 1
    data = outputs[0]["data"]
    assert "Figure" in data["text/plain"]
    assert base64.b64decode(data["image/png"], validate=True).startswith(b"\x89PNG\r\n\x1a\n")
