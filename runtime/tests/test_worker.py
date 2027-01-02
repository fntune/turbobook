"""Unit and protocol tests for the embedded local Python worker."""

import base64
import decimal
import importlib.util
import json
from pathlib import Path
import re
import time
from typing import Any

import pytest

from runtime.tests.conftest import (
    PNG_SIGNATURE,
    TABLE_MIME,
    WORKER_SCRIPT,
    JsonLineClient,
    assert_deadline_helper_edge_cases,
    can_import,
    make_spy_cell_source,
    make_sqlite_db,
    run_384k_host_deadline_scenario,
    spawn_local_worker,
)


def test_streams_in_order_before_run_completes(local_worker: JsonLineClient, tmp_path: Path) -> None:
    local_worker.execute(
        "a",
        """import sys, time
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
    initial = local_worker.recv()
    assert initial["run"] == "a" and initial["output"]["text"] == "first"
    (tmp_path / "continue").touch()
    output, outcome, _ = local_worker.collect("a")
    assert outcome == "succeeded"
    assert [(item["type"], item["text"]) for item in output] == [
        ("stderr", "second"),
        ("stdout", "third"),
        ("execute_result", "42"),
    ]
    assert local_worker.exec_ok("b", "x + 2")[0]["text"] == "43"


def test_interrupt_targets_only_the_requested_run(local_worker: JsonLineClient) -> None:
    local_worker.execute("a", "import time, sys\nsys.stdout.write('started')\ntime.sleep(25)")
    assert local_worker.recv()["output"]["text"] == "started"
    start = time.monotonic()
    local_worker.request("interrupt", run="a")
    outputs, outcome, _ = local_worker.collect("a")
    assert time.monotonic() - start < 3
    assert outcome == "interrupted" and outputs[-1]["ename"] == "KeyboardInterrupt"

    local_worker.request("interrupt", run="a")
    assert local_worker.exec_ok("b", "6 * 7")[0]["text"] == "42"


def test_compile_error_and_system_exit_leave_worker_usable(local_worker: JsonLineClient) -> None:
    for run, source, exception in [
        ("compile", "return 1", "SyntaxError"),
        ("exit", "raise SystemExit(5)", "SystemExit"),
    ]:
        output, outcome = local_worker.run(run, source)
        assert outcome == "failed" and output[0]["ename"] == exception

    assert local_worker.exec_ok("next", "42")[0]["text"] == "42"


@pytest.mark.skipif(not can_import("pandas"), reason="pandas is optional")
def test_pandas_table_bounds_and_duplicate_column_names(local_worker: JsonLineClient) -> None:
    outputs = local_worker.exec_ok(
        "a",
        """import pandas as pd
frame = pd.DataFrame([[7, "é" * 3000, *range(40)]] * 110, columns=["v"] * 42)
frame""",
    )
    raw = outputs[0]["data"][TABLE_MIME]
    table = json.loads(raw)
    assert (table["total_rows"], table["total_columns"]) == (110, 42)
    assert (table["omitted_rows"], table["omitted_columns"], table["truncated_values"]) == (10, 10, 100)
    assert table["columns"][0] == {"name": "v", "dtype": "int64"}
    assert table["columns"][1]["name"] == "v" and table["columns"][1]["dtype"] in {"object", "str"}
    assert len(table["rows"]) == 100
    assert table["rows"][0][0] == 7 and table["rows"][0][1].endswith("…")
    assert len(raw.encode("utf-8")) <= 256 * 1024


@pytest.mark.skipif(importlib.util.find_spec("polars") is None, reason="Polars is optional")
def test_polars_table_values_and_schema(local_worker: JsonLineClient) -> None:
    outputs = local_worker.exec_ok("a", "import polars as pl\npl.DataFrame({'flag': [True, None]})")
    table = json.loads(outputs[0]["data"][TABLE_MIME])
    assert table["columns"] == [{"name": "flag", "dtype": "Boolean"}]
    assert table["rows"] == [[True], [None]] and table["omitted_rows"] == 0


@pytest.mark.skipif(importlib.util.find_spec("matplotlib") is None, reason="Matplotlib is optional")
def test_display_matplotlib_figure_as_png(local_worker: JsonLineClient) -> None:
    outputs = local_worker.exec_ok(
        "a",
        """from matplotlib.figure import Figure
fig = Figure()
fig.subplots().plot([1, 2], [3, 5])
display(fig)""",
    )
    # Cold runners may emit a one-time matplotlib font-cache notice on stderr.
    rich_outputs = [item for item in outputs if item.get("type") != "stderr"]
    assert len(rich_outputs) == 1
    data = rich_outputs[0]["data"]
    assert "Figure" in data["text/plain"]
    assert base64.b64decode(data["image/png"], validate=True).startswith(PNG_SIGNATURE)


def test_traceback_strips_worker_frames_for_runtime_and_syntax_errors(
    local_worker: JsonLineClient, tmp_path: Path,
) -> None:
    for run, source, ename, required, forbidden in [
        (
            "runtime",
            "def boom():\n    return 1 / 0\nboom()",
            "ZeroDivisionError",
            ['File "<cell>", line 3, in <module>', 'File "<cell>", line 2, in boom'],
            ["_execute", '"<string>"', "worker.py"],
        ),
        (
            "expr",
            "x = 1\nx / 0",
            "ZeroDivisionError",
            ['File "<cell>", line 2, in <module>'],
            ["_execute", '"<string>"'],
        ),
        (
            "parse-syntax",
            "def broken(:\n    pass",
            "SyntaxError",
            ['File "<cell>", line 1'],
            ["Traceback (most recent call last):", "_execute", '"<string>"', "ast.py", "worker.py"],
        ),
        (
            "compile-syntax",
            "return 1",
            "SyntaxError",
            ['File "<cell>", line 1'],
            ["Traceback (most recent call last):", "_execute", '"<string>"', "ast.py", "worker.py"],
        ),
    ]:
        outputs, outcome = local_worker.run(run, source)
        assert outcome == "failed" and outputs[0]["ename"] == ename
        joined = "".join(outputs[0]["traceback"])
        for needle in required:
            assert needle in joined
        for needle in forbidden:
            assert needle not in joined

    # User-invoked eval() keeps its own <string> frame after <cell>.
    outputs, outcome = local_worker.run("user-eval", 'eval("1 / 0")')
    assert outcome == "failed" and outputs[0]["ename"] == "ZeroDivisionError"
    joined = "".join(outputs[0]["traceback"])
    assert joined.index('File "<cell>"') < joined.index('File "<string>"')
    assert "_execute" not in joined

    # Direct script execution (non -c mode) also strips worker.py frames.
    with spawn_local_worker(tmp_path, script=str(WORKER_SCRIPT), check_ready_meta=True, wait_timeout=3.0) as direct:
        outputs, outcome = direct.run("direct-err", "1 / 0")
        assert outcome == "failed"
        joined = "".join(outputs[0]["traceback"])
        assert 'File "<cell>", line 1, in <module>' in joined
        assert "worker.py" not in joined and "_execute" not in joined


def test_repeated_interrupt_breaks_out_of_caught_keyboard_interrupt(local_worker: JsonLineClient) -> None:
    local_worker.execute(
        "caught-twice",
        """import sys, time
try:
    sys.stdout.write("started")
    time.sleep(25)
except KeyboardInterrupt:
    sys.stdout.write("caught-first")
    time.sleep(25)""",
    )
    assert local_worker.recv()["output"]["text"] == "started"

    start = time.monotonic()
    local_worker.request("interrupt", run="caught-twice")
    caught = local_worker.recv()
    assert caught["run"] == "caught-twice" and caught["output"]["text"] == "caught-first"

    local_worker.request("interrupt", run="caught-twice")
    outputs, outcome, _ = local_worker.collect("caught-twice")
    assert time.monotonic() - start < 3
    assert outcome == "interrupted" and outputs[-1]["ename"] == "KeyboardInterrupt"
    joined = "".join(outputs[-1]["traceback"])
    assert 'File "<cell>"' in joined
    assert all(tok not in joined for tok in ("_execute", "_interrupt", '"<string>"'))

    # Catching KeyboardInterrupt and finishing cleanly still reports interrupted.
    local_worker.execute(
        "caught-clean",
        """import sys, time
try:
    sys.stdout.write("waiting")
    time.sleep(25)
except KeyboardInterrupt:
    sys.stdout.write("cleaned")""",
    )
    assert local_worker.recv()["output"]["text"] == "waiting"
    local_worker.request("interrupt", run="caught-clean")
    outputs, outcome, _ = local_worker.collect("caught-clean")
    assert outcome == "interrupted"
    assert [(item["type"], item["text"]) for item in outputs] == [("stdout", "cleaned")]
    assert local_worker.exec_ok("after", "6 * 7")[0]["text"] == "42"


def test_matplotlib_is_not_imported_at_startup(local_worker: JsonLineClient) -> None:
    outputs = local_worker.exec_ok(
        "check-lazy", 'import os, sys\n("matplotlib" in sys.modules, os.environ.get("MPLBACKEND"))',
    )
    assert outputs[0]["text"] == "(False, 'Agg')"


@pytest.mark.skipif(importlib.util.find_spec("matplotlib") is None, reason="Matplotlib is optional")
def test_pyplot_auto_captures_open_figures_without_show(local_worker: JsonLineClient) -> None:
    outputs = local_worker.exec_ok("plot", "import matplotlib.pyplot as plt\nplt.plot([1, 2, 3], [1, 4, 9])")
    pngs = [base64.b64decode(o["data"]["image/png"], validate=True) for o in outputs if "image/png" in o.get("data", {})]
    assert len(pngs) == 1 and pngs[0].startswith(PNG_SIGNATURE)

    outputs = local_worker.exec_ok(
        "two-plots",
        'plt.figure()\nplt.plot([1, 2], [1, 2])\nplt.title("One")\n'
        'plt.figure()\nplt.plot([1, 2], [2, 1])\nplt.title("Two")\nNone',
    )
    pngs = [base64.b64decode(o["data"]["image/png"], validate=True) for o in outputs if "image/png" in o.get("data", {})]
    assert len(pngs) == 2 and all(p.startswith(PNG_SIGNATURE) for p in pngs) and pngs[0] != pngs[1]

    # Next cell must not re-emit already-closed figures.
    outputs = local_worker.exec_ok("next", "42")
    assert len(outputs) == 1 and outputs[0]["text"] == "42" and "image/png" not in outputs[0].get("data", {})


@pytest.mark.skipif(importlib.util.find_spec("matplotlib") is None, reason="Matplotlib is optional")
def test_pyplot_show_emits_ordered_figures_and_supports_switch_backend(local_worker: JsonLineClient) -> None:
    outputs = local_worker.exec_ok(
        "multi-show",
        """import sys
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
    assert [item["type"] for item in outputs] == ["stdout", "execute_result", "stdout", "execute_result", "stdout"]
    assert (outputs[0]["text"], outputs[2]["text"], outputs[4]["text"]) == ("first", "second", "third")
    png1 = base64.b64decode(outputs[1]["data"]["image/png"], validate=True)
    png2 = base64.b64decode(outputs[3]["data"]["image/png"], validate=True)
    assert png1.startswith(PNG_SIGNATURE) and png2.startswith(PNG_SIGNATURE) and png1 != png2


@pytest.mark.skipif(importlib.util.find_spec("matplotlib") is None, reason="Matplotlib is optional")
def test_pyplot_avoids_duplicate_capture_and_failed_cell_leak(local_worker: JsonLineClient) -> None:
    for run, source in [
        ("return-fig", "import matplotlib.pyplot as plt\nfig, ax = plt.subplots()\nax.plot([1, 2], [1, 2])\nfig"),
        ("display-fig", "fig, ax = plt.subplots()\nax.plot([1, 2], [2, 1])\ndisplay(fig)"),
        ("display-then-show", "fig, ax = plt.subplots()\nax.plot([1, 2], [1, 3])\ndisplay(fig)\nplt.show()"),
    ]:
        outputs = local_worker.exec_ok(run, source)
        pngs = [o for o in outputs if "image/png" in o.get("data", {})]
        assert len(pngs) == 1
        assert base64.b64decode(pngs[0]["data"]["image/png"], validate=True).startswith(PNG_SIGNATURE)

    outputs, outcome = local_worker.run("fail-after-plot", "plt.plot([1, 2], [3, 4])\n1 / 0")
    assert outcome == "failed" and all("image/png" not in o.get("data", {}) for o in outputs)

    outputs = local_worker.exec_ok("clean-next", "99")
    assert len(outputs) == 1 and outputs[0]["text"] == "99" and "image/png" not in outputs[0].get("data", {})


@pytest.mark.skipif(not can_import("pandas"), reason="pandas is optional")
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
    local_worker: JsonLineClient, labels: str, expected: list[object],
) -> None:
    outputs = local_worker.exec_ok(
        "comparison", f"import pandas as pd\npd.DataFrame({{'loss': [0.3, 0.2]}}, index={labels})",
    )
    data = outputs[0]["data"]
    table = json.loads(data[TABLE_MIME])
    assert table["total_columns"] == 2
    assert table["rows"] == [[expected[0], 0.3], [expected[1], 0.2]]
    assert f"{expected[0]} | 0.3" in data["text/plain"]
    assert f"{expected[1]} | 0.2" in data["text/plain"]


