"""Integration and unit tests for local worker features (async, magics, SQL, widgets, completions)."""

import base64
from contextlib import closing
import importlib.util
import json
from pathlib import Path
import sqlite3
import sys
import time
from typing import Any

import pytest

from runtime.tests.conftest import (
    PNG_SIGNATURE,
    TABLE_MIME,
    WIDGET_MIME,
    JsonLineClient,
    can_import,
    load_worker_module,
)


def test_telemetry_on_ready_and_finished(local_worker: JsonLineClient) -> None:
    expected_py = f"{sys.version_info.major}.{sys.version_info.minor}.{sys.version_info.micro}"
    assert local_worker.ready["event"] == "ready"
    assert local_worker.ready["version"] == 1
    assert local_worker.ready["pid"] == local_worker.pid
    assert local_worker.ready["python_version"] == expected_py
    assert isinstance(local_worker.ready["rss_bytes"], int) and local_worker.ready["rss_bytes"] > 0

    local_worker.execute("t1", "1 + 1")
    outputs, outcome, finish = local_worker.collect("t1")
    assert outcome == "succeeded" and outputs[0]["text"] == "2"
    assert finish["pid"] == local_worker.pid and finish["python_version"] == expected_py
    assert isinstance(finish["rss_bytes"], int) and finish["rss_bytes"] > 0


def test_top_level_await_and_persistent_event_loop(local_worker: JsonLineClient) -> None:
    outputs = local_worker.exec_ok(
        "a1",
        """import asyncio
loop_id = id(asyncio.get_running_loop())
q = asyncio.Queue()
await q.put("hello")
await asyncio.sleep(0.01, result=42)""",
    )
    assert outputs[0]["text"] == "42"

    outputs = local_worker.exec_ok(
        "a2",
        """same_loop = (id(asyncio.get_running_loop()) == loop_id)
item = await q.get()
(same_loop, item)""",
    )
    assert outputs[0]["text"] == "(True, 'hello')"

    outputs = local_worker.exec_ok(
        "a3",
        """async def agen():
    for i in range(3):
        await asyncio.sleep(0.001)
        yield i * 10
class ACtx:
    async def __aenter__(self): return 5
    async def __aexit__(self, *args): return False
total = 0
async with ACtx() as base:
    async for v in agen():
        total += v
total + base""",
    )
    assert outputs[0]["text"] == "35"

    # Returning a coroutine without `await` does not accidentally await it.
    outputs = local_worker.exec_ok(
        "a4",
        """async def unawaited():
    return 123
c = unawaited()
res = type(c).__name__
c.close()
res""",
    )
    assert outputs[0]["text"] == "'coroutine'"

    outputs, outcome = local_worker.run(
        "a5",
        """async def fail_async():
    await asyncio.sleep(0.001)
    raise ValueError("async boom")
await fail_async()""",
    )
    assert outcome == "failed" and outputs[0]["ename"] == "ValueError"
    joined = "".join(outputs[0]["traceback"])
    assert 'File "<cell>", line 4, in <module>' in joined
    assert 'File "<cell>", line 3, in fail_async' in joined
    assert "_run_coro" not in joined and "worker.py" not in joined


def test_top_level_await_interrupt_recovers_loop(local_worker: JsonLineClient) -> None:
    local_worker.execute("a-int", 'import asyncio, sys\nsys.stdout.write("sleeping")\nawait asyncio.sleep(25)')
    assert local_worker.recv()["output"]["text"] == "sleeping"
    start = time.monotonic()
    local_worker.request("interrupt", run="a-int")
    outputs, outcome, _ = local_worker.collect("a-int")
    assert time.monotonic() - start < 3
    assert outcome == "interrupted" and outputs[-1]["ename"] == "KeyboardInterrupt"
    assert local_worker.exec_ok("a-after", "await asyncio.sleep(0.01, result='recovered')")[0]["text"] == "'recovered'"


def test_shell_escapes_interpolation_and_streaming(local_worker: JsonLineClient) -> None:
    outs = local_worker.exec_ok("sh1", 'who = "turbobook"\nn = 3\n!echo hello {who} {n * 2} {{literal}}')
    assert "".join(o["text"] for o in outs if o["type"] == "stdout").strip() == "hello turbobook 6 {literal}"

    outs = local_worker.exec_ok("sh-json", """!echo '{"k": 1}'""")
    assert "".join(o["text"] for o in outs if o["type"] == "stdout").strip() == '{"k": 1}'

    outs = local_worker.exec_ok("sh-loop", 'lines = !printf "a\\nb\\n"\nfor i in range(2):\n    !echo step-{i}\nlines')
    stdout = "".join(o["text"] for o in outs if o["type"] == "stdout")
    assert "step-0" in stdout and "step-1" in stdout and outs[-1]["text"] == "['a', 'b']"


def test_shell_escape_live_stream_and_interrupt(local_worker: JsonLineClient) -> None:
    local_worker.execute(
        "sh-int",
        f'!{sys.executable} -u -c "import time; print(\'shell-started\', flush=True); time.sleep(25)"',
    )
    first = local_worker.recv()
    assert first["run"] == "sh-int" and "shell-started" in first["output"]["text"]

    start = time.monotonic()
    local_worker.request("interrupt", run="sh-int")
    outputs, outcome, _ = local_worker.collect("sh-int")
    assert time.monotonic() - start < 3
    assert outcome == "interrupted" and outputs[-1]["ename"] == "KeyboardInterrupt"

    outs = local_worker.exec_ok("sh-ok", "!echo after-interrupt")
    assert "after-interrupt" in "".join(o["text"] for o in outs if o["type"] == "stdout")


