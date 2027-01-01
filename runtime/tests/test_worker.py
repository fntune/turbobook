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

from runtime.tests.worker_source import WORKER_SOURCE


SCRIPT = Path(__file__).parents[1] / "turbobook_runtime" / "worker.py"
TABLE_MIME = "application/vnd.turbobook.table+json"
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"


def _can_import(module_name: str) -> bool:
    if importlib.util.find_spec(module_name) is None:
        return False
    try:
        __import__(module_name)
    except Exception:
        return False
    return True


def _assert_ready(message: dict[str, Any]) -> None:
    assert message["event"] == "ready"
    assert message["version"] == 1
    assert isinstance(message["pid"], int) and message["pid"] > 0
    assert message["python_version"] == (
        f"{sys.version_info.major}.{sys.version_info.minor}.{sys.version_info.micro}"
    )
    assert isinstance(message["rss_bytes"], int) and message["rss_bytes"] > 0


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
    connection.settimeout(45)
    with subprocess.Popen(
        [sys.executable, "-u", "-c", WORKER_SOURCE, str(endpoint.fileno())],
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
            _assert_ready(client.read())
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


@pytest.mark.skipif(not _can_import("pandas"), reason="pandas is optional")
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
    # Cold runners may emit a one-time matplotlib font-cache notice on stderr.
    rich_outputs = [item for item in outputs if item.get("type") != "stderr"]
    assert len(rich_outputs) == 1
    data = rich_outputs[0]["data"]
    assert "Figure" in data["text/plain"]
    assert base64.b64decode(data["image/png"], validate=True).startswith(PNG_SIGNATURE)


def test_traceback_strips_worker_frames_for_runtime_and_syntax_errors(
    session: Session, tmp_path: Path
) -> None:
    # Runtime error inside a cell function
    session.send("execute", "runtime", source="def boom():\n    return 1 / 0\nboom()")
    outputs, outcome = session.collect("runtime")
    assert outcome == "failed"
    assert outputs[0]["ename"] == "ZeroDivisionError"
    joined = "".join(outputs[0]["traceback"])
    assert 'File "<cell>", line 3, in <module>' in joined
    assert 'File "<cell>", line 2, in boom' in joined
    assert "_execute" not in joined
    assert '"<string>"' not in joined
    assert "worker.py" not in joined

    # Runtime error in trailing evaluated expression
    session.send("execute", "expr", source="x = 1\nx / 0")
    outputs, outcome = session.collect("expr")
    assert outcome == "failed"
    assert outputs[0]["ename"] == "ZeroDivisionError"
    joined = "".join(outputs[0]["traceback"])
    assert 'File "<cell>", line 2, in <module>' in joined
    assert "_execute" not in joined
    assert '"<string>"' not in joined

    # Parser SyntaxError and compiler SyntaxError
    for run, source in [("parse-syntax", "def broken(:\n    pass"), ("compile-syntax", "return 1")]:
        session.send("execute", run, source=source)
        outputs, outcome = session.collect(run)
        assert outcome == "failed"
        assert outputs[0]["ename"] == "SyntaxError"
        joined = "".join(outputs[0]["traceback"])
        assert 'File "<cell>", line 1' in joined
        assert "Traceback (most recent call last):" not in joined
        assert "_execute" not in joined
        assert '"<string>"' not in joined
        assert "ast.py" not in joined
        assert "worker.py" not in joined

    # User-invoked eval() keeps its own <string> frame after <cell>
    session.send("execute", "user-eval", source='eval("1 / 0")')
    outputs, outcome = session.collect("user-eval")
    assert outcome == "failed"
    assert outputs[0]["ename"] == "ZeroDivisionError"
    joined = "".join(outputs[0]["traceback"])
    assert joined.index('File "<cell>"') < joined.index('File "<string>"')
    assert "_execute" not in joined

    # Direct script execution (non -c mode) also strips worker.py frames
    connection, endpoint = socket.socketpair()
    connection.settimeout(45)
    with subprocess.Popen(
        [sys.executable, "-u", str(SCRIPT), str(endpoint.fileno())],
        cwd=tmp_path,
        pass_fds=(endpoint.fileno(),),
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    ) as process:
        endpoint.close()
        direct = Session(connection)
        try:
            _assert_ready(direct.read())
            direct.send("execute", "direct-err", source="1 / 0")
            outputs, outcome = direct.collect("direct-err")
            assert outcome == "failed"
            joined = "".join(outputs[0]["traceback"])
            assert 'File "<cell>", line 1, in <module>' in joined
            assert "worker.py" not in joined
            assert "_execute" not in joined
        finally:
            direct.close()
            process.wait(timeout=3)


def test_repeated_interrupt_breaks_out_of_caught_keyboard_interrupt(session: Session) -> None:
    session.send(
        "execute",
        "caught-twice",
        source="""import sys, time
try:
    sys.stdout.write("started")
    time.sleep(25)
except KeyboardInterrupt:
    sys.stdout.write("caught-first")
    time.sleep(25)""",
    )
    assert session.read()["output"]["text"] == "started"

    start = time.monotonic()
    session.send("interrupt", "caught-twice")
    caught = session.read()
    assert caught["run"] == "caught-twice"
    assert caught["output"]["text"] == "caught-first"

    session.send("interrupt", "caught-twice")
    outputs, outcome = session.collect("caught-twice")
    assert time.monotonic() - start < 3
    assert outcome == "interrupted"
    assert outputs[-1]["ename"] == "KeyboardInterrupt"
    joined = "".join(outputs[-1]["traceback"])
    assert 'File "<cell>"' in joined
    assert "_execute" not in joined
    assert "_interrupt" not in joined
    assert '"<string>"' not in joined

    # Catching KeyboardInterrupt and finishing cleanly still reports interrupted
    session.send(
        "execute",
        "caught-clean",
        source="""import sys, time
try:
    sys.stdout.write("waiting")
    time.sleep(25)
except KeyboardInterrupt:
    sys.stdout.write("cleaned")""",
    )
    assert session.read()["output"]["text"] == "waiting"
    session.send("interrupt", "caught-clean")
    outputs, outcome = session.collect("caught-clean")
    assert outcome == "interrupted"
    assert [(item["type"], item["text"]) for item in outputs] == [("stdout", "cleaned")]

    # Subsequent run succeeds cleanly
    session.send("execute", "after", source="6 * 7")
    outputs, outcome = session.collect("after")
    assert outcome == "succeeded"
    assert outputs[0]["text"] == "42"


def test_matplotlib_is_not_imported_at_startup(session: Session) -> None:
    session.send(
        "execute",
        "check-lazy",
        source='import os, sys\n("matplotlib" in sys.modules, os.environ.get("MPLBACKEND"))',
    )
    outputs, outcome = session.collect("check-lazy")
    assert outcome == "succeeded"
    assert outputs[0]["text"] == "(False, 'Agg')"


@pytest.mark.skipif(importlib.util.find_spec("matplotlib") is None, reason="Matplotlib is optional")
def test_pyplot_auto_captures_open_figures_without_show(session: Session) -> None:
    session.send(
        "execute",
        "plot",
        source="""import matplotlib.pyplot as plt
plt.plot([1, 2, 3], [1, 4, 9])""",
    )
    outputs, outcome = session.collect("plot")
    assert outcome == "succeeded", outputs
    png_outputs = [item for item in outputs if "image/png" in item.get("data", {})]
    assert len(png_outputs) == 1
    assert base64.b64decode(png_outputs[0]["data"]["image/png"], validate=True).startswith(
        PNG_SIGNATURE
    )

    # Multiple open figures without plt.show() are all captured in order
    session.send(
        "execute",
        "two-plots",
        source="""plt.figure()
plt.plot([1, 2], [1, 2])
plt.title("One")
plt.figure()
plt.plot([1, 2], [2, 1])
plt.title("Two")
None""",
    )
    outputs, outcome = session.collect("two-plots")
    assert outcome == "succeeded", outputs
    png_outputs = [item for item in outputs if "image/png" in item.get("data", {})]
    assert len(png_outputs) == 2
    png_a = base64.b64decode(png_outputs[0]["data"]["image/png"], validate=True)
    png_b = base64.b64decode(png_outputs[1]["data"]["image/png"], validate=True)
    assert png_a.startswith(PNG_SIGNATURE)
    assert png_b.startswith(PNG_SIGNATURE)
    assert png_a != png_b

    # Next cell must not re-emit the already-closed figures
    session.send("execute", "next", source="42")
    outputs, outcome = session.collect("next")
    assert outcome == "succeeded"
    assert len(outputs) == 1
    assert outputs[0]["text"] == "42"
    assert "image/png" not in outputs[0].get("data", {})


@pytest.mark.skipif(importlib.util.find_spec("matplotlib") is None, reason="Matplotlib is optional")
def test_pyplot_show_emits_ordered_figures_and_supports_switch_backend(session: Session) -> None:
    session.send(
        "execute",
        "multi-show",
        source="""import sys
from matplotlib.pyplot import plot, show, switch_backend, title
sys.stdout.write("first")
plot([1, 2], [1, 2])
title("First plot")
show()
sys.stdout.write("second")
switch_backend("Agg")
plot([1, 2], [2, 1])
title("Second plot")
show(block=True)
_ = sys.stdout.write("third")""",
    )
    outputs, outcome = session.collect("multi-show")
    assert outcome == "succeeded", outputs
    assert [item["type"] for item in outputs] == [
        "stdout",
        "execute_result",
        "stdout",
        "execute_result",
        "stdout",
    ]
    assert outputs[0]["text"] == "first"
    assert outputs[2]["text"] == "second"
    assert outputs[4]["text"] == "third"
    png1 = base64.b64decode(outputs[1]["data"]["image/png"], validate=True)
    png2 = base64.b64decode(outputs[3]["data"]["image/png"], validate=True)
    assert png1.startswith(PNG_SIGNATURE)
    assert png2.startswith(PNG_SIGNATURE)
    assert png1 != png2


@pytest.mark.skipif(importlib.util.find_spec("matplotlib") is None, reason="Matplotlib is optional")
def test_pyplot_avoids_duplicate_capture_and_failed_cell_leak(session: Session) -> None:
    # Returning a pyplot Figure as final expression emits exactly once
    session.send(
        "execute",
        "return-fig",
        source="""import matplotlib.pyplot as plt
fig, ax = plt.subplots()
ax.plot([1, 2], [1, 2])
fig""",
    )
    outputs, outcome = session.collect("return-fig")
    assert outcome == "succeeded", outputs
    png_outputs = [item for item in outputs if "image/png" in item.get("data", {})]
    assert len(png_outputs) == 1
    assert base64.b64decode(png_outputs[0]["data"]["image/png"], validate=True).startswith(
        PNG_SIGNATURE
    )

    # Calling display(fig) on a pyplot Figure emits exactly once
    session.send(
        "execute",
        "display-fig",
        source="""fig, ax = plt.subplots()
ax.plot([1, 2], [2, 1])
display(fig)""",
    )
    outputs, outcome = session.collect("display-fig")
    assert outcome == "succeeded", outputs
    png_outputs = [item for item in outputs if "image/png" in item.get("data", {})]
    assert len(png_outputs) == 1

    # Calling display(fig) followed by plt.show() emits exactly once
    session.send(
        "execute",
        "display-then-show",
        source="""fig, ax = plt.subplots()
ax.plot([1, 2], [1, 3])
display(fig)
plt.show()""",
    )
    outputs, outcome = session.collect("display-then-show")
    assert outcome == "succeeded", outputs
    png_outputs = [item for item in outputs if "image/png" in item.get("data", {})]
    assert len(png_outputs) == 1

    # Failing after creating an open figure must not leak it into the next cell
    session.send(
        "execute",
        "fail-after-plot",
        source="""plt.plot([1, 2], [3, 4])
1 / 0""",
    )
    outputs, outcome = session.collect("fail-after-plot")
    assert outcome == "failed"
    assert all("image/png" not in item.get("data", {}) for item in outputs)

    session.send("execute", "clean-next", source="99")
    outputs, outcome = session.collect("clean-next")
    assert outcome == "succeeded"
    assert len(outputs) == 1
    assert outputs[0]["text"] == "99"
    assert "image/png" not in outputs[0].get("data", {})


@pytest.mark.skipif(not _can_import("pandas"), reason="pandas is optional")
@pytest.mark.parametrize(
    ("labels", "expected"),
    [
        ("['Baseline', 'Label smoothing']", ["Baseline", "Label smoothing"]),
        ("pd.RangeIndex(start=10, stop=12)", [10, 11]),
        ("pd.RangeIndex(2, name='epoch')", [0, 1]),
        ("pd.Index(['Baseline', 'Label smoothing'], name='loss')", ["Baseline", "Label smoothing"]),
    ],
)
def test_pandas_custom_index_visible_in_both_formats(
    session: Session, labels: str, expected: list[object],
) -> None:
    source = f"import pandas as pd\npd.DataFrame({{'loss': [0.3, 0.2]}}, index={labels})"
    session.send("execute", "comparison", source=source)
    outputs, outcome = session.collect("comparison")
    assert outcome == "succeeded", outputs
    data = outputs[0]["data"]
    table = json.loads(data[TABLE_MIME])
    assert table["total_columns"] == 2
    assert table["rows"] == [[expected[0], 0.3], [expected[1], 0.2]]
    assert f"{expected[0]} | 0.3" in data["text/plain"]
    assert f"{expected[1]} | 0.2" in data["text/plain"]


def test_colab_table_preserves_multilevel_index_and_bounds() -> None:
    from runtime.turbobook_runtime.tables import register_table_formatter

    pd = pytest.importorskip("pandas")
    shell = pytest.importorskip("IPython.core.interactiveshell").InteractiveShell()
    register_table_formatter(shell)
    index = pd.MultiIndex.from_tuples([("Baseline", 6), ("Label smoothing", 8)], names=["run", "epoch"])
    frame = pd.DataFrame([range(35), range(35)], index=index)
    data, _ = shell.display_formatter.format(frame)
    assert data[TABLE_MIME]["rows"][0][:3] == ["Baseline", 6, 0]
    assert data[TABLE_MIME]["columns"][1]["name"] == "epoch"
    assert data[TABLE_MIME]["omitted_columns"] == 5
    assert "Label smoothing" in data["text/plain"]
    assert frame.shape == (2, 35)


def test_inspect_vars_preserves_globals_handles_shadowed_str_and_sanitizes_surrogates(
    session: Session,
) -> None:
    import re

    source = (
        '_e = "my value"\n'
        "_m = 97\n"
        'str = "label"\n'
        "x = 42\n"
        'uni = "café 🚀"\n'
        'obj = type("X", (), {"__module__": chr(0xdcff), "__repr__": lambda self: "pre_" + chr(0xdcff)})()\n'
    )
    if _can_import("pandas"):
        source += 'import pandas as pd\ndf = pd.DataFrame([[1, 2]], columns=pd.Index(["ok", f"col_{chr(0xdcff)}"], dtype=object))\n'
    session.send("execute", "setup-edge", source=source)
    _outputs, outcome = session.collect("setup-edge")
    assert outcome == "succeeded", _outputs

    session.connection.sendall(
        (json.dumps({"command": "inspect_vars", "request_id": "v-edge"}) + "\n").encode("utf-8")
    )
    raw = session.reader.readline()
    assert raw, "worker disconnected"
    raw_text = raw.decode("utf-8")
    assert re.search(r"\\u[dD][89a-fA-F][0-9a-fA-F]{2}", raw_text) is None, raw_text
    ev = json.loads(raw_text)
    assert ev["event"] == "variables" and ev["request_id"] == "v-edge"
    by_name = {v["name"]: v for v in ev["variables"]}
    assert by_name["x"]["preview"] == "42"
    assert by_name["str"]["type_name"] == "str" and by_name["str"]["preview"] == "'label'"
    assert by_name["uni"]["preview"] == "'café 🚀'"
    assert by_name["obj"]["type_name"] == "X"
    assert chr(0xDCFF) not in (by_name["obj"]["module"] or "")
    assert chr(0xDCFF) not in by_name["obj"]["preview"]
    if _can_import("pandas"):
        assert "df" in by_name and len(by_name["df"]["columns"]) == 2
        assert by_name["df"]["columns"][0][0] == "ok"
        assert chr(0xDCFF) not in by_name["df"]["columns"][1][0]

    # Notebook globals _e and _m remain completely untouched.
    session.send("execute", "check-globals", source="(_e, _m)")
    outputs, outcome = session.collect("check-globals")
    assert outcome == "succeeded"
    assert outputs[0]["text"] == "('my value', 97)"


def test_expired_inspections_queued_during_input_never_execute_user_code_or_sql(
    session: Session, tmp_path: Path,
) -> None:
    import sqlite3

    db_path = tmp_path / "spy.sqlite"
    with sqlite3.connect(db_path) as con:
        con.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT)")
        con.commit()
    sqlite_conn = {"id": "spy-db", "type": "sqlite", "path": str(db_path)}

    def send_raw(payload: dict[str, Any]) -> None:
        session.connection.sendall((json.dumps(payload) + "\n").encode("utf-8"))

    # Set up spy object tracking __repr__ and __dir__ calls.
    session.send(
        "execute",
        "setup-spy",
        source=(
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
    outputs, outcome = session.collect("setup-spy")
    assert outcome == "succeeded", outputs

    # Block cell on input().
    session.send("execute", "wait-input", source="answer = input('name: ')")
    ev = session.read()
    assert ev["event"] == "stdin_request" and ev["run"] == "wait-input"

    # Zero-timeout inspection expires immediately even while cell is blocked on input().
    send_raw({"command": "inspect_vars", "request_id": "v-zero", "timeout_ms": 0})
    z_ev = session.read()
    assert z_ev == {"event": "variables", "request_id": "v-zero", "variables": []}

    # Queue inspect_vars, complete, and introspect_schema with timeout_ms=40 while blocked on input().
    send_raw({"command": "inspect_vars", "request_id": "v-40", "timeout_ms": 40})
    send_raw({"command": "complete", "request_id": "c-40", "code": "spy.", "line": 0, "col": 4, "timeout_ms": 40})
    send_raw({"command": "introspect_schema", "request_id": "s-40", "connection": sqlite_conn, "timeout_ms": 40})

    # Wait 250ms (well past 40ms deadline), then release input().
    time.sleep(0.25)
    send_raw({"command": "stdin_reply", "run": "wait-input", "text": "Alice"})

    got: dict[str, dict[str, Any]] = {}
    finished = False
    while not finished or len(got) < 3:
        msg = session.read()
        if msg["event"] == "finished" and msg.get("run") == "wait-input":
            assert msg["outcome"] == "succeeded"
            finished = True
        elif msg.get("request_id") in ("v-40", "c-40", "s-40"):
            got[msg["request_id"]] = msg

    assert got["v-40"] == {"event": "variables", "request_id": "v-40", "variables": []}
    assert got["c-40"] == {"event": "completions", "request_id": "c-40", "items": []}
    assert got["s-40"]["event"] == "schema" and got["s-40"]["request_id"] == "s-40"
    assert got["s-40"]["tables"] == [] and "timed out" in got["s-40"].get("error", "").lower()

    # Verify ZERO __repr__ and ZERO __dir__ calls ran for expired requests!
    session.send("execute", "check-counters", source="(answer, repr_hits, dir_hits)")
    outputs, outcome = session.collect("check-counters")
    assert outcome == "succeeded", outputs
    assert outputs[0]["text"] == "('Alice', 0, 0)"

    # Verify fresh non-expired inspections still work cleanly right afterward!
    send_raw({"command": "inspect_vars", "request_id": "v-ok", "timeout_ms": 5000})
    v_ok = session.read()
    assert v_ok["event"] == "variables" and v_ok["request_id"] == "v-ok"
    assert any(v["name"] == "spy" for v in v_ok["variables"])

    send_raw({"command": "complete", "request_id": "c-ok", "code": "spy.", "line": 0, "col": 4, "timeout_ms": 5000})
    c_ok = session.read()
    assert c_ok["event"] == "completions" and c_ok["request_id"] == "c-ok"
    assert any(item["label"] == "alpha_attr" for item in c_ok["items"])

    send_raw({"command": "introspect_schema", "request_id": "s-ok", "connection": sqlite_conn, "timeout_ms": 5000})
    s_ok = session.read()
    assert s_ok["event"] == "schema" and s_ok["request_id"] == "s-ok"
    assert [t["table"] for t in s_ok["tables"]] == ["items"]


def test_worker_deadline_offset_ms_clamps_expired_and_past_offsets(
    session: Session, tmp_path: Path,
) -> None:
    import sqlite3

    db_path = tmp_path / "offset.sqlite"
    with sqlite3.connect(db_path) as con:
        con.execute("CREATE TABLE items (id INTEGER PRIMARY KEY)")
        con.commit()
    sqlite_conn = {"id": "off-db", "type": "sqlite", "path": str(db_path)}

    def send_raw(payload: dict[str, Any]) -> None:
        session.connection.sendall((json.dumps(payload) + "\n").encode("utf-8"))

    session.send(
        "execute",
        "setup",
        source=(
            "hits = []\n"
            "class Spy:\n"
            "    def __repr__(self):\n"
            "        hits.append('repr'); return 's'\n"
            "    def __dir__(self):\n"
            "        hits.append('dir'); return ['ok_attr']\n"
            "spy = Spy()\n"
        ),
    )
    _, outcome = session.collect("setup")
    assert outcome == "succeeded"

    # Wait 80ms after startup so deadline_offset_ms=10 is strictly in the past relative to ready t0.
    time.sleep(0.08)

    # Even with generous timeout_ms=5000, non-positive, extreme finite negative (-1e308,
    # -sys.float_info.max), or already-elapsed deadline_offset_ms MUST expire immediately
    # without executing user code or SQLite introspection.
    for suffix, offset in (
        ("zero", 0),
        ("neg", -25),
        ("neg-1e308", -1e308),
        ("neg-fmax", -sys.float_info.max),
        ("past", 10),
    ):
        send_raw({"command": "inspect_vars", "request_id": f"v-{suffix}", "timeout_ms": 5000, "deadline_offset_ms": offset})
        assert session.read() == {"event": "variables", "request_id": f"v-{suffix}", "variables": []}

        send_raw({"command": "complete", "request_id": f"c-{suffix}", "code": "spy.", "line": 0, "col": 4, "timeout_ms": 5000, "deadline_offset_ms": offset})
        assert session.read() == {"event": "completions", "request_id": f"c-{suffix}", "items": []}

        send_raw({"command": "introspect_schema", "request_id": f"s-{suffix}", "connection": sqlite_conn, "timeout_ms": 5000, "deadline_offset_ms": offset})
        s_ev = session.read()
        assert s_ev["event"] == "schema" and s_ev["request_id"] == f"s-{suffix}"
        assert s_ev["tables"] == [] and "timed out" in s_ev.get("error", "").lower()

    session.send("execute", "check", source="hits")
    outputs, outcome = session.collect("check")
    assert outcome == "succeeded" and outputs[0]["text"] == "[]"


def test_worker_direct_host_anchored_deadline_offset_384k_stdin_reply_cpu_work(
    tmp_path: Path,
) -> None:
    import sqlite3
    from worker_source import WORKER_SOURCE

    db_path = tmp_path / "astra_direct.sqlite"
    with sqlite3.connect(db_path) as con:
        con.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT)")
        con.commit()
    sqlite_conn = {"id": "direct-spy-db", "type": "sqlite", "path": str(db_path)}

    # Unit check invalid / non-finite deadline_offset_ms values on worker._insp_dl.
    from runtime.turbobook_runtime import worker as worker_mod

    t0 = time.monotonic() - 1.0
    for bad in (True, False, None, "10", float("nan"), float("inf"), float("-inf"), 10**400, -(10**400)):
        dl = worker_mod._insp_dl({"timeout_ms": 500, "deadline_offset_ms": bad}, 8.0, t0)
        assert dl > time.monotonic() + 0.35
    for expired in (0, -1, -250.5, -1e308, -sys.float_info.max):
        dl = worker_mod._insp_dl({"timeout_ms": 5000, "deadline_offset_ms": expired}, 8.0, t0)
        assert dl <= time.monotonic()
        dl_t = worker_mod._insp_dl({"timeout_ms": expired}, 8.0, t0)
        assert dl_t <= time.monotonic()
    dl_fmax = worker_mod._insp_dl({"timeout_ms": 500, "deadline_offset_ms": sys.float_info.max}, 8.0, t0)
    assert dl_fmax > time.monotonic() + 0.35

    host_end, child_end = socket.socketpair()
    host_end.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 16384)
    child_end.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 16384)
    host_end.settimeout(15.0)

    proc = subprocess.Popen(
        [sys.executable, "-u", "-c", WORKER_SOURCE, str(child_end.fileno())],
        cwd=tmp_path,
        pass_fds=(child_end.fileno(),),
        stdin=subprocess.DEVNULL,
        start_new_session=True,
    )
    child_end.close()
    reader = host_end.makefile("rb")
    try:
        def encode(msg: dict[str, Any]) -> bytes:
            return (json.dumps(msg, separators=(",", ":")) + "\n").encode("utf-8")

        def send_msg(msg: dict[str, Any]) -> None:
            host_end.sendall(encode(msg))

        def recv_msg() -> dict[str, Any]:
            line = reader.readline()
            assert line, "direct worker disconnected"
            return json.loads(line.decode("utf-8"))

        def run_cell(run: str, source: str) -> tuple[list[dict[str, Any]], str]:
            send_msg({"command": "execute", "run": run, "source": source})
            outs: list[dict[str, Any]] = []
            while True:
                ev = recv_msg()
                assert ev.get("run") == run, ev
                if ev["event"] == "finished":
                    return outs, ev["outcome"]
                assert ev["event"] == "output", ev
                outs.append(ev["output"])

        ready = recv_msg()
        assert ready["event"] == "ready", ready
        host_ready_at = time.monotonic()

        outs, outcome = run_cell(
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

        big_reply = "B" * (384 * 1024)

        # Round 1: Block on input(), run ~320ms CPU sum(range(...)), push 384 KiB stdin_reply
        # + 3 inspections (timeout_ms=120 + host-anchored deadline_offset_ms) over 16 KiB SNDBUF.
        send_msg(
            {
                "command": "execute",
                "run": "d-cpu",
                "source": (
                    "answer = input('prompt: ')\n"
                    "_end = time.monotonic() + 0.32\n"
                    "_acc = 0\n"
                    "while time.monotonic() < _end:\n"
                    "    _acc += sum(range(2_000_000))\n"
                ),
            }
        )
        ev = recv_msg()
        assert ev["event"] == "stdin_request" and ev["run"] == "d-cpu"

        dl1 = time.monotonic() + 0.12
        off1 = round((dl1 - host_ready_at) * 1000.0, 3)
        host_end.sendall(
            encode({"command": "stdin_reply", "run": "d-cpu", "text": big_reply})
            + encode({"command": "inspect_vars", "request_id": "d1-v", "timeout_ms": 120, "deadline_offset_ms": off1})
            + encode({"command": "complete", "request_id": "d1-c", "code": "spy.", "line": 0, "col": 4, "timeout_ms": 120, "deadline_offset_ms": off1})
            + encode({"command": "introspect_schema", "request_id": "d1-s", "connection": sqlite_conn, "timeout_ms": 120, "deadline_offset_ms": off1})
        )

        got1: dict[str, dict[str, Any]] = {}
        fin1 = False
        while not fin1 or len(got1) < 3:
            msg = recv_msg()
            if msg["event"] == "finished" and msg.get("run") == "d-cpu":
                assert msg["outcome"] == "succeeded"
                fin1 = True
            elif msg.get("request_id") in ("d1-v", "d1-c", "d1-s"):
                got1[msg["request_id"]] = msg

        assert got1["d1-v"] == {"event": "variables", "request_id": "d1-v", "variables": []}
        assert got1["d1-c"] == {"event": "completions", "request_id": "d1-c", "items": []}
        assert got1["d1-s"]["event"] == "schema" and got1["d1-s"]["tables"] == []
        assert "timed out" in got1["d1-s"].get("error", "").lower()

        outs, outcome = run_cell("chk-1", "(len(answer), repr_hits, dir_hits, sql_hits)")
        assert outcome == "succeeded" and outs[0]["text"] == f"({384 * 1024}, 0, 0, 0)"

        # Round 2: Slow-drained 384 KiB stdin_reply (~170ms across 16 KiB buffer) + short CPU
        # sum(range(100_000)): direct worker honors host-anchored deadline_offset_ms and expires
        # all 3 inspections even though timeout_ms=120 alone would have let them run!
        send_msg(
            {
                "command": "execute",
                "run": "d-stall",
                "source": "answer2 = input('prompt2: ')\n_acc2 = sum(range(100_000))\n",
            }
        )
        ev2 = recv_msg()
        assert ev2["event"] == "stdin_request" and ev2["run"] == "d-stall"

        dl2 = time.monotonic() + 0.12
        off2 = round((dl2 - host_ready_at) * 1000.0, 3)
        reply_bytes = encode({"command": "stdin_reply", "run": "d-stall", "text": big_reply})
        for i in range(0, len(reply_bytes), 16384):
            host_end.sendall(reply_bytes[i : i + 16384])
            if i == 0:
                time.sleep(0.17)
        host_end.sendall(
            encode({"command": "inspect_vars", "request_id": "d2-v", "timeout_ms": 120, "deadline_offset_ms": off2})
            + encode({"command": "complete", "request_id": "d2-c", "code": "spy.", "line": 0, "col": 4, "timeout_ms": 120, "deadline_offset_ms": off2})
            + encode({"command": "introspect_schema", "request_id": "d2-s", "connection": sqlite_conn, "timeout_ms": 120, "deadline_offset_ms": off2})
        )

        got2: dict[str, dict[str, Any]] = {}
        fin2 = False
        while not fin2 or len(got2) < 3:
            msg = recv_msg()
            if msg["event"] == "finished" and msg.get("run") == "d-stall":
                assert msg["outcome"] == "succeeded"
                fin2 = True
            elif msg.get("request_id") in ("d2-v", "d2-c", "d2-s"):
                got2[msg["request_id"]] = msg

        assert got2["d2-v"] == {"event": "variables", "request_id": "d2-v", "variables": []}
        assert got2["d2-c"] == {"event": "completions", "request_id": "d2-c", "items": []}
        assert got2["d2-s"]["event"] == "schema" and got2["d2-s"]["tables"] == []
        assert "timed out" in got2["d2-s"].get("error", "").lower()

        outs, outcome = run_cell("chk-2", "(len(answer2), repr_hits, dir_hits, sql_hits)")
        assert outcome == "succeeded" and outs[0]["text"] == f"({384 * 1024}, 0, 0, 0)"

        # Fresh non-expired inspections still execute and trigger all 3 spies.
        ok_off = round((time.monotonic() + 5.0 - host_ready_at) * 1000.0, 3)
        send_msg({"command": "inspect_vars", "request_id": "d-ok-v", "timeout_ms": 5000, "deadline_offset_ms": ok_off})
        assert any(v["name"] == "spy" for v in recv_msg()["variables"])
        send_msg({"command": "complete", "request_id": "d-ok-c", "code": "spy.", "line": 0, "col": 4, "timeout_ms": 5000, "deadline_offset_ms": ok_off})
        assert any(i["label"] == "alpha_attr" for i in recv_msg()["items"])
        send_msg({"command": "introspect_schema", "request_id": "d-ok-s", "connection": sqlite_conn, "timeout_ms": 5000, "deadline_offset_ms": ok_off})
        assert [t["table"] for t in recv_msg()["tables"]] == ["items"]

        outs, outcome = run_cell("chk-3", "(repr_hits >= 1, dir_hits >= 1, sql_hits >= 1)")
        assert outcome == "succeeded" and outs[0]["text"] == "(True, True, True)"
    finally:
        reader.close()
        host_end.close()
        proc.kill()
        proc.wait(timeout=5.0)


def test_tables_scalar_handles_decimal_bytearray_and_memoryview() -> None:
    import decimal
    from runtime.turbobook_runtime import tables

    assert tables._scalar(decimal.Decimal("123.45")) == ("123.45", False)
    assert tables._scalar(bytearray(b"\xde\xad")) == ("b'\\xde\\xad'", False)
    assert tables._scalar(memoryview(b"hello")) == ("b'hello'", False)
    val, truncated = tables._scalar(bytearray(b"x" * 512))
    assert truncated is True and isinstance(val, str) and val.startswith("b'")