def test_colab_table_formatter_preserves_multilevel_pandas_and_polars() -> None:
    from runtime.turbobook_runtime.tables import register_table_formatter

    pd = pytest.importorskip("pandas")
    pl = pytest.importorskip("polars")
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

    pl_data, _ = shell.display_formatter.format(pl.DataFrame({"city": ["NYC", "SF"], "temp": [22.5, 18.0]}))
    assert pl_data[TABLE_MIME]["columns"] == [
        {"name": "city", "dtype": "String"},
        {"name": "temp", "dtype": "Float64"},
    ]
    assert pl_data[TABLE_MIME]["rows"] == [["NYC", 22.5], ["SF", 18.0]]


def test_inspect_vars_preserves_globals_handles_shadowed_str_and_sanitizes_surrogates(
    local_worker: JsonLineClient,
) -> None:
    source = (
        '_e = "my value"\n_m = 97\nstr = "label"\nx = 42\nuni = "café 🚀"\n'
        'obj = type("X", (), {"__module__": chr(0xdcff), "__repr__": lambda self: "pre_" + chr(0xdcff)})()\n'
    )
    if can_import("pandas"):
        source += 'import pandas as pd\ndf = pd.DataFrame([[1, 2]], columns=pd.Index(["ok", f"col_{chr(0xdcff)}"], dtype=object))\n'
    local_worker.exec_ok("setup-edge", source)

    local_worker.request("inspect_vars", request_id="v-edge")
    raw_text = local_worker.recv_raw().decode("utf-8")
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
    if can_import("pandas"):
        assert by_name["df"]["columns"][0][0] == "ok"
        assert chr(0xDCFF) not in by_name["df"]["columns"][1][0]

    assert local_worker.exec_ok("check-globals", "(_e, _m)")[0]["text"] == "('my value', 97)"