def test_line_and_cell_magics(local_worker: JsonLineClient, tmp_path: Path) -> None:
    assert local_worker.exec_ok("m-mpl", '%matplotlib inline\n%matplotlib widget\nimport os\nos.environ.get("MPLBACKEND")')[0]["text"] == "'Agg'"

    outs = local_worker.exec_ok("m-time1", "%time timed_val = sum(range(100))")
    stdout = "".join(o["text"] for o in outs if o["type"] == "stdout")
    assert "CPU times:" in stdout and "Wall time:" in stdout

    for run, src, expected in [
        ("m-time2", "%time timed_val + 50", "5000"),
        ("m-cell-time", "%%time\na = 20\nb = 22\na + b", "42"),
        ("m-time-await", "import asyncio\n%time await asyncio.sleep(0.01, result=7)", "7"),
        ("m-cell-time-await", "%%time\nawait asyncio.sleep(0.01, result=9)", "9"),
    ]:
        outs = local_worker.exec_ok(run, src)
        assert any("Wall time:" in o.get("text", "") for o in outs if o["type"] == "stdout")
        assert outs[-1]["text"] == expected

    for run, src, needle in [
        ("m-timeit", "%timeit -n 20 -r 3 1 + 1", "3 runs, 20 loops each"),
        ("m-cell-timeit", "%%timeit -n 10 -r 2 base = 5\n_ = base * 2", "2 runs, 10 loops each"),
    ]:
        stdout = "".join(o["text"] for o in local_worker.exec_ok(run, src) if o["type"] == "stdout")
        assert "per loop" in stdout and needle in stdout

    subdir = tmp_path / "nested dir"
    subdir.mkdir()
    assert str(tmp_path.resolve()) in local_worker.exec_ok("m-pwd1", "%pwd")[0]["text"]
    assert str(subdir.resolve()) in local_worker.exec_ok("m-cd", f'%cd "{subdir}"')[0]["text"]
    assert str(subdir.resolve()) in local_worker.exec_ok("m-pwd2", "%pwd")[0]["text"]
    assert str(tmp_path.resolve()) in local_worker.exec_ok("m-cd-back", "%cd -")[0]["text"]

    assert "TB_M5_TEST=hello world" in local_worker.exec_ok("m-env-set", "%env TB_M5_TEST=hello world")[0]["text"]
    assert local_worker.exec_ok("m-env-get", "%env TB_M5_TEST")[0]["text"] == "'hello world'"
    assert local_worker.exec_ok("m-env-all", "e = %env\ne['TB_M5_TEST']")[0]["text"] == "'hello world'"
    assert "TB_M5_TEST" in local_worker.exec_ok("m-env-bare", "%env")[0]["text"]

    whos_text = "".join(o["text"] for o in local_worker.exec_ok("m-whos1", "%whos") if o["type"] == "stdout")
    assert "timed_val" in whos_text and "int" in whos_text
    local_worker.exec_ok("m-reset", "%reset -f")
    whos_empty = "".join(o["text"] for o in local_worker.exec_ok("m-whos2", "%whos") if o["type"] == "stdout")
    assert "empty" in whos_empty.lower()
    assert local_worker.exec_ok("m-post-reset", "(callable(display), hasattr(_tb, 'slider'))")[0]["text"] == "(True, True)"


def test_pip_magic_runs_against_sys_executable(local_worker: JsonLineClient) -> None:
    if importlib.util.find_spec("pip") is None:
        pytest.skip("pip not installed in test python")
    outs = local_worker.exec_ok("m-pip", "%pip --version")
    assert "pip " in "".join(o["text"] for o in outs if o["type"] == "stdout")


def test_preprocessor_preserves_multiline_strings_and_brackets(local_worker: JsonLineClient) -> None:
    outs = local_worker.exec_ok(
        "m-safe",
        '''s = """
!echo should_not_run
%pwd
"""
mod_val = (
    10
    % 3
)
("!echo should_not_run" in s, "%pwd" in s, mod_val)''',
    )
    assert outs[0]["text"] == "(True, True, 1)"


def test_input_and_getpass(local_worker: JsonLineClient) -> None:
    local_worker.execute("in1", 'import getpass\nname = input("Your name: ")\nsecret = getpass.getpass("Secret: ")\n(name, secret)')
    assert local_worker.recv() == {"event": "stdin_request", "run": "in1", "prompt": "Your name: ", "password": False}
    local_worker.request("stdin_reply", run="in1", text="Alice\n")
    assert local_worker.recv() == {"event": "stdin_request", "run": "in1", "prompt": "Secret: ", "password": True}
    local_worker.request("stdin_reply", run="in1", text="s3cr3t")
    outputs, outcome, _ = local_worker.collect("in1")
    assert outcome == "succeeded" and outputs[0]["text"] == "('Alice', 's3cr3t')"


def test_input_interrupt_raises_keyboard_interrupt(local_worker: JsonLineClient) -> None:
    local_worker.execute("in-int", 'input("Waiting: ")')
    req = local_worker.recv()
    assert req["event"] == "stdin_request" and req["run"] == "in-int"
    start = time.monotonic()
    local_worker.request("interrupt", run="in-int")
    outputs, outcome, _ = local_worker.collect("in-int")
    assert time.monotonic() - start < 2
    assert outcome == "interrupted" and outputs[-1]["ename"] == "KeyboardInterrupt"
    assert local_worker.exec_ok("in-after", "6 * 7")[0]["text"] == "42"


def test_inspect_vars_filtering_metadata_clipping_and_cap(local_worker: JsonLineClient) -> None:
    local_worker.exec_ok(
        "v1",
        """import math
from pathlib import Path
from math import sqrt
count = 42
long_text = "x" * 300
class VerboseObj:
    def __repr__(self): return "V" * 300
verbose_obj = VerboseObj()
items = [1, 2, 3, 4]
def user_fn(a): return a + 1
""",
    )
    local_worker.request("inspect_vars", request_id="req-vars-1")
    resp = local_worker.recv()
    assert resp["event"] == "variables" and resp["request_id"] == "req-vars-1"
    names = [v["name"] for v in resp["variables"]]
    assert names == sorted(names)
    by_name = {v["name"]: v for v in resp["variables"]}
    for excluded in ("__name__", "__builtins__", "__turbobook_magic__", "_tb", "display", "math", "Path", "sqrt"):
        assert excluded not in by_name
    assert by_name["count"]["type_name"] == "int" and by_name["count"]["module"] == "builtins"
    assert by_name["count"]["preview"] == "42" and isinstance(by_name["count"]["size_bytes"], int)
    assert by_name["count"]["columns"] == []
    assert by_name["items"]["type_name"] == "list" and by_name["items"]["shape"] == "4"
    for key in ("long_text", "verbose_obj"):
        prev = by_name[key]["preview"]
        assert len(prev) <= 120 and len(prev.encode("utf-8")) <= 120 and "..." in prev
    assert by_name["user_fn"]["type_name"] == "function"

    local_worker.exec_ok("v-cap", "for i in range(230): globals()[f'v_{i:03d}'] = i")
    local_worker.request("inspect_vars", request_id="req-vars-cap")
    resp2 = local_worker.recv()
    assert len(resp2["variables"]) == 200
    assert [v["name"] for v in resp2["variables"]] == sorted(v["name"] for v in resp2["variables"])


@pytest.mark.skipif(not can_import("polars"), reason="Polars is optional")
def test_inspect_vars_polars_dataframe_columns(local_worker: JsonLineClient) -> None:
    local_worker.exec_ok("v-pl", 'import polars as pl\ndf = pl.DataFrame({"id": [1, 2], "name": ["a", "b"]})')
    local_worker.request("inspect_vars", request_id="req-pl")
    by_name = {v["name"]: v for v in local_worker.recv()["variables"]}
    assert by_name["df"]["type_name"] == "DataFrame" and by_name["df"]["shape"] == "(2, 2)"
    assert by_name["df"]["columns"] == [["id", "Int64"], ["name", "String"]]


def test_runtime_completions(local_worker: JsonLineClient) -> None:
    local_worker.exec_ok(
        "c-setup",
        """import math
class Greeter:
    def greet(self, who: str, loud: bool = False) -> str: return who
my_variable = 123
def my_func(alpha: int, beta: str = "x") -> int: return alpha
greeter = Greeter()
config = {"host": "localhost", "home_dir": "/tmp", "port": 5432}
""",
    )
    local_worker.request("complete", request_id="c1", code="my_", line=0, col=3)
    by_label = {item["label"]: item for item in local_worker.recv()["items"]}
    assert "my_variable" in by_label and by_label["my_func"]["kind"] == "function"
    assert by_label["my_func"]["source"] == "runtime" and "alpha: int" in (by_label["my_func"]["detail"] or "")

    local_worker.request("complete", request_id="c2", code="isinst", line=0, col=6)
    assert any(i["label"] == "isinstance" and i["source"] == "runtime" for i in local_worker.recv()["items"])

    local_worker.request("complete", request_id="c3", code="greeter.gr", line=0, col=10)
    by_label = {item["label"]: item for item in local_worker.recv()["items"]}
    assert by_label["greet"]["kind"] == "method" and "who: str" in (by_label["greet"]["detail"] or "")

    local_worker.request("complete", request_id="c4", code="x = 1\nmath.sq", line=1, col=7)
    assert any(i["label"] == "sqrt" for i in local_worker.recv()["items"])

    local_worker.request("complete", request_id="c5", code='config["ho', line=0, col=10)
    items = local_worker.recv()["items"]
    labels = [i["label"] for i in items]
    assert "host" in labels and "home_dir" in labels and "port" not in labels
    assert all(i["kind"] == "key" and i["source"] == "runtime" for i in items)


def test_runtime_completions_dataframe_and_table_columns(local_worker: JsonLineClient) -> None:
    local_worker.sql_table(
        "c-sql",
        "SELECT 1 AS user_id, 'a@b.com' AS user_email, 99 AS score",
        connection={"type": "sqlite", "path": ":memory:"},
        into="users_df",
    )
    local_worker.request("complete", request_id="cd1", code='users_df["us', line=0, col=12)
    items = local_worker.recv()["items"]
    assert {"user_id", "user_email"}.issubset({i["label"] for i in items}) and all(i["kind"] == "column" for i in items)
    assert "score" not in {i["label"] for i in items}

    local_worker.request("complete", request_id="cd2", code='users_df[["user_id", "sc', line=0, col=24)
    assert [i["label"] for i in local_worker.recv()["items"]] == ["score"]

    local_worker.request("complete", request_id="cd3", code="users_df.us", line=0, col=11)
    by_label = {i["label"]: i for i in local_worker.recv()["items"]}
    assert by_label["user_id"]["kind"] == "column" and by_label["user_email"]["kind"] == "column"


@pytest.mark.skipif(not can_import("numpy"), reason="NumPy is optional")
def test_runtime_completions_numpy_module_chain(local_worker: JsonLineClient) -> None:
    local_worker.exec_ok("c-np", "import numpy as np")
    local_worker.request("complete", request_id="c-np1", code="np.lin", line=0, col=6)
    by_label = {i["label"]: i for i in local_worker.recv()["items"]}
    assert by_label["linspace"]["source"] == "runtime" and "start" in (by_label["linspace"]["detail"] or "")


def test_rich_mime_capture_svg_markdown_latex_json(local_worker: JsonLineClient) -> None:
    outs = local_worker.exec_ok(
        "mime1",
        """class RichObj:
    def _repr_svg_(self): return '<svg xmlns="http://www.w3.org/2000/svg"><circle r="5"/></svg>'
    def _repr_markdown_(self): return "# Title\\n\\n**bold**"
    def _repr_latex_(self): return r"$$E = mc^2$$"
    def _repr_json_(self): return ({"answer": 42, "tags": ["a", "b"]}, {"expanded": True})
RichObj()""",
    )
    data = outs[0]["data"]
    assert "<svg" in data["image/svg+xml"] and data["text/markdown"] == "# Title\n\n**bold**"
    assert data["text/latex"] == r"$$E = mc^2$$"
    assert json.loads(data["application/json"]) == {"answer": 42, "tags": ["a", "b"]} and "text/plain" in data

    outs = local_worker.exec_ok("mime-cls", "RichObj")
    assert "RichObj" in outs[0]["text"] and "image/svg+xml" not in outs[0]["data"]


@pytest.mark.skipif(not can_import("PIL"), reason="Pillow is optional")
def test_pil_image_auto_encoded_as_png(local_worker: JsonLineClient) -> None:
    outs = local_worker.exec_ok("mime-pil", 'from PIL import Image\nImage.new("RGB", (16, 12), color=(255, 0, 0))')
    assert base64.b64decode(outs[0]["data"]["image/png"], validate=True).startswith(PNG_SIGNATURE)


def test_sqlite_sql_execution_into_binding_and_schema(local_worker: JsonLineClient, tmp_path: Path) -> None:
    mem_conn = {"name": "mem_test", "type": "sqlite", "path": ":memory:"}
    table = local_worker.sql_table(
        "sql1",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, score REAL);"
        "INSERT INTO users VALUES (1, 'Alice', 98.5), (2, 'Bob', 87.0);"
        "SELECT id, name, score FROM users ORDER BY id;",
        connection=mem_conn,
        into="users_tbl",
    )
    assert (table["total_rows"], table["total_columns"]) == (2, 3)
    assert [c["name"] for c in table["columns"]] == ["id", "name", "score"]
    assert table["rows"] == [[1, "Alice", 98.5], [2, "Bob", 87.0]]
    assert local_worker.exec_ok("sql-py", "len(users_tbl)")[0]["text"] == "2"
    assert local_worker.sql_table("sql2", "SELECT COUNT(*) AS n FROM users", connection=mem_conn)["rows"] == [[2]]

    local_worker.request("introspect_schema", request_id="sch1", connection=mem_conn)
    sch = local_worker.recv()
    assert sch["tables"] == [{
        "name": "users", "catalog": None, "schema": "main", "table": "users",
        "columns": [{"name": "id", "dtype": "INTEGER"}, {"name": "name", "dtype": "TEXT"}, {"name": "score", "dtype": "REAL"}],
    }]

    db_file = tmp_path / "app.db"
    with closing(sqlite3.connect(db_file)) as conn:
        conn.execute("CREATE TABLE orders (order_id INTEGER, total REAL)")
        conn.execute("INSERT INTO orders VALUES (10, 49.99)")
        conn.commit()
    file_conn = {"name": "file_db", "type": "sqlite", "path": str(db_file)}
    assert local_worker.sql_table("sql-file", "SELECT * FROM orders", connection=file_conn)["rows"] == [[10, 49.99]]
    local_worker.request("introspect_schema", request_id="sch2", connection=file_conn)
    sch2 = local_worker.recv()
    assert sch2["tables"][0]["name"] == "orders" and [c["name"] for c in sch2["tables"][0]["columns"]] == ["order_id", "total"]