def test_expired_inspections_queued_during_input_never_execute_user_code_or_sql(
    local_worker: JsonLineClient, tmp_path: Path,
) -> None:
    _, sqlite_conn = make_sqlite_db(tmp_path)
    local_worker.exec_ok("setup-spy", make_spy_cell_source())

    local_worker.execute("wait-input", "answer = input('name: ')")
    ev = local_worker.recv()
    assert ev["event"] == "stdin_request" and ev["run"] == "wait-input"

    # Zero-timeout inspection expires immediately while blocked on input().
    local_worker.request("inspect_vars", request_id="v-zero", timeout_ms=0)
    assert local_worker.recv() == {"event": "variables", "request_id": "v-zero", "variables": []}

    local_worker.request("inspect_vars", request_id="v-40", timeout_ms=40)
    local_worker.request("complete", request_id="c-40", code="spy.", line=0, col=4, timeout_ms=40)
    local_worker.request("introspect_schema", request_id="s-40", connection=sqlite_conn, timeout_ms=40)

    time.sleep(0.25)
    local_worker.request("stdin_reply", run="wait-input", text="Alice")

    got: dict[str, dict[str, Any]] = {}
    finished = False
    while not finished or len(got) < 3:
        msg = local_worker.recv()
        if msg["event"] == "finished" and msg.get("run") == "wait-input":
            assert msg["outcome"] == "succeeded"
            finished = True
        elif msg.get("request_id") in ("v-40", "c-40", "s-40"):
            got[msg["request_id"]] = msg

    assert got["v-40"] == {"event": "variables", "request_id": "v-40", "variables": []}
    assert got["c-40"] == {"event": "completions", "request_id": "c-40", "items": []}
    assert got["s-40"]["event"] == "schema" and got["s-40"]["tables"] == []
    assert "timed out" in got["s-40"].get("error", "").lower()
    assert local_worker.exec_ok("check-counters", "(answer, repr_hits, dir_hits)")[0]["text"] == "('Alice', 0, 0)"

    # Fresh non-expired inspections still succeed cleanly right afterward.
    local_worker.request("inspect_vars", request_id="v-ok", timeout_ms=5000)
    assert any(v["name"] == "spy" for v in local_worker.recv()["variables"])
    local_worker.request("complete", request_id="c-ok", code="spy.", line=0, col=4, timeout_ms=5000)
    assert any(item["label"] == "alpha_attr" for item in local_worker.recv()["items"])
    local_worker.request("introspect_schema", request_id="s-ok", connection=sqlite_conn, timeout_ms=5000)
    assert [t["table"] for t in local_worker.recv()["tables"]] == ["items"]