def test_sql_missing_driver_reports_helpful_error(local_worker: JsonLineClient) -> None:
    outs, outcome = local_worker.sql("sql-bad", "SELECT 1", connection={"type": "unsupported_db"})
    assert outcome == "failed" and "Unsupported SQL connection type" in outs[0]["evalue"]
    local_worker.request("introspect_schema", request_id="sch-err", connection={"type": "unsupported_db"})
    resp = local_worker.recv()
    assert resp["event"] == "schema" and resp["request_id"] == "sch-err" and resp["tables"] == [] and "error" in resp


def test_sql_statement_splitter_and_table_result_unit() -> None:
    mod = load_worker_module()
    stmts = mod._split_sql_statements(
        """-- leading comment; not a split
        CREATE TABLE t (a TEXT);
        INSERT INTO t VALUES ('semi;colon''s here');
        /* block ; comment */
        SELECT $$dollar;quoted$$, a FROM t;"""
    )
    assert len(stmts) == 3 and stmts[0].endswith("CREATE TABLE t (a TEXT)")
    assert "'semi;colon''s here'" in stmts[1] and "$$dollar;quoted$$" in stmts[2]

    tr = mod._TableResult(["id", "name"], ["integer", "text"], [(1, "Alice"), (2, "Bob")])
    assert len(tr) == 2 and tr[0] == {"id": 1, "name": "Alice"} and tr.shape == (2, 2)
    assert json.loads(mod._representation(tr)[TABLE_MIME])["rows"] == [[1, "Alice"], [2, "Bob"]]


def test_uv_magic_targets_sys_executable_unit(monkeypatch: pytest.MonkeyPatch) -> None:
    mod = load_worker_module()
    captured: list[tuple[list[str], dict[str, str] | None]] = []

    class DummyWorker:
        namespace: dict[str, Any] = {}
        capture = None

    runner = mod._MagicRunner(DummyWorker())
    monkeypatch.setattr(mod.shutil, "which", lambda name: "/usr/local/bin/uv" if name == "uv" else None)

    def fake_run(args: Any, *, shell: bool, capture_output: bool = False, env: dict[str, str] | None = None) -> None:
        assert shell is False
        captured.append((list(args), env))

    monkeypatch.setattr(runner, "_run_subprocess", fake_run)
    runner.line("uv", "pip install httpx")
    assert captured == [(["/usr/local/bin/uv", "pip", "install", "--python", sys.executable, "httpx"], captured[0][1])]
    assert captured[0][1] is not None and captured[0][1]["UV_PYTHON"] == sys.executable


@pytest.mark.skipif(not can_import("duckdb"), reason="DuckDB is optional")
def test_duckdb_default_connection_and_dataframe_registration(local_worker: JsonLineClient) -> None:
    pytest.importorskip("polars")
    local_worker.exec_ok("ddb-df", 'import polars as pl\nsales = pl.DataFrame({"region": ["US", "EU"], "rev": [100, 250]})')
    table = local_worker.sql_table("ddb-q", "SELECT region, rev * 2 AS doubled FROM sales ORDER BY rev DESC", into="top_sales")
    assert table["rows"] == [["EU", 500], ["US", 200]]
    local_worker.request("introspect_schema", request_id="ddb-sch", connection=None)
    assert any(t["name"] == "sales" for t in local_worker.recv()["tables"])


def test_tb_widgets_updates_and_helpers(local_worker: JsonLineClient) -> None:
    outs = local_worker.exec_ok(
        "w1",
        """w_in = _tb.input("Name", value="Alice")
w_sel = _tb.select("Mode", ["fast", "accurate"])
w_sl = _tb.slider("Steps", min=0, max=100, step=5, value=25)
w_cb = _tb.checkbox("Verbose", value=False)
w_cb""",
    )
    assert len(outs) == 4
    payloads = [json.loads(o["data"][WIDGET_MIME]) for o in outs]
    assert [p["kind"] for p in payloads] == ["input", "select", "slider", "checkbox"]
    assert payloads[0]["label"] == "Name" and payloads[0]["value"] == "Alice"
    assert payloads[1]["options"] == ["fast", "accurate"] and payloads[1]["value"] == "fast"
    assert (payloads[2]["min"], payloads[2]["max"], payloads[2]["step"]) == (0, 100, 5)
    assert payloads[3]["value"] is False

    for payload, val in zip(payloads, ("Bob", "accurate", 80, True), strict=True):
        local_worker.request("widget_update", widget_id=payload["widget_id"], value=val)
    assert local_worker.exec_ok("w2", "(w_in.value, w_sel.value, w_sl.value, w_cb.value)")[0]["text"] == "('Bob', 'accurate', 80, True)"

    outs = local_worker.exec_ok("w3", '_tb.progress(3, 10, label="Epoch")\n_tb.markdown("## Summary\\nDone!")\n_tb.display({"ok": True})')
    assert len(outs) == 3
    assert json.loads(outs[0]["data"][WIDGET_MIME]) == {"kind": "progress", "current": 3, "total": 10, "percent": 30.0, "label": "Epoch"}
    assert "Epoch: 3/10 (30%)" in outs[0]["text"]
    assert outs[1]["data"]["text/markdown"] == "## Summary\nDone!" and outs[2]["text"] == "{'ok': True}"


def test_sql_error_and_schema_error_scrub_credentials(local_worker: JsonLineClient) -> None:
    secret_pw = "super-secret-pg-password-9988"
    spec = {
        "name": "secret_db", "type": "unsupported_driver_for_secret_test",
        "path": f"postgres://alice:{secret_pw}@db.internal:5432/prod", "password": secret_pw,
    }
    outs, outcome = local_worker.sql("sec-1", "SELECT 1", connection=spec)
    assert outcome == "failed" and secret_pw not in json.dumps(outs)

    scrubbed = load_worker_module()._scrub_sql_secrets(
        f"connection failed for postgres://alice:{secret_pw}@db.internal/prod (pw={secret_pw})", spec,
    )
    assert secret_pw not in scrubbed and "[REDACTED]" in scrubbed


def test_sqlite_memory_rollback_on_failed_multistatement(local_worker: JsonLineClient) -> None:
    mem_conn = {"name": "rollback_mem", "type": "sqlite", "path": ":memory:"}
    assert local_worker.sql("rb-setup", "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT)", connection=mem_conn)[1] == "succeeded"
    assert local_worker.sql("rb-fail", "INSERT INTO items VALUES (1, 'ghost'); SELECT * FROM missing_table;", connection=mem_conn)[1] == "failed"
    assert local_worker.sql_table("rb-check", "SELECT COUNT(*) AS n FROM items", connection=mem_conn)["rows"] == [[0]]


def test_duckdb_unregisters_deleted_and_reset_dataframes(monkeypatch: pytest.MonkeyPatch) -> None:
    mod = load_worker_module()

    class FakeRelation:
        def __init__(self, rows: list[tuple[Any, ...]]) -> None:
            self.description = [("n", "BIGINT")]
            self._rows = rows
            self.fetchall_called = False
            self.fetchmany_sizes: list[int] = []

        def fetchall(self) -> list[tuple[Any, ...]]:
            self.fetchall_called = True
            return list(self._rows)

        def fetchmany(self, size: int) -> list[tuple[Any, ...]]:
            self.fetchmany_sizes.append(size)
            return list(self._rows[:size])

    class FakeDuckDBConn:
        def __init__(self) -> None:
            self.registered: dict[str, Any] = {}
            self.unregistered: list[str] = []
            self.last_rel: FakeRelation | None = None

        def register(self, name: str, obj: Any) -> None:
            self.registered[name] = obj

        def unregister(self, name: str) -> None:
            self.unregistered.append(name)
            self.registered.pop(name, None)

        def execute(self, _sql: str) -> FakeRelation:
            self.last_rel = FakeRelation([(i,) for i in range(150)])
            return self.last_rel

        def rollback(self) -> None:
            pass

        def close(self) -> None:
            pass

    class FakeDF:
        shape = (1, 1)
        columns = ["x"]
        dtypes = ["int64"]

    fake_conn = FakeDuckDBConn()
    fake_mod = type(sys)("duckdb")
    fake_mod.connect = lambda _path: fake_conn  # type: ignore[attr-defined]
    fake_pd = type(sys)("pandas")
    fake_pd.DataFrame = FakeDF  # type: ignore[attr-defined]
    monkeypatch.setitem(sys.modules, "duckdb", fake_mod)
    monkeypatch.setitem(sys.modules, "pandas", fake_pd)

    ns: dict[str, Any] = {"df_a": FakeDF(), "df_b": FakeDF(), "_ignored": FakeDF()}
    emitted: list[dict[str, Any]] = []
    cap = mod._Capture("run-unreg", emitted.append)
    engine = mod._SqlEngine()

    engine.execute("SELECT 1", None, ns, None, cap)
    assert set(fake_conn.registered) == {"df_a", "df_b"}
    assert fake_conn.last_rel is not None and not fake_conn.last_rel.fetchall_called
    assert fake_conn.last_rel.fetchmany_sizes == [101]
    preview = json.loads(emitted[-1]["output"]["data"][TABLE_MIME])
    assert len(preview["rows"]) == 100 and preview["total_rows"] == 100 and preview["omitted_rows"] == 0
    assert preview["row_count_exact"] is False and preview["has_more"] is True
    assert "100+ rows" in emitted[-1]["output"]["data"]["text/plain"]

    del ns["df_a"]
    ns["df_b"] = 123
    ns["df_c"] = FakeDF()
    engine.execute("SELECT 1", None, ns, "bound_df", cap)
    assert fake_conn.last_rel.fetchall_called and set(fake_conn.registered) == {"df_c"}
    assert {"df_a", "df_b"}.issubset(set(fake_conn.unregistered))

    engine.reset_namespace_bindings()
    assert "df_c" in fake_conn.unregistered and fake_conn.registered == {}
    assert ("duckdb", ":memory:") in engine._memory_conns


def test_sqlite_bounded_fetchmany_without_into_and_full_with_into(local_worker: JsonLineClient) -> None:
    mem_conn = {"name": "bounded_mem", "type": "sqlite", "path": ":memory:"}
    sql_250 = "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 250) SELECT x FROM cnt"
    outs, outcome = local_worker.sql("b-no-into", sql_250, connection=mem_conn)
    assert outcome == "succeeded"
    table = json.loads(outs[0]["data"][TABLE_MIME])
    assert (len(table["rows"]), table["total_rows"], table["omitted_rows"]) == (100, 100, 0)
    assert table["row_count_exact"] is False and table["has_more"] is True and "100+ rows" in outs[0]["data"]["text/plain"]

    table_eq = local_worker.sql_table(
        "b-exact-100",
        "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 100) SELECT x FROM cnt",
        connection=mem_conn,
    )
    assert (len(table_eq["rows"]), table_eq["total_rows"], table_eq["row_count_exact"], table_eq["has_more"]) == (100, 100, True, False)

    table2 = local_worker.sql_table("b-with-into", sql_250, connection=mem_conn, into="all_rows")
    assert (table2["total_rows"], table2["omitted_rows"], table2["row_count_exact"], table2["has_more"]) == (250, 150, True, False)
    assert local_worker.exec_ok("b-len", "len(all_rows)")[0]["text"] == "250"


def test_widgets_strong_bounded_registry_and_weak_retention(local_worker: JsonLineClient) -> None:
    outs = local_worker.exec_ok(
        "wg1",
        """import gc, weakref
u_ref = weakref.ref(_tb.slider("Demo", 0, 10, value=1))
w = _tb.slider("Alpha", 0, 10, value=1)
old_ref = weakref.ref(w)
w = _tb.slider("Alpha", 0, 10, value=2)
a = _tb.slider("Retained", 0, 100, value=1)
gc.collect()
w""",
    )
    ids = [json.loads(o["data"][WIDGET_MIME])["widget_id"] for o in outs]
    for wid, val in zip(ids[:3], (8, 9, 7), strict=True):
        local_worker.request("widget_update", widget_id=wid, value=val)
    assert local_worker.exec_ok("wg2", "(u_ref() is not None, u_ref().value, old_ref() is not None, old_ref().value, w.value)")[0]["text"] == "(True, 8, True, 9, 7)"

    # Evicting oldest past MAX_WIDGETS drops unassigned refs while retained `a` still receives updates via WeakValueDictionary.
    local_worker.exec_ok("wg-cap", 'for i in range(260):\n    _tb.slider(f"S{i}", 0, 10, value=i)\nimport gc; gc.collect()')
    assert local_worker.exec_ok("wg-cap-check", "(u_ref() is None, old_ref() is None)")[-1]["text"] == "(True, True)"

    wid_a = ids[3]
    local_worker.request("widget_update", widget_id=wid_a, value=42)
    assert local_worker.exec_ok("wg-a1", "a.value")[0]["text"] == "42"
    local_worker.exec_ok("wg-a-redisp", "a")
    local_worker.request("widget_update", widget_id=wid_a, value=84)
    assert local_worker.exec_ok("wg-a2", "a.value")[0]["text"] == "84"

    # %reset -f clears both strong and weak widget registries cleanly.
    local_worker.exec_ok("wg-reset", "%reset -f")
    local_worker.request("widget_update", widget_id=wid_a, value=99)
    assert local_worker.exec_ok("wg-after", "1 + 2")[0]["text"] == "3"