def test_worker_direct_host_anchored_deadline_offset_384k_stdin_reply_cpu_work(
    tmp_path: Path,
) -> None:
    from runtime.turbobook_runtime import worker as worker_mod

    assert_deadline_helper_edge_cases(worker_mod._inspection_deadline)
    _, sqlite_conn = make_sqlite_db(tmp_path, "direct.sqlite", conn_id="direct-spy-db")

    with spawn_local_worker(tmp_path, timeout=15.0, sock_buf=16384, kill_on_exit=True) as client:
        host_ready_at = time.monotonic()
        run_384k_host_deadline_scenario(
            client, sqlite_conn, host_ready_at, prefix="d", fill_char="B",
        )


def test_tables_scalar_handles_decimal_bytearray_and_memoryview() -> None:
    from runtime.turbobook_runtime import tables

    assert tables._scalar(decimal.Decimal("123.45")) == ("123.45", False)
    assert tables._scalar(bytearray(b"\xde\xad")) == ("b'\\xde\\xad'", False)
    assert tables._scalar(memoryview(b"hello")) == ("b'hello'", False)
    val, truncated = tables._scalar(bytearray(b"x" * 512))
    assert truncated is True and isinstance(val, str) and val.startswith("b'")


def test_duckdb_aborted_transaction_rolls_back_and_recovers() -> None:
    duckdb = pytest.importorskip("duckdb")
    pd = pytest.importorskip("pandas")
    from runtime.turbobook_runtime import sql_core

    conn = duckdb.connect(":memory:")
    try:
        ns: dict[str, Any] = {"df": pd.DataFrame({"x": [41]})}
        reg: dict[int, set[str]] = {}

        res = sql_core._execute_duckdb_statements(
            conn, "SELECT * FROM df", ns, reg, bind_into=False, track_views=True,
        )
        assert res.rows == [(41,)] and reg[id(conn)] == {"df"}

        sql_core._execute_duckdb_statements(
            conn, "BEGIN", ns, reg, bind_into=False, track_views=True,
        )
        with pytest.raises(Exception):
            conn.execute("SELECT * FROM missing_aborted_tx_tbl")

        # Next SQL cell hits aborted tx during _sync_duckdb_registry; rollback clears the wedge.
        with pytest.raises(RuntimeError, match="Failed to synchronize DuckDB DataFrame view 'df'"):
            sql_core._execute_duckdb_statements(
                conn, "SELECT * FROM df", ns, reg, bind_into=False, track_views=True,
            )
        assert not sql_core._duckdb_in_tx(conn) and id(conn) not in reg

        recovered = sql_core._execute_duckdb_statements(
            conn, "SELECT * FROM df", ns, reg, bind_into=False, track_views=True,
        )
        assert recovered.rows == [(41,)] and reg[id(conn)] == {"df"}
    finally:
        conn.close()

    # Preserve FlakyDuckDBConn behavior when rollback() is absent and sync fails.
    class FlakyNoRollbackConn:
        def __init__(self) -> None:
            self.fail_unreg = True
            self.fail_reg = False
            self.views: set[str] = set()

        def register(self, name: str, _obj: Any) -> None:
            if self.fail_reg:
                raise RuntimeError("empty df")
            self.views.add(name)

        def unregister(self, name: str) -> None:
            if self.fail_unreg:
                raise RuntimeError("transient unregister error")
            self.views.discard(name)

    flaky = FlakyNoRollbackConn()
    flaky_ns: dict[str, Any] = {"df": pd.DataFrame({"x": [1]})}
    flaky_reg: dict[int, set[str]] = {}
    sql_core._sync_duckdb_registry(flaky, flaky_reg, flaky_ns, track=True)
    flaky.fail_reg = True
    with pytest.raises(RuntimeError, match="Failed to synchronize DuckDB DataFrame view 'df'"):
        sql_core._execute_duckdb_statements(
            flaky, "SELECT * FROM df", flaky_ns, flaky_reg, bind_into=False, track_views=True,
        )
    assert flaky_reg[id(flaky)] == {"df"} and "df" in flaky.views