def test_duckdb_failed_reregistration_unregisters_stale_view_and_keeps_tracking(
    local_worker: JsonLineClient, monkeypatch: pytest.MonkeyPatch,
) -> None:
    pytest.importorskip("duckdb")
    pytest.importorskip("pandas")

    local_worker.exec_ok("ddb-init", 'import pandas as pd; df = pd.DataFrame({"x": [41]})')
    assert local_worker.sql_table("ddb-q1", "SELECT * FROM df")["rows"] == [[41]]

    local_worker.exec_ok("ddb-empty", "df = pd.DataFrame()")
    assert local_worker.sql("ddb-q2", "SELECT * FROM df")[1] == "failed"
    local_worker.exec_ok("ddb-del", "del df")
    assert local_worker.sql("ddb-q3", "SELECT * FROM df")[1] == "failed"
    local_worker.exec_ok("ddb-reset", "%reset -f")
    assert local_worker.sql("ddb-q4", "SELECT * FROM df")[1] == "failed"

    # If unregister fails, keep view tracked so subsequent sync/reset retries unregister.
    mod = load_worker_module()

    class FlakyDuckDBConn:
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

    class FakeDF:
        pass

    fake_pd = type(sys)("pandas")
    fake_pd.DataFrame = FakeDF  # type: ignore[attr-defined]
    monkeypatch.setitem(sys.modules, "pandas", fake_pd)

    conn = FlakyDuckDBConn()
    engine = mod._SqlEngine()
    engine._memory_conns[("duckdb", ":memory:")] = conn
    ns: dict[str, Any] = {"df": FakeDF()}
    engine._register_namespace_dataframes(conn, ns, track=True)
    assert engine._duckdb_registered[id(conn)] == {"df"}

    conn.fail_reg = True
    with pytest.raises(RuntimeError, match="Failed to synchronize DuckDB DataFrame view 'df'"):
        engine._register_namespace_dataframes(conn, ns, track=True)
    assert "df" in engine._duckdb_registered[id(conn)] and "df" in conn.views

    conn.fail_unreg = False
    engine.reset_namespace_bindings()
    assert "df" not in conn.views and id(conn) not in engine._duckdb_registered


def test_sqlite_insert_returning_over_101_rows_commits_and_splits_advanced_syntax(
    local_worker: JsonLineClient, tmp_path: Path,
) -> None:
    file_conn = {"name": "ret_file", "type": "sqlite", "path": str(tmp_path / "returning.sqlite")}
    assert local_worker.sql("r-create", "CREATE TABLE items (x INTEGER)", connection=file_conn)[1] == "succeeded"
    tbl = local_worker.sql_table(
        "r-ins",
        "INSERT INTO items WITH RECURSIVE s(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM s WHERE x < 102) SELECT x FROM s RETURNING x",
        connection=file_conn,
    )
    assert len(tbl["rows"]) == 100 and tbl["row_count_exact"] is False and tbl["has_more"] is True
    assert local_worker.sql_table("r-cnt", "SELECT COUNT(*) AS n FROM items", connection=file_conn)["rows"] == [[102]]

    mem_conn = {"name": "adv_sq", "type": "sqlite", "path": ":memory:"}
    tbl = local_worker.sql_table(
        "sq-adv",
        "CREATE TABLE br ([a;b] INTEGER, `c;d` TEXT); CREATE TABLE log (v INTEGER); "
        "CREATE TRIGGER tr AFTER INSERT ON br BEGIN INSERT INTO log VALUES (NEW.[a;b]); INSERT INTO log VALUES (NEW.[a;b] * 10); END; "
        "INSERT INTO br VALUES (3, 'ok'); SELECT [a;b], `c;d` FROM br; -- trailing comment",
        connection=mem_conn,
    )
    assert tbl["rows"] == [[3, "ok"]]
    assert local_worker.sql_table("sq-log", "SELECT v FROM log ORDER BY v", connection=mem_conn)["rows"] == [[3], [30]]


def test_schema_unambiguous_sqlite_temp_and_duckdb_multicatalog(local_worker: JsonLineClient) -> None:
    pytest.importorskip("duckdb")
    mod = load_worker_module()

    # SQLite temp_only + shadowed main.t / temp.t.
    sq_conn = {"name": "sq_amb", "type": "sqlite", "path": ":memory:"}
    assert local_worker.sql(
        "sq-a1",
        "CREATE TABLE t (perm_col INTEGER); INSERT INTO main.t VALUES (1); "
        "CREATE TEMP TABLE temp_only (v TEXT); "
        "CREATE TEMP TABLE t (temp_col TEXT); INSERT INTO temp.t VALUES ('tmp');",
        connection=sq_conn,
    )[1] == "succeeded"
    local_worker.request("introspect_schema", request_id="sq-a-sch", connection=sq_conn)
    sq_tables = {t["name"]: t for t in local_worker.recv()["tables"]}
    assert "t" not in sq_tables and "temp_only" in sq_tables
    assert (sq_tables["main.t"]["schema"], sq_tables["main.t"]["table"]) == ("main", "t")
    assert (sq_tables["temp.t"]["schema"], sq_tables["temp.t"]["table"]) == ("temp", "t")
    assert local_worker.sql_table("sq-a-p1", "SELECT * FROM main.t", connection=sq_conn)["rows"] == [[1]]
    assert local_worker.sql_table("sq-a-p2", "SELECT * FROM temp.t", connection=sq_conn)["rows"] == [["tmp"]]

    # DuckDB trailing comment, multi-schema, temp shadow, and multi-catalog ambiguity.
    assert local_worker.sql_table("ddb-tc", "SELECT 42 AS v; -- trailing comment")["rows"] == [[42]]
    assert local_worker.sql(
        "ddb-a1",
        "CREATE TABLE dup_t (a INTEGER); CREATE SCHEMA other_s; CREATE TABLE other_s.dup_t (b VARCHAR); "
        "CREATE TABLE memory.main.t (perm_v INTEGER); INSERT INTO memory.main.t VALUES (10); "
        "CREATE TEMP TABLE t (tmp_v VARCHAR); INSERT INTO temp.main.t VALUES ('hi'); "
        "ATTACH ':memory:' AS other; CREATE SCHEMA memory.other; "
        "CREATE TABLE memory.other.z (mem_z INTEGER); INSERT INTO memory.other.z VALUES (100); "
        "CREATE TABLE other.main.z (cat_z VARCHAR); INSERT INTO other.main.z VALUES ('cat');",
    )[1] == "succeeded"
    local_worker.request("introspect_schema", request_id="ddb-a-sch", connection=None)
    ddb_tables = {t["name"]: t for t in local_worker.recv()["tables"]}
    assert [c["name"] for c in ddb_tables["dup_t"]["columns"]] == ["a"]
    assert [c["name"] for c in ddb_tables["other_s.dup_t"]["columns"]] == ["b"]
    assert "t" not in ddb_tables and "other.z" not in ddb_tables
    assert (ddb_tables["memory.main.t"]["catalog"], ddb_tables["memory.main.t"]["schema"]) == ("memory", "main")
    assert (ddb_tables["temp.t"]["catalog"], ddb_tables["temp.t"]["table"]) == ("temp", "t")
    assert (ddb_tables["memory.other.z"]["catalog"], ddb_tables["memory.other.z"]["schema"]) == ("memory", "other")
    assert (ddb_tables["other.main.z"]["catalog"], ddb_tables["other.main.z"]["schema"]) == ("other", "main")
    for rid, name, expected in [
        ("ddb-p1", "memory.main.t", [[10]]),
        ("ddb-p2", "temp.t", [["hi"]]),
        ("ddb-p3", "memory.other.z", [[100]]),
        ("ddb-p4", "other.main.z", [["cat"]]),
    ]:
        assert local_worker.sql_table(rid, f"SELECT * FROM {name}")["rows"] == expected

    assert mod._format_sql_table_name(("alpha", "two words")) == 'alpha."two words"'
    assert mod._format_sql_table_name(("a.b",)) == '"a.b"'


def test_duckdb_rollback_commit_reconciliation_never_restores_deleted_dataframe(
    local_worker: JsonLineClient,
) -> None:
    pytest.importorskip("duckdb")
    pytest.importorskip("pandas")

    # 1. Cross-cell BEGIN -> empty DF fail+auto-rollback -> del df -> %reset -f.
    local_worker.exec_ok("tx-init", 'import pandas as pd; df = pd.DataFrame({"x": [41]})')
    assert local_worker.sql_table("tx-q1", "SELECT * FROM df")["rows"] == [[41]]
    assert local_worker.sql("tx-begin", "BEGIN")[1] == "succeeded"
    local_worker.exec_ok("tx-empty", "df = pd.DataFrame()")
    assert local_worker.sql("tx-fail", "SELECT * FROM df")[1] == "failed"
    local_worker.exec_ok("tx-del", "del df")
    assert local_worker.sql("tx-after-del", "SELECT * FROM df")[1] == "failed"
    local_worker.exec_ok("tx-reset", "%reset -f")
    assert local_worker.sql("tx-after-reset", "SELECT * FROM df")[1] == "failed"

    # 2. Explicit SQL ROLLBACK and %reset -f inside open BEGIN never resurrect deleted views.
    for tag, setup_var, clear_cmd, rb_sql in [
        ("rb-del", "df2", "del df2", "SELECT 1; ROLLBACK;"),
        ("rb-reset", "df3", "%reset -f", "ROLLBACK"),
    ]:
        local_worker.exec_ok(f"{tag}-i", f'import pandas as pd; {setup_var} = pd.DataFrame({{"x": [77]}})')
        assert local_worker.sql(f"{tag}-q1", f"SELECT * FROM {setup_var}")[1] == "succeeded"
        assert local_worker.sql(f"{tag}-b", "BEGIN")[1] == "succeeded"
        local_worker.exec_ok(f"{tag}-c", clear_cmd)
        assert local_worker.sql(f"{tag}-r", rb_sql)[1] == "succeeded"
        assert local_worker.sql(f"{tag}-q2", f"SELECT * FROM {setup_var}")[1] == "failed"

    # 3. Same-cell ROLLBACK and COMMIT reconcile views before the next statement in the same cell.
    local_worker.exec_ok("sc-1", 'import pandas as pd; df = pd.DataFrame({"x": [41]}); keep = pd.DataFrame({"y": [7]})')
    assert local_worker.sql_table("sc-1q", "SELECT * FROM df")["rows"] == [[41]]
    assert local_worker.sql("sc-2", "BEGIN")[1] == "succeeded"
    local_worker.exec_ok("sc-3", 'del df; keep = pd.DataFrame({"y": [99]})')
    assert local_worker.sql("sc-4", "ROLLBACK; CREATE TABLE saved AS SELECT * FROM df")[1] == "failed"
    assert local_worker.sql("sc-5", "SELECT * FROM saved")[1] == "failed"

    assert local_worker.sql("sc-6", "BEGIN")[1] == "succeeded"
    local_worker.exec_ok("sc-7", 'keep = pd.DataFrame({"y": [123]})')
    assert local_worker.sql_table(
        "sc-8", "ROLLBACK; CREATE TABLE saved_keep AS SELECT * FROM keep; SELECT * FROM saved_keep",
    )["rows"] == [[123]]

    assert local_worker.sql("sc-9", "BEGIN")[1] == "succeeded"
    local_worker.exec_ok("sc-10", "del keep")
    assert local_worker.sql("sc-11", "COMMIT; CREATE TABLE saved_gone AS SELECT * FROM keep")[1] == "failed"


def test_duckdb_use_schema_qualifies_non_active_tables_and_previews_correctly(
    local_worker: JsonLineClient,
) -> None:
    pytest.importorskip("duckdb")
    conn = {"name": "use_sales_ddb", "type": "duckdb", "path": ":memory:"}
    assert local_worker.sql(
        "us-1",
        "CREATE TABLE memory.main.q (v INTEGER); INSERT INTO memory.main.q VALUES (111); "
        "CREATE SCHEMA memory.sales; CREATE TABLE memory.sales.q (v INTEGER); INSERT INTO memory.sales.q VALUES (222); "
        "CREATE TABLE memory.sales.only_sales (v INTEGER); INSERT INTO memory.sales.only_sales VALUES (555); "
        "USE memory.sales;",
        connection=conn,
    )[1] == "succeeded"

    local_worker.request("introspect_schema", request_id="us-sch-1", connection=conn)
    by_key = {(e["catalog"], e["schema"], e["table"]): e for e in local_worker.recv()["tables"]}
    assert by_key[("memory", "main", "q")]["name"] != "q"
    assert by_key[("memory", "sales", "only_sales")]["name"] == "only_sales"
    for rid, key, expected in [
        ("us-p1", ("memory", "main", "q"), [[111]]),
        ("us-p2", ("memory", "sales", "q"), [[222]]),
        ("us-p3", ("memory", "sales", "only_sales"), [[555]]),
    ]:
        assert local_worker.sql_table(rid, f"SELECT * FROM {by_key[key]['name']} LIMIT 50", connection=conn)["rows"] == expected

    # Shadowing TEMP TABLE q keeps all three unambiguous.
    assert local_worker.sql("us-tmp", "CREATE TEMP TABLE q (v INTEGER); INSERT INTO temp.main.q VALUES (333);", connection=conn)[1] == "succeeded"
    local_worker.request("introspect_schema", request_id="us-sch-2", connection=conn)
    by_key2 = {(e["catalog"], e["schema"], e["table"]): e for e in local_worker.recv()["tables"]}
    for rid, key, expected in [
        ("us-t1", ("memory", "main", "q"), [[111]]),
        ("us-t2", ("memory", "sales", "q"), [[222]]),
        ("us-t3", ("temp", "main", "q"), [[333]]),
    ]:
        assert local_worker.sql_table(rid, f"SELECT * FROM {by_key2[key]['name']} LIMIT 50", connection=conn)["rows"] == expected


@pytest.mark.parametrize(
    ("sql", "expected_prefixes", "expected_last"),
    [
        (
            "CREATE TRIGGER big_tr AFTER INSERT ON t BEGIN "
            "SELECT CASE WHEN 1 THEN CASE WHEN 2 THEN 3 END END; "
            + " ".join("SELECT 1;" for _ in range(2048))
            + " END; "
            "CREATE TEMP TRIGGER tr2 AFTER INSERT ON t WHEN CASE WHEN NEW.x > 0 THEN 1 ELSE 0 END = 1 BEGIN SELECT 1; SELECT 2; END; "
            "EXPLAIN CREATE TRIGGER tr3 AFTER INSERT ON t BEGIN SELECT 1; END; "
            "SELECT 42;",
            ["CREATE TRIGGER big_tr", "CREATE TEMP TRIGGER tr2", "EXPLAIN CREATE TRIGGER tr3"],
            "SELECT 42",
        ),
        (
            "CREATE TRIGGER tr_end AFTER INSERT ON t BEGIN "
            "SELECT 1 AS end; SELECT CASE WHEN 1 THEN end ELSE 2 END FROM t; "
            + " ".join("SELECT end FROM t;" for _ in range(2048))
            + " /* comment */ END; "
            "CREATE TRIGGER tr_alias AFTER INSERT ON t BEGIN SELECT 1 AS end; SELECT 2 AS end; END; "
            "SELECT 7;",
            ["CREATE TRIGGER tr_end", "CREATE TRIGGER tr_alias"],
            "SELECT 7",
        ),
    ],
    ids=["trigger_case_temp_explain", "trigger_end_identifier_and_alias"],
)
def test_sqlite_splitter_linear_in_complete_statement_bytes(
    monkeypatch: pytest.MonkeyPatch, sql: str, expected_prefixes: list[str], expected_last: str,
) -> None:
    mod = load_worker_module()
    orig_complete = sqlite3.complete_statement
    calls = 0
    total_bytes = 0

    def counting_complete(s: str) -> bool:
        nonlocal calls, total_bytes
        calls += 1
        total_bytes += len(s)
        return orig_complete(s)

    monkeypatch.setattr(sqlite3, "complete_statement", counting_complete)
    stmts = mod._split_sqlite_statements(sql)
    expected_count = len(expected_prefixes) + 1
    assert len(stmts) == expected_count
    for stmt, prefix in zip(stmts[:-1], expected_prefixes, strict=True):
        assert stmt.startswith(prefix) and stmt.endswith("END")
    assert stmts[-1] == expected_last
    assert calls == expected_count and total_bytes <= len(sql) + 16


def test_sqlite_splitter_quoted_semicolons_unclosed_comment_and_end_trigger_exec() -> None:
    mod = load_worker_module()
    huge = "SELECT '" + ";" * 32000 + "'; SELECT \"" + ";" * 1000 + "\"; SELECT `" + ";" * 1000 + "`; SELECT [" + ";" * 1000 + "] FROM t;"
    t0 = time.perf_counter()
    assert len(mod._split_sqlite_statements(huge)) == 4
    assert (time.perf_counter() - t0) * 1000.0 < 50.0

    parts = mod._split_sqlite_statements(
        "CREATE TABLE br ([a;b] INT, `c``;d` TEXT, \"e\"\";f\" TEXT); "
        "CREATE TRIGGER tr AFTER INSERT ON br BEGIN /* END; */ INSERT INTO log VALUES ('x'';y'); INSERT INTO log VALUES (NEW.[a;b]); END; "
        "SELECT 1; -- trailing; comment"
    )
    assert len(parts) == 3 and parts[1].startswith("CREATE TRIGGER tr") and parts[1].endswith("END") and parts[2] == "SELECT 1"
    assert mod._split_sqlite_statements("/* unclosed; comment") == ["/* unclosed; comment"]

    exec_parts = mod._split_sqlite_statements(
        'CREATE TABLE t ("end" INTEGER); CREATE TABLE log (v INTEGER); '
        'CREATE TRIGGER tr_exec AFTER INSERT ON t BEGIN INSERT INTO log SELECT "end" FROM t; '
        'SELECT 1 AS end; SELECT end FROM (SELECT 9 AS end); END; '
        'INSERT INTO t VALUES (5); SELECT v FROM log;'
    )
    assert len(exec_parts) == 5
    with closing(sqlite3.connect(":memory:")) as db:
        cur = db.cursor()
        for stmt in exec_parts:
            cur.execute(stmt)
        assert cur.fetchall() == [(5,)]


def test_reserved_sql_keywords_generate_valid_preview_sql(local_worker: JsonLineClient) -> None:
    pytest.importorskip("duckdb")
    for label, conn in [
        ("ddb", {"name": "kw_ddb", "type": "duckdb", "path": ":memory:"}),
        ("sq", {"name": "kw_sq", "type": "sqlite", "path": ":memory:"}),
    ]:
        assert local_worker.sql(
            f"kw-{label}-mk",
            'CREATE TABLE "select" (x INTEGER); INSERT INTO "select" VALUES (7); '
            'CREATE TABLE "order" (x INTEGER); INSERT INTO "order" VALUES (8); '
            'CREATE TABLE "group" (x INTEGER); INSERT INTO "group" VALUES (9);',
            connection=conn,
        )[1] == "succeeded"
        local_worker.request("introspect_schema", request_id=f"kw-{label}-sch", connection=conn)
        by_tbl = {e["table"]: e for e in local_worker.recv()["tables"]}
        for tbl, val in [("select", 7), ("order", 8), ("group", 9)]:
            assert by_tbl[tbl]["name"] == f'"{tbl}"'
            assert local_worker.sql_table(f"kw-{label}-{tbl}", f"SELECT * FROM {by_tbl[tbl]['name']} LIMIT 50", connection=conn)["rows"] == [[val]]
