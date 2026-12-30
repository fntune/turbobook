import base64
import importlib.util
import json
import socket
import sqlite3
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
WIDGET_MIME = "application/vnd.turbobook.widget+json"
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"


def _can_import(module_name: str) -> bool:
    if importlib.util.find_spec(module_name) is None:
        return False
    try:
        __import__(module_name)
    except Exception:
        return False
    return True


def _load_worker_module() -> Any:
    spec = importlib.util.spec_from_file_location("turbobook_worker_unit", SCRIPT)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class WorkerClient:
    def __init__(self, connection: socket.socket, ready: dict[str, Any], pid: int) -> None:
        self.connection = connection
        self.reader = connection.makefile("rb")
        self.ready = ready
        self.pid = pid

    def send_raw(self, payload: dict[str, Any]) -> None:
        self.connection.sendall(json.dumps(payload).encode("utf-8") + b"\n")

    def execute(self, run: str, source: str) -> None:
        self.send_raw({"command": "execute", "run": run, "source": source})

    def execute_sql(
        self,
        run: str,
        sql: str,
        connection: dict[str, Any] | None = None,
        into: str | None = None,
    ) -> None:
        self.send_raw(
            {
                "command": "execute_sql",
                "run": run,
                "sql": sql,
                "connection": connection,
                "into": into,
            }
        )

    def read(self) -> dict[str, Any]:
        frame = self.reader.readline()
        assert frame, "worker disconnected"
        return json.loads(frame)

    def collect(self, run: str) -> tuple[list[dict[str, Any]], str, dict[str, Any]]:
        outputs: list[dict[str, Any]] = []
        while True:
            event = self.read()
            assert event["run"] == run
            if event["event"] == "finished":
                return outputs, event["outcome"], event
            assert event["event"] == "output"
            outputs.append(event["output"])

    def close(self) -> None:
        self.reader.close()
        self.connection.close()


@pytest.fixture
def worker(tmp_path: Path) -> Iterator[WorkerClient]:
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
        reader = connection.makefile("rb")
        frame = reader.readline()
        assert frame, "worker disconnected before ready"
        ready = json.loads(frame)
        client = WorkerClient(connection, ready, process.pid)
        client.reader.close()
        client.reader = reader
        try:
            yield client
        finally:
            client.close()
            try:
                process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                process.kill()
                raise


# ---------------------------------------------------------------------------
# 9. Telemetry
# ---------------------------------------------------------------------------


def test_telemetry_on_ready_and_finished(worker: WorkerClient) -> None:
    expected_py = f"{sys.version_info.major}.{sys.version_info.minor}.{sys.version_info.micro}"
    assert worker.ready["event"] == "ready"
    assert worker.ready["version"] == 1
    assert worker.ready["pid"] == worker.pid
    assert worker.ready["python_version"] == expected_py
    assert isinstance(worker.ready["rss_bytes"], int) and worker.ready["rss_bytes"] > 0

    worker.execute("t1", "1 + 1")
    outputs, outcome, finish = worker.collect("t1")
    assert outcome == "succeeded"
    assert outputs[0]["text"] == "2"
    assert finish["pid"] == worker.pid
    assert finish["python_version"] == expected_py
    assert isinstance(finish["rss_bytes"], int) and finish["rss_bytes"] > 0


# ---------------------------------------------------------------------------
# 1. Top-level await & persistent event loop
# ---------------------------------------------------------------------------


def test_top_level_await_and_persistent_event_loop(worker: WorkerClient) -> None:
    # Final expression await + statements await
    worker.execute(
        "a1",
        """import asyncio
loop_id = id(asyncio.get_running_loop())
q = asyncio.Queue()
await q.put("hello")
await asyncio.sleep(0.01, result=42)""",
    )
    outputs, outcome, _ = worker.collect("a1")
    assert outcome == "succeeded", outputs
    assert outputs[0]["text"] == "42"

    # Persistent event loop across cells shares asyncio.Queue and loop identity
    worker.execute(
        "a2",
        """same_loop = (id(asyncio.get_running_loop()) == loop_id)
item = await q.get()
(same_loop, item)""",
    )
    outputs, outcome, _ = worker.collect("a2")
    assert outcome == "succeeded", outputs
    assert outputs[0]["text"] == "(True, 'hello')"

    # Top-level async for and async with
    worker.execute(
        "a3",
        """async def agen():
    for i in range(3):
        await asyncio.sleep(0.001)
        yield i * 10

class ACtx:
    async def __aenter__(self):
        return 5
    async def __aexit__(self, *args):
        return False

total = 0
async with ACtx() as base:
    async for v in agen():
        total += v
total + base""",
    )
    outputs, outcome, _ = worker.collect("a3")
    assert outcome == "succeeded", outputs
    assert outputs[0]["text"] == "35"

    # Returning a coroutine without `await` does not accidentally await it
    worker.execute(
        "a4",
        """async def unawaited():
    return 123
c = unawaited()
res = type(c).__name__
c.close()
res""",
    )
    outputs, outcome, _ = worker.collect("a4")
    assert outcome == "succeeded", outputs
    assert outputs[0]["text"] == "'coroutine'"

    # Error inside top-level await strips worker & leading asyncio frames
    worker.execute(
        "a5",
        """async def fail_async():
    await asyncio.sleep(0.001)
    raise ValueError("async boom")
await fail_async()""",
    )
    outputs, outcome, _ = worker.collect("a5")
    assert outcome == "failed"
    assert outputs[0]["ename"] == "ValueError"
    joined = "".join(outputs[0]["traceback"])
    assert 'File "<cell>", line 4, in <module>' in joined
    assert 'File "<cell>", line 3, in fail_async' in joined
    assert "_run_coro" not in joined
    assert "worker.py" not in joined


def test_top_level_await_interrupt_recovers_loop(worker: WorkerClient) -> None:
    worker.execute(
        "a-int",
        """import asyncio, sys
sys.stdout.write("sleeping")
await asyncio.sleep(25)""",
    )
    first = worker.read()
    assert first["output"]["text"] == "sleeping"
    start = time.monotonic()
    worker.send_raw({"command": "interrupt", "run": "a-int"})
    outputs, outcome, _ = worker.collect("a-int")
    assert time.monotonic() - start < 3
    assert outcome == "interrupted"
    assert outputs[-1]["ename"] == "KeyboardInterrupt"

    # Event loop stays usable for subsequent top-level await
    worker.execute("a-after", "await asyncio.sleep(0.01, result='recovered')")
    outputs, outcome, _ = worker.collect("a-after")
    assert outcome == "succeeded", outputs
    assert outputs[0]["text"] == "'recovered'"


# ---------------------------------------------------------------------------
# 2. Essential Magics & Shell Escapes
# ---------------------------------------------------------------------------


def test_shell_escapes_interpolation_and_streaming(worker: WorkerClient) -> None:
    worker.execute(
        "sh1",
        """who = "turbobook"
n = 3
!echo hello {who} {n * 2} {{literal}}""",
    )
    outputs, outcome, _ = worker.collect("sh1")
    assert outcome == "succeeded", outputs
    stdout = "".join(o["text"] for o in outputs if o["type"] == "stdout")
    assert stdout.strip() == "hello turbobook 6 {literal}"

    # Non-Python braces (like JSON/awk) remain intact
    worker.execute("sh-json", """!echo '{"k": 1}'""")
    outputs, outcome, _ = worker.collect("sh-json")
    assert outcome == "succeeded", outputs
    stdout = "".join(o["text"] for o in outputs if o["type"] == "stdout")
    assert stdout.strip() == '{"k": 1}'

    # Shell output capture assignment and indented shell inside loop
    worker.execute(
        "sh-loop",
        """lines = !printf "a\\nb\\n"
for i in range(2):
    !echo step-{i}
lines""",
    )
    outputs, outcome, _ = worker.collect("sh-loop")
    assert outcome == "succeeded", outputs
    stdout = "".join(o["text"] for o in outputs if o["type"] == "stdout")
    assert "step-0" in stdout and "step-1" in stdout
    assert outputs[-1]["text"] == "['a', 'b']"


def test_shell_escape_live_stream_and_interrupt(worker: WorkerClient) -> None:
    py = sys.executable
    worker.execute(
        "sh-int",
        f'!{py} -u -c "import time; print(\'shell-started\', flush=True); time.sleep(25)"',
    )
    first = worker.read()
    assert first["run"] == "sh-int"
    assert "shell-started" in first["output"]["text"]

    start = time.monotonic()
    worker.send_raw({"command": "interrupt", "run": "sh-int"})
    outputs, outcome, _ = worker.collect("sh-int")
    assert time.monotonic() - start < 3
    assert outcome == "interrupted"
    assert outputs[-1]["ename"] == "KeyboardInterrupt"

    worker.execute("sh-ok", "!echo after-interrupt")
    outputs, outcome, _ = worker.collect("sh-ok")
    assert outcome == "succeeded"
    assert "after-interrupt" in "".join(o["text"] for o in outputs if o["type"] == "stdout")


def test_line_and_cell_magics(worker: WorkerClient, tmp_path: Path) -> None:
    # %matplotlib inline / widget no-op compatibility
    worker.execute(
        "m-mpl",
        """%matplotlib inline
%matplotlib widget
import os
os.environ.get("MPLBACKEND")""",
    )
    outputs, outcome, _ = worker.collect("m-mpl")
    assert outcome == "succeeded", outputs
    assert outputs[0]["text"] == "'Agg'"

    # %time statement + %time expression
    worker.execute("m-time1", "%time timed_val = sum(range(100))")
    outputs, outcome, _ = worker.collect("m-time1")
    assert outcome == "succeeded", outputs
    stdout = "".join(o["text"] for o in outputs if o["type"] == "stdout")
    assert "CPU times:" in stdout and "Wall time:" in stdout

    worker.execute("m-time2", "%time timed_val + 50")
    outputs, outcome, _ = worker.collect("m-time2")
    assert outcome == "succeeded", outputs
    assert any("Wall time:" in o.get("text", "") for o in outputs if o["type"] == "stdout")
    assert outputs[-1]["text"] == "5000"

    # %%time cell magic
    worker.execute(
        "m-cell-time",
        """%%time
a = 20
b = 22
a + b""",
    )
    outputs, outcome, _ = worker.collect("m-cell-time")
    assert outcome == "succeeded", outputs
    assert any("Wall time:" in o.get("text", "") for o in outputs if o["type"] == "stdout")
    assert outputs[-1]["text"] == "42"

    # %timeit and %%timeit
    worker.execute("m-timeit", "%timeit -n 20 -r 3 1 + 1")
    outputs, outcome, _ = worker.collect("m-timeit")
    assert outcome == "succeeded", outputs
    stdout = "".join(o["text"] for o in outputs if o["type"] == "stdout")
    assert "per loop" in stdout and "3 runs, 20 loops each" in stdout

    worker.execute(
        "m-cell-timeit",
        """%%timeit -n 10 -r 2 base = 5
_ = base * 2""",
    )
    outputs, outcome, _ = worker.collect("m-cell-timeit")
    assert outcome == "succeeded", outputs
    stdout = "".join(o["text"] for o in outputs if o["type"] == "stdout")
    assert "per loop" in stdout and "2 runs, 10 loops each" in stdout

    # %pwd & %cd & %cd -
    subdir = tmp_path / "nested dir"
    subdir.mkdir()
    worker.execute("m-pwd1", "%pwd")
    outputs, outcome, _ = worker.collect("m-pwd1")
    assert outcome == "succeeded"
    assert str(tmp_path.resolve()) in outputs[0]["text"]

    worker.execute("m-cd", f'%cd "{subdir}"')
    outputs, outcome, _ = worker.collect("m-cd")
    assert outcome == "succeeded", outputs
    assert str(subdir.resolve()) in outputs[0]["text"]

    worker.execute("m-pwd2", "%pwd")
    outputs, outcome, _ = worker.collect("m-pwd2")
    assert outcome == "succeeded"
    assert str(subdir.resolve()) in outputs[0]["text"]

    worker.execute("m-cd-back", "%cd -")
    outputs, outcome, _ = worker.collect("m-cd-back")
    assert outcome == "succeeded"
    assert str(tmp_path.resolve()) in outputs[0]["text"]

    # %env set, get, list
    worker.execute("m-env-set", "%env TB_M5_TEST=hello world")
    outputs, outcome, _ = worker.collect("m-env-set")
    assert outcome == "succeeded"
    assert "TB_M5_TEST=hello world" in outputs[0]["text"]

    worker.execute("m-env-get", "%env TB_M5_TEST")
    outputs, outcome, _ = worker.collect("m-env-get")
    assert outcome == "succeeded"
    assert outputs[0]["text"] == "'hello world'"

    worker.execute("m-env-all", "e = %env\ne['TB_M5_TEST']")
    outputs, outcome, _ = worker.collect("m-env-all")
    assert outcome == "succeeded", outputs
    assert outputs[0]["text"] == "'hello world'"

    # Also test bare %env
    worker.execute("m-env-bare", "%env")
    outputs, outcome, _ = worker.collect("m-env-bare")
    assert outcome == "succeeded"
    assert "TB_M5_TEST" in outputs[0]["text"]

    # %time and %%time work with top-level await
    worker.execute("m-time-await", "import asyncio\n%time await asyncio.sleep(0.01, result=7)")
    outputs, outcome, _ = worker.collect("m-time-await")
    assert outcome == "succeeded", outputs
    assert any("Wall time:" in o.get("text", "") for o in outputs if o["type"] == "stdout")
    assert outputs[-1]["text"] == "7"

    worker.execute("m-cell-time-await", "%%time\nawait asyncio.sleep(0.01, result=9)")
    outputs, outcome, _ = worker.collect("m-cell-time-await")
    assert outcome == "succeeded", outputs
    assert any("Wall time:" in o.get("text", "") for o in outputs if o["type"] == "stdout")
    assert outputs[-1]["text"] == "9"

    # %whos and %reset -f
    worker.execute("m-whos1", "%whos")
    outputs, outcome, _ = worker.collect("m-whos1")
    assert outcome == "succeeded"
    whos_text = "".join(o["text"] for o in outputs if o["type"] == "stdout")
    assert "timed_val" in whos_text and "int" in whos_text

    worker.execute("m-reset", "%reset -f")
    outputs, outcome, _ = worker.collect("m-reset")
    assert outcome == "succeeded"

    worker.execute("m-whos2", "%whos")
    outputs, outcome, _ = worker.collect("m-whos2")
    assert outcome == "succeeded"
    whos_empty = "".join(o["text"] for o in outputs if o["type"] == "stdout")
    assert "empty" in whos_empty.lower()

    # _tb and display survive %reset -f
    worker.execute("m-post-reset", "(callable(display), hasattr(_tb, 'slider'))")
    outputs, outcome, _ = worker.collect("m-post-reset")
    assert outcome == "succeeded", outputs
    assert outputs[0]["text"] == "(True, True)"


def test_pip_magic_runs_against_sys_executable(worker: WorkerClient) -> None:
    if importlib.util.find_spec("pip") is None:
        pytest.skip("pip not installed in test python")
    worker.execute("m-pip", "%pip --version")
    outputs, outcome, _ = worker.collect("m-pip")
    assert outcome == "succeeded", outputs
    stdout = "".join(o["text"] for o in outputs if o["type"] == "stdout")
    assert "pip " in stdout


def test_preprocessor_preserves_multiline_strings_and_brackets(worker: WorkerClient) -> None:
    worker.execute(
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
    outputs, outcome, _ = worker.collect("m-safe")
    assert outcome == "succeeded", outputs
    assert outputs[0]["text"] == "(True, True, 1)"


# ---------------------------------------------------------------------------
# 3. Interactive input() & getpass.getpass()
# ---------------------------------------------------------------------------


def test_input_and_getpass(worker: WorkerClient) -> None:
    worker.execute(
        "in1",
        """import getpass
name = input("Your name: ")
secret = getpass.getpass("Secret: ")
(name, secret)""",
    )
    req1 = worker.read()
    assert req1 == {
        "event": "stdin_request",
        "run": "in1",
        "prompt": "Your name: ",
        "password": False,
    }
    worker.send_raw({"command": "stdin_reply", "run": "in1", "text": "Alice\n"})

    req2 = worker.read()
    assert req2 == {
        "event": "stdin_request",
        "run": "in1",
        "prompt": "Secret: ",
        "password": True,
    }
    worker.send_raw({"command": "stdin_reply", "run": "in1", "text": "s3cr3t"})

    outputs, outcome, _ = worker.collect("in1")
    assert outcome == "succeeded", outputs
    assert outputs[0]["text"] == "('Alice', 's3cr3t')"


def test_input_interrupt_raises_keyboard_interrupt(worker: WorkerClient) -> None:
    worker.execute("in-int", 'input("Waiting: ")')
    req = worker.read()
    assert req["event"] == "stdin_request"
    assert req["run"] == "in-int"

    start = time.monotonic()
    worker.send_raw({"command": "interrupt", "run": "in-int"})
    outputs, outcome, _ = worker.collect("in-int")
    assert time.monotonic() - start < 2
    assert outcome == "interrupted"
    assert outputs[-1]["ename"] == "KeyboardInterrupt"

    # Worker remains healthy afterward
    worker.execute("in-after", "6 * 7")
    outputs, outcome, _ = worker.collect("in-after")
    assert outcome == "succeeded"
    assert outputs[0]["text"] == "42"


# ---------------------------------------------------------------------------
# 4. Live Variable Introspection
# ---------------------------------------------------------------------------


def test_inspect_vars_filtering_metadata_clipping_and_cap(worker: WorkerClient) -> None:
    worker.execute(
        "v1",
        """import math
from pathlib import Path
from math import sqrt

count = 42
long_text = "x" * 300
class VerboseObj:
    def __repr__(self):
        return "V" * 300
verbose_obj = VerboseObj()
items = [1, 2, 3, 4]
def user_fn(a):
    return a + 1
""",
    )
    _, outcome, _ = worker.collect("v1")
    assert outcome == "succeeded"

    worker.send_raw({"command": "inspect_vars", "request_id": "req-vars-1"})
    resp = worker.read()
    assert resp["event"] == "variables"
    assert resp["request_id"] == "req-vars-1"

    by_name = {v["name"]: v for v in resp["variables"]}
    # Sorted by name
    names = [v["name"] for v in resp["variables"]]
    assert names == sorted(names)

    # Excludes dunders, _tb, display, imported modules, imported functions/classes
    for excluded in ("__name__", "__builtins__", "__turbobook_magic__", "_tb", "display", "math", "Path", "sqrt"):
        assert excluded not in by_name

    assert by_name["count"]["type_name"] == "int"
    assert by_name["count"]["module"] == "builtins"
    assert by_name["count"]["preview"] == "42"
    assert isinstance(by_name["count"]["size_bytes"], int)
    assert by_name["count"]["columns"] == []

    assert by_name["items"]["type_name"] == "list"
    assert by_name["items"]["shape"] == "4"

    # Preview clipped to <= 120 bytes/chars
    assert len(by_name["long_text"]["preview"]) <= 120
    assert len(by_name["long_text"]["preview"].encode("utf-8")) <= 120
    assert "..." in by_name["long_text"]["preview"]
    assert len(by_name["verbose_obj"]["preview"]) <= 120
    assert len(by_name["verbose_obj"]["preview"].encode("utf-8")) <= 120
    assert "..." in by_name["verbose_obj"]["preview"]

    assert by_name["user_fn"]["type_name"] == "function"

    # Test 200-variable cap
    worker.execute("v-cap", "for i in range(230): globals()[f'v_{i:03d}'] = i")
    _, outcome, _ = worker.collect("v-cap")
    assert outcome == "succeeded"

    worker.send_raw({"command": "inspect_vars", "request_id": "req-vars-cap"})
    resp2 = worker.read()
    assert resp2["event"] == "variables"
    assert resp2["request_id"] == "req-vars-cap"
    assert len(resp2["variables"]) == 200
    assert [v["name"] for v in resp2["variables"]] == sorted(v["name"] for v in resp2["variables"])


@pytest.mark.skipif(not _can_import("polars"), reason="Polars is optional")
def test_inspect_vars_polars_dataframe_columns(worker: WorkerClient) -> None:
    worker.execute("v-pl", 'import polars as pl\ndf = pl.DataFrame({"id": [1, 2], "name": ["a", "b"]})')
    _, outcome, _ = worker.collect("v-pl")
    assert outcome == "succeeded"

    worker.send_raw({"command": "inspect_vars", "request_id": "req-pl"})
    resp = worker.read()
    by_name = {v["name"]: v for v in resp["variables"]}
    assert "df" in by_name
    assert by_name["df"]["type_name"] == "DataFrame"
    assert by_name["df"]["shape"] == "(2, 2)"
    assert by_name["df"]["columns"] == [["id", "Int64"], ["name", "String"]]


# ---------------------------------------------------------------------------
# 5. Live Runtime Completions
# ---------------------------------------------------------------------------


def test_runtime_completions(worker: WorkerClient) -> None:
    worker.execute(
        "c-setup",
        """import math

class Greeter:
    def greet(self, who: str, loud: bool = False) -> str:
        return who

my_variable = 123
def my_func(alpha: int, beta: str = "x") -> int:
    return alpha

greeter = Greeter()
config = {"host": "localhost", "home_dir": "/tmp", "port": 5432}
""",
    )
    _, outcome, _ = worker.collect("c-setup")
    assert outcome == "succeeded"

    # Global identifiers & live inspect.signature
    worker.send_raw({"command": "complete", "request_id": "c1", "code": "my_", "line": 0, "col": 3})
    r1 = worker.read()
    assert r1["event"] == "completions" and r1["request_id"] == "c1"
    by_label = {item["label"]: item for item in r1["items"]}
    assert "my_variable" in by_label
    assert "my_func" in by_label
    assert by_label["my_func"]["source"] == "runtime"
    assert by_label["my_func"]["kind"] == "function"
    assert "alpha: int" in (by_label["my_func"]["detail"] or "")

    # Builtins & keywords
    worker.send_raw({"command": "complete", "request_id": "c2", "code": "isinst", "line": 0, "col": 6})
    r2 = worker.read()
    assert any(item["label"] == "isinstance" and item["source"] == "runtime" for item in r2["items"])

    # Attribute chains + live method signature
    worker.send_raw({"command": "complete", "request_id": "c3", "code": "greeter.gr", "line": 0, "col": 10})
    r3 = worker.read()
    by_label = {item["label"]: item for item in r3["items"]}
    assert "greet" in by_label
    assert by_label["greet"]["kind"] == "method"
    assert "who: str" in (by_label["greet"]["detail"] or "")

    # Module attribute chain on multiline code
    worker.send_raw(
        {"command": "complete", "request_id": "c4", "code": "x = 1\nmath.sq", "line": 1, "col": 7}
    )
    r4 = worker.read()
    assert any(item["label"] == "sqrt" for item in r4["items"])

    # Dict keys
    worker.send_raw({"command": "complete", "request_id": "c5", "code": 'config["ho', "line": 0, "col": 10})
    r5 = worker.read()
    labels = [item["label"] for item in r5["items"]]
    assert "host" in labels and "home_dir" in labels and "port" not in labels
    assert all(item["kind"] == "key" and item["source"] == "runtime" for item in r5["items"])


def test_runtime_completions_dataframe_and_table_columns(worker: WorkerClient) -> None:
    # Works deterministically via SQLite -> into binding (Polars DataFrame or _TableResult)
    worker.execute_sql(
        "c-sql",
        "SELECT 1 AS user_id, 'a@b.com' AS user_email, 99 AS score",
        connection={"type": "sqlite", "path": ":memory:"},
        into="users_df",
    )
    _, outcome, _ = worker.collect("c-sql")
    assert outcome == "succeeded"

    # df["prefix
    worker.send_raw({"command": "complete", "request_id": "cd1", "code": 'users_df["us', "line": 0, "col": 12})
    r1 = worker.read()
    labels = [item["label"] for item in r1["items"]]
    assert "user_id" in labels and "user_email" in labels and "score" not in labels
    assert all(item["kind"] == "column" for item in r1["items"])

    # df[["col1", "prefix
    worker.send_raw(
        {"command": "complete", "request_id": "cd2", "code": 'users_df[["user_id", "sc', "line": 0, "col": 24}
    )
    r2 = worker.read()
    assert [item["label"] for item in r2["items"]] == ["score"]

    # df.prefix
    worker.send_raw({"command": "complete", "request_id": "cd3", "code": "users_df.us", "line": 0, "col": 11})
    r3 = worker.read()
    by_label = {item["label"]: item for item in r3["items"]}
    assert "user_id" in by_label and by_label["user_id"]["kind"] == "column"
    assert "user_email" in by_label and by_label["user_email"]["kind"] == "column"


# ---------------------------------------------------------------------------
# 6. Richer MIME Capture
# ---------------------------------------------------------------------------


def test_rich_mime_capture_svg_markdown_latex_json(worker: WorkerClient) -> None:
    worker.execute(
        "mime1",
        """class RichObj:
    def _repr_svg_(self):
        return '<svg xmlns="http://www.w3.org/2000/svg"><circle r="5"/></svg>'
    def _repr_markdown_(self):
        return "# Title\\n\\n**bold**"
    def _repr_latex_(self):
        return r"$$E = mc^2$$"
    def _repr_json_(self):
        return ({"answer": 42, "tags": ["a", "b"]}, {"expanded": True})

RichObj()""",
    )
    outputs, outcome, _ = worker.collect("mime1")
    assert outcome == "succeeded", outputs
    data = outputs[0]["data"]
    assert "<svg" in data["image/svg+xml"]
    assert data["text/markdown"] == "# Title\n\n**bold**"
    assert data["text/latex"] == r"$$E = mc^2$$"
    assert json.loads(data["application/json"]) == {"answer": 42, "tags": ["a", "b"]}
    assert "text/plain" in data

    # Displaying the class itself (not an instance) does not fail calling unbound _repr_*_
    worker.execute("mime-cls", "RichObj")
    outputs, outcome, _ = worker.collect("mime-cls")
    assert outcome == "succeeded", outputs
    assert "RichObj" in outputs[0]["text"]
    assert "image/svg+xml" not in outputs[0]["data"]


@pytest.mark.skipif(not _can_import("PIL"), reason="Pillow is optional")
def test_pil_image_auto_encoded_as_png(worker: WorkerClient) -> None:
    worker.execute(
        "mime-pil",
        """from PIL import Image
Image.new("RGB", (16, 12), color=(255, 0, 0))""",
    )
    outputs, outcome, _ = worker.collect("mime-pil")
    assert outcome == "succeeded", outputs
    data = outputs[0]["data"]
    assert "image/png" in data
    raw = base64.b64decode(data["image/png"], validate=True)
    assert raw.startswith(PNG_SIGNATURE)


# ---------------------------------------------------------------------------
# 7. SQL Cell Execution & Schema Introspection
# ---------------------------------------------------------------------------


def test_sqlite_sql_execution_into_binding_and_schema(worker: WorkerClient, tmp_path: Path) -> None:
    # Persistent :memory: SQLite multi-statement script
    mem_conn = {"name": "mem_test", "type": "sqlite", "path": ":memory:"}
    worker.execute_sql(
        "sql1",
        """CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, score REAL);
INSERT INTO users VALUES (1, 'Alice', 98.5), (2, 'Bob', 87.0);
SELECT id, name, score FROM users ORDER BY id;""",
        connection=mem_conn,
        into="users_tbl",
    )
    outputs, outcome, _ = worker.collect("sql1")
    assert outcome == "succeeded", outputs
    table = json.loads(outputs[0]["data"][TABLE_MIME])
    assert table["total_rows"] == 2
    assert table["total_columns"] == 3
    assert [c["name"] for c in table["columns"]] == ["id", "name", "score"]
    assert table["rows"] == [[1, "Alice", 98.5], [2, "Bob", 87.0]]

    # Bound `into` variable is usable in Python and visible in inspect_vars
    worker.execute("sql-py", "len(users_tbl)")
    outputs, outcome, _ = worker.collect("sql-py")
    assert outcome == "succeeded", outputs
    assert outputs[0]["text"] == "2"

    # Persistent :memory: table survives across SQL cells
    worker.execute_sql("sql2", "SELECT COUNT(*) AS n FROM users", connection=mem_conn)
    outputs, outcome, _ = worker.collect("sql2")
    assert outcome == "succeeded", outputs
    table2 = json.loads(outputs[0]["data"][TABLE_MIME])
    assert table2["rows"] == [[2]]

    # Schema introspection on persistent :memory: SQLite
    worker.send_raw({"command": "introspect_schema", "request_id": "sch1", "connection": mem_conn})
    sch = worker.read()
    assert sch["event"] == "schema"
    assert sch["request_id"] == "sch1"
    assert sch["tables"] == [
        {
            "name": "users",
            "catalog": None,
            "schema": "main",
            "table": "users",
            "columns": [
                {"name": "id", "dtype": "INTEGER"},
                {"name": "name", "dtype": "TEXT"},
                {"name": "score", "dtype": "REAL"},
            ],
        }
    ]

    # File-backed SQLite database
    db_file = tmp_path / "app.db"
    with sqlite3.connect(db_file) as conn:
        conn.execute("CREATE TABLE orders (order_id INTEGER, total REAL)")
        conn.execute("INSERT INTO orders VALUES (10, 49.99)")
        conn.commit()

    file_conn = {"name": "file_db", "type": "sqlite", "path": str(db_file)}
    worker.execute_sql("sql-file", "SELECT * FROM orders", connection=file_conn)
    outputs, outcome, _ = worker.collect("sql-file")
    assert outcome == "succeeded", outputs
    table3 = json.loads(outputs[0]["data"][TABLE_MIME])
    assert table3["rows"] == [[10, 49.99]]

    worker.send_raw({"command": "introspect_schema", "request_id": "sch2", "connection": file_conn})
    sch2 = worker.read()
    assert sch2["event"] == "schema"
    assert sch2["tables"][0]["name"] == "orders"
    assert [c["name"] for c in sch2["tables"][0]["columns"]] == ["order_id", "total"]


def test_sql_missing_driver_reports_helpful_error(worker: WorkerClient) -> None:
    worker.execute_sql(
        "sql-bad",
        "SELECT 1",
        connection={"type": "unsupported_db"},
    )
    outputs, outcome, _ = worker.collect("sql-bad")
    assert outcome == "failed"
    assert "Unsupported SQL connection type" in outputs[0]["evalue"]

    # introspect_schema returns schema event with error rather than hanging
    worker.send_raw(
        {
            "command": "introspect_schema",
            "request_id": "sch-err",
            "connection": {"type": "unsupported_db"},
        }
    )
    resp = worker.read()
    assert resp["event"] == "schema"
    assert resp["request_id"] == "sch-err"
    assert resp["tables"] == []
    assert "error" in resp


def test_sql_statement_splitter_and_table_result_unit() -> None:
    mod = _load_worker_module()
    stmts = mod._split_sql_statements(
        """-- leading comment; not a split
        CREATE TABLE t (a TEXT);
        INSERT INTO t VALUES ('semi;colon''s here');
        /* block ; comment */
        SELECT $$dollar;quoted$$, a FROM t;"""
    )
    assert len(stmts) == 3
    assert stmts[0].endswith("CREATE TABLE t (a TEXT)")
    assert "'semi;colon''s here'" in stmts[1]
    assert "$$dollar;quoted$$" in stmts[2]

    # _TableResult acts as list of dicts and renders TABLE_MIME
    tr = mod._TableResult(["id", "name"], ["integer", "text"], [(1, "Alice"), (2, "Bob")])
    assert len(tr) == 2
    assert tr[0] == {"id": 1, "name": "Alice"}
    assert tr.shape == (2, 2)
    rep = mod._representation(tr)
    assert TABLE_MIME in rep
    parsed = json.loads(rep[TABLE_MIME])
    assert parsed["rows"] == [[1, "Alice"], [2, "Bob"]]


def test_duckdb_mock_registration_and_schema_unit(monkeypatch: pytest.MonkeyPatch) -> None:
    mod = _load_worker_module()

    class FakeRelation:
        def __init__(self, desc: list[tuple[str, str]], rows: list[tuple[Any, ...]]) -> None:
            self.description = desc
            self._rows = rows

        def fetchall(self) -> list[tuple[Any, ...]]:
            return list(self._rows)

    class FakeDuckDBConn:
        def __init__(self) -> None:
            self.registered: dict[str, Any] = {}
            self.queries: list[str] = []

        def register(self, name: str, obj: Any) -> None:
            self.registered[name] = obj

        def execute(self, sql: str) -> FakeRelation:
            self.queries.append(sql)
            if "information_schema.columns" in sql:
                return FakeRelation(
                    [("table_name", "VARCHAR"), ("column_name", "VARCHAR"), ("data_type", "VARCHAR")],
                    [("events", "id", "BIGINT"), ("events", "kind", "VARCHAR")],
                )
            return FakeRelation([("region", "VARCHAR"), ("rev", "BIGINT")], [("US", 100), ("EU", 250)])

        def close(self) -> None:
            pass

    fake_conn = FakeDuckDBConn()
    fake_mod = type(sys)("duckdb")
    fake_mod.connect = lambda path: fake_conn  # type: ignore[attr-defined]
    monkeypatch.setitem(sys.modules, "duckdb", fake_mod)

    # Use a fake pandas DataFrame type so registration works even without pandas installed
    class FakeDF:
        shape = (2, 2)
        columns = ["region", "rev"]
        dtypes = ["str", "int64"]

    fake_pandas = type(sys)("pandas")
    fake_pandas.DataFrame = FakeDF  # type: ignore[attr-defined]
    monkeypatch.setitem(sys.modules, "pandas", fake_pandas)

    ns: dict[str, Any] = {"sales": FakeDF(), "_ignored": FakeDF()}
    emitted: list[dict[str, Any]] = []
    cap = mod._Capture("run-ddb", emitted.append)
    engine = mod._SqlEngine()

    # connection=None defaults to duckdb and auto-registers `sales`
    engine.execute("SELECT region, rev FROM sales", None, ns, "out_df", cap)
    assert "sales" in fake_conn.registered
    assert "_ignored" not in fake_conn.registered
    assert len(emitted) == 1
    tbl = json.loads(emitted[0]["output"]["data"][TABLE_MIME])
    assert tbl["rows"] == [["US", 100], ["EU", 250]]

    # Schema introspection returns information_schema tables + registered DataFrames
    tables = engine.introspect_schema(None, ns)
    by_name = {t["name"]: t["columns"] for t in tables}
    assert by_name["events"] == [{"name": "id", "dtype": "BIGINT"}, {"name": "kind", "dtype": "VARCHAR"}]
    assert by_name["sales"] == [{"name": "region", "dtype": "str"}, {"name": "rev", "dtype": "int64"}]


def test_uv_magic_targets_sys_executable_unit(monkeypatch: pytest.MonkeyPatch) -> None:
    mod = _load_worker_module()
    captured_calls: list[tuple[Any, dict[str, str] | None]] = []

    class DummyWorker:
        namespace: dict[str, Any] = {}
        capture = None

    runner = mod._MagicRunner(DummyWorker())
    monkeypatch.setattr(mod.shutil, "which", lambda name: "/usr/local/bin/uv" if name == "uv" else None)

    def fake_run(args: Any, *, shell: bool, capture_output: bool = False, env: dict[str, str] | None = None) -> None:
        assert shell is False
        captured_calls.append((list(args), env))

    monkeypatch.setattr(runner, "_run_subprocess", fake_run)
    runner.line("uv", "pip install httpx")
    assert len(captured_calls) == 1
    argv, env = captured_calls[0]
    assert argv == ["/usr/local/bin/uv", "pip", "install", "--python", sys.executable, "httpx"]
    assert env is not None and env["UV_PYTHON"] == sys.executable


@pytest.mark.skipif(not _can_import("numpy"), reason="NumPy is optional")
def test_runtime_completions_numpy_module_chain(worker: WorkerClient) -> None:
    worker.execute("c-np", "import numpy as np")
    _, outcome, _ = worker.collect("c-np")
    assert outcome == "succeeded"

    worker.send_raw({"command": "complete", "request_id": "c-np1", "code": "np.lin", "line": 0, "col": 6})
    resp = worker.read()
    by_label = {item["label"]: item for item in resp["items"]}
    assert "linspace" in by_label
    assert by_label["linspace"]["source"] == "runtime"
    assert "start" in (by_label["linspace"]["detail"] or "")


@pytest.mark.skipif(not _can_import("duckdb"), reason="DuckDB is optional")
def test_duckdb_default_connection_and_dataframe_registration(worker: WorkerClient) -> None:
    if not _can_import("polars"):
        pytest.skip("Polars needed to test DataFrame registration without pandas")
    worker.execute(
        "ddb-df",
        'import polars as pl\nsales = pl.DataFrame({"region": ["US", "EU"], "rev": [100, 250]})',
    )
    _, outcome, _ = worker.collect("ddb-df")
    assert outcome == "succeeded"

    # connection=None defaults to DuckDB and auto-registers `sales` from namespace!
    worker.execute_sql(
        "ddb-q",
        "SELECT region, rev * 2 AS doubled FROM sales ORDER BY rev DESC",
        connection=None,
        into="top_sales",
    )
    outputs, outcome, _ = worker.collect("ddb-q")
    assert outcome == "succeeded", outputs
    table = json.loads(outputs[0]["data"][TABLE_MIME])
    assert table["rows"] == [["EU", 500], ["US", 200]]

    worker.send_raw({"command": "introspect_schema", "request_id": "ddb-sch", "connection": None})
    sch = worker.read()
    assert sch["event"] == "schema"
    assert any(t["name"] == "sales" for t in sch["tables"])


# ---------------------------------------------------------------------------
# 8. Lightweight _tb Widget & Display API
# ---------------------------------------------------------------------------


def test_tb_widgets_updates_and_helpers(worker: WorkerClient) -> None:
    worker.execute(
        "w1",
        """w_in = _tb.input("Name", value="Alice")
w_sel = _tb.select("Mode", ["fast", "accurate"])
w_sl = _tb.slider("Steps", min=0, max=100, step=5, value=25)
w_cb = _tb.checkbox("Verbose", value=False)
w_cb""",
    )
    outputs, outcome, _ = worker.collect("w1")
    assert outcome == "succeeded", outputs
    # Exactly 4 widget outputs (returning w_cb as final expression does not duplicate it!)
    assert len(outputs) == 4
    payloads = [json.loads(o["data"][WIDGET_MIME]) for o in outputs]
    assert [p["kind"] for p in payloads] == ["input", "select", "slider", "checkbox"]
    assert payloads[0]["label"] == "Name" and payloads[0]["value"] == "Alice"
    assert payloads[1]["options"] == ["fast", "accurate"] and payloads[1]["value"] == "fast"
    assert payloads[2]["min"] == 0 and payloads[2]["max"] == 100 and payloads[2]["step"] == 5
    assert payloads[3]["value"] is False

    # Push live widget_update commands
    worker.send_raw({"command": "widget_update", "widget_id": payloads[0]["widget_id"], "value": "Bob"})
    worker.send_raw({"command": "widget_update", "widget_id": payloads[1]["widget_id"], "value": "accurate"})
    worker.send_raw({"command": "widget_update", "widget_id": payloads[2]["widget_id"], "value": 80})
    worker.send_raw({"command": "widget_update", "widget_id": payloads[3]["widget_id"], "value": True})

    worker.execute("w2", "(w_in.value, w_sel.value, w_sl.value, w_cb.value)")
    outputs, outcome, _ = worker.collect("w2")
    assert outcome == "succeeded", outputs
    assert outputs[0]["text"] == "('Bob', 'accurate', 80, True)"

    # _tb.progress, _tb.markdown, _tb.display
    worker.execute(
        "w3",
        """_tb.progress(3, 10, label="Epoch")
_tb.markdown("## Summary\\nDone!")
_tb.display({"ok": True})""",
    )
    outputs, outcome, _ = worker.collect("w3")
    assert outcome == "succeeded", outputs
    assert len(outputs) == 3

    prog = json.loads(outputs[0]["data"][WIDGET_MIME])
    assert prog == {"kind": "progress", "current": 3, "total": 10, "percent": 30.0, "label": "Epoch"}
    assert "Epoch: 3/10 (30%)" in outputs[0]["text"]

    assert outputs[1]["data"]["text/markdown"] == "## Summary\nDone!"
    assert outputs[2]["text"] == "{'ok': True}"


def test_sql_error_and_schema_error_scrub_credentials(worker: WorkerClient) -> None:
    secret_pw = "super-secret-pg-password-9988"
    spec = {
        "name": "secret_db",
        "type": "unsupported_driver_for_secret_test",
        "path": f"postgres://alice:{secret_pw}@db.internal:5432/prod",
        "password": secret_pw,
    }
    worker.execute_sql("sec-1", "SELECT 1", connection=spec)
    outputs, outcome, _ = worker.collect("sec-1")
    assert outcome == "failed"
    assert secret_pw not in json.dumps(outputs)

    mod = _load_worker_module()
    scrubbed = mod._scrub_sql_secrets(
        f"connection failed for postgres://alice:{secret_pw}@db.internal/prod (pw={secret_pw})",
        spec,
    )
    assert secret_pw not in scrubbed
    assert "[REDACTED]" in scrubbed


def test_sqlite_memory_rollback_on_failed_multistatement(worker: WorkerClient) -> None:
    mem_conn = {"name": "rollback_mem", "type": "sqlite", "path": ":memory:"}
    worker.execute_sql(
        "rb-setup",
        "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT)",
        connection=mem_conn,
    )
    _, outcome, _ = worker.collect("rb-setup")
    assert outcome == "succeeded"

    # Statement 1 inserts a row; statement 2 fails -> statement 1 MUST be rolled back.
    worker.execute_sql(
        "rb-fail",
        "INSERT INTO items VALUES (1, 'ghost'); SELECT * FROM missing_table;",
        connection=mem_conn,
    )
    _, outcome, _ = worker.collect("rb-fail")
    assert outcome == "failed"

    # Next unrelated cell commits cleanly and MUST NOT commit the failed cell's write.
    worker.execute_sql("rb-check", "SELECT COUNT(*) AS n FROM items", connection=mem_conn)
    outputs, outcome, _ = worker.collect("rb-check")
    assert outcome == "succeeded", outputs
    table = json.loads(outputs[0]["data"][TABLE_MIME])
    assert table["rows"] == [[0]]


def test_duckdb_unregisters_deleted_and_reset_dataframes(monkeypatch: pytest.MonkeyPatch) -> None:
    mod = _load_worker_module()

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

    fake_conn = FakeDuckDBConn()
    fake_mod = type(sys)("duckdb")
    fake_mod.connect = lambda _path: fake_conn  # type: ignore[attr-defined]
    monkeypatch.setitem(sys.modules, "duckdb", fake_mod)

    class FakeDF:
        shape = (1, 1)
        columns = ["x"]
        dtypes = ["int64"]

    fake_pandas = type(sys)("pandas")
    fake_pandas.DataFrame = FakeDF  # type: ignore[attr-defined]
    monkeypatch.setitem(sys.modules, "pandas", fake_pandas)

    ns: dict[str, Any] = {"df_a": FakeDF(), "df_b": FakeDF()}
    emitted: list[dict[str, Any]] = []
    cap = mod._Capture("run-unreg", emitted.append)
    engine = mod._SqlEngine()

    # Without `into`, fetchmany(101) is used instead of fetchall().
    engine.execute("SELECT 1", None, ns, None, cap)
    assert set(fake_conn.registered) == {"df_a", "df_b"}
    assert fake_conn.last_rel is not None
    assert not fake_conn.last_rel.fetchall_called
    assert fake_conn.last_rel.fetchmany_sizes == [101]
    preview = json.loads(emitted[-1]["output"]["data"][TABLE_MIME])
    assert len(preview["rows"]) == 100
    assert preview["total_rows"] == 100 and preview["omitted_rows"] == 0
    assert preview["row_count_exact"] is False and preview["has_more"] is True
    assert "100+ rows" in emitted[-1]["output"]["data"]["text/plain"]

    # Deleting `df_a` and rebinding `df_b` to a non-DF unregisters both on next query.
    del ns["df_a"]
    ns["df_b"] = 123
    ns["df_c"] = FakeDF()
    engine.execute("SELECT 1", None, ns, "bound_df", cap)
    assert fake_conn.last_rel.fetchall_called
    assert set(fake_conn.registered) == {"df_c"}
    assert {"df_a", "df_b"}.issubset(set(fake_conn.unregistered))

    # Resetting namespace bindings unregisters `df_c` without dropping the memory connection.
    engine.reset_namespace_bindings()
    assert "df_c" in fake_conn.unregistered
    assert fake_conn.registered == {}
    assert ("duckdb", ":memory:") in engine._memory_conns


def test_sqlite_bounded_fetchmany_without_into_and_full_with_into(worker: WorkerClient) -> None:
    mem_conn = {"name": "bounded_mem", "type": "sqlite", "path": ":memory:"}
    worker.execute_sql(
        "b-no-into",
        "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 250) SELECT x FROM cnt",
        connection=mem_conn,
    )
    outputs, outcome, _ = worker.collect("b-no-into")
    assert outcome == "succeeded", outputs
    table = json.loads(outputs[0]["data"][TABLE_MIME])
    assert len(table["rows"]) == 100
    assert table["total_rows"] == 100
    assert table["omitted_rows"] == 0
    assert table["row_count_exact"] is False
    assert table["has_more"] is True
    assert "100+ rows" in outputs[0]["data"]["text/plain"]

    # Exact 100-row query reports exact count with has_more=False.
    worker.execute_sql(
        "b-exact-100",
        "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 100) SELECT x FROM cnt",
        connection=mem_conn,
    )
    outputs_eq, outcome_eq, _ = worker.collect("b-exact-100")
    assert outcome_eq == "succeeded", outputs_eq
    table_eq = json.loads(outputs_eq[0]["data"][TABLE_MIME])
    assert len(table_eq["rows"]) == 100
    assert table_eq["total_rows"] == 100
    assert table_eq["row_count_exact"] is True
    assert table_eq["has_more"] is False

    worker.execute_sql(
        "b-with-into",
        "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 250) SELECT x FROM cnt",
        connection=mem_conn,
        into="all_rows",
    )
    outputs, outcome, _ = worker.collect("b-with-into")
    assert outcome == "succeeded", outputs
    table2 = json.loads(outputs[0]["data"][TABLE_MIME])
    assert table2["total_rows"] == 250
    assert table2["omitted_rows"] == 150
    assert table2["row_count_exact"] is True
    assert table2["has_more"] is False
    worker.execute("b-len", "len(all_rows)")
    outputs, outcome, _ = worker.collect("b-len")
    assert outcome == "succeeded" and outputs[0]["text"] == "250"


def test_widgets_strong_bounded_registry_preserves_unassigned_and_reassigned(worker: WorkerClient) -> None:
    # Unassigned displayed widget and reassigned variable widget BOTH stay alive across GC and receive updates.
    worker.execute(
        "wg1",
        """import gc, weakref
u_ref = weakref.ref(_tb.slider("Demo", 0, 10, value=1))
w = _tb.slider("Alpha", 0, 10, value=1)
old_ref = weakref.ref(w)
w = _tb.slider("Alpha", 0, 10, value=2)
gc.collect()
w""",
    )
    outputs, outcome, _ = worker.collect("wg1")
    assert outcome == "succeeded", outputs
    p_unassigned = json.loads(outputs[0]["data"][WIDGET_MIME])
    p_old = json.loads(outputs[1]["data"][WIDGET_MIME])
    p_new = json.loads(outputs[2]["data"][WIDGET_MIME])
    worker.send_raw({"command": "widget_update", "widget_id": p_unassigned["widget_id"], "value": 8})
    worker.send_raw({"command": "widget_update", "widget_id": p_old["widget_id"], "value": 9})
    worker.send_raw({"command": "widget_update", "widget_id": p_new["widget_id"], "value": 7})
    worker.execute("wg2", "(u_ref() is not None, u_ref().value, old_ref() is not None, old_ref().value, w.value)")
    outputs, outcome, _ = worker.collect("wg2")
    assert outcome == "succeeded", outputs
    assert outputs[0]["text"] == "(True, 8, True, 9, 7)"

    # Bounded cap evicts oldest past MAX_WIDGETS, and %reset clears strong refs.
    worker.execute(
        "wg-cap",
        """for i in range(260):
    _tb.slider(f"S{i}", 0, 10, value=i)
import gc; gc.collect()""",
    )
    _, outcome, _ = worker.collect("wg-cap")
    assert outcome == "succeeded"
    worker.execute("wg-cap-check", "(u_ref() is None, old_ref() is None)")
    outputs, outcome, _ = worker.collect("wg-cap-check")
    assert outcome == "succeeded", outputs
    assert outputs[-1]["text"] == "(True, True)"

    worker.execute("wg-pre-reset", 'kept = _tb.slider("ResetMe", 0, 10, value=3)')
    outputs, outcome, _ = worker.collect("wg-pre-reset")
    assert outcome == "succeeded", outputs
    wid = json.loads(outputs[0]["data"][WIDGET_MIME])["widget_id"]
    worker.execute("wg-reset", "%reset -f")
    _, outcome, _ = worker.collect("wg-reset")
    assert outcome == "succeeded"
    # Sending update for cleared widget is safely ignored without error.
    worker.send_raw({"command": "widget_update", "widget_id": wid, "value": 5})
    worker.execute("wg-after", "1 + 1")
    outputs, outcome, _ = worker.collect("wg-after")
    assert outcome == "succeeded" and outputs[0]["text"] == "2"


def test_duckdb_failed_reregistration_unregisters_stale_view_and_keeps_tracking(
    worker: WorkerClient, monkeypatch: pytest.MonkeyPatch,
) -> None:
    pytest.importorskip("duckdb")
    pytest.importorskip("pandas")

    # End-to-end live DuckDB regression: [41] -> empty DF -> del df -> %reset -f.
    worker.execute("ddb-init", 'import pandas as pd; df = pd.DataFrame({"x": [41]})')
    _, outcome, _ = worker.collect("ddb-init")
    assert outcome == "succeeded"

    worker.execute_sql("ddb-q1", "SELECT * FROM df", connection=None)
    outputs, outcome, _ = worker.collect("ddb-q1")
    assert outcome == "succeeded", outputs
    assert json.loads(outputs[0]["data"][TABLE_MIME])["rows"] == [[41]]

    # Replacing with empty DataFrame fails registration; old view MUST be unregistered immediately!
    worker.execute("ddb-empty", "df = pd.DataFrame()")
    _, outcome, _ = worker.collect("ddb-empty")
    assert outcome == "succeeded"

    worker.execute_sql("ddb-q2", "SELECT * FROM df", connection=None)
    _, outcome, _ = worker.collect("ddb-q2")
    assert outcome == "failed"

    # After deleting variable AND after %reset -f, SELECT * FROM df still fails.
    worker.execute("ddb-del", "del df")
    _, outcome, _ = worker.collect("ddb-del")
    assert outcome == "succeeded"

    worker.execute_sql("ddb-q3", "SELECT * FROM df", connection=None)
    _, outcome, _ = worker.collect("ddb-q3")
    assert outcome == "failed"

    worker.execute("ddb-reset", "%reset -f")
    _, outcome, _ = worker.collect("ddb-reset")
    assert outcome == "succeeded"

    worker.execute_sql("ddb-q4", "SELECT * FROM df", connection=None)
    _, outcome, _ = worker.collect("ddb-q4")
    assert outcome == "failed"

    # Unit test: if unregister fails, keep view tracked so subsequent sync/reset retries unregister.
    mod = _load_worker_module()

    class FlakyDuckDBConn:
        def __init__(self) -> None:
            self.fail_unreg = True
            self.fail_reg = False
            self.views: set[str] = set()
            self.unreg_attempts: list[str] = []

        def register(self, name: str, _obj: Any) -> None:
            if self.fail_reg:
                raise RuntimeError("empty df")
            self.views.add(name)

        def unregister(self, name: str) -> None:
            self.unreg_attempts.append(name)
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

    # Unregister fails AND re-register fails: MUST raise (never silently run against stale data)
    # AND keep "df" tracked so subsequent reset/sync retries unregister once it recovers.
    conn.fail_reg = True
    with pytest.raises(RuntimeError, match="Failed to synchronize DuckDB DataFrame view 'df'"):
        engine._register_namespace_dataframes(conn, ns, track=True)
    assert "df" in engine._duckdb_registered[id(conn)]
    assert "df" in conn.views

    # Once unregister recovers, reset_namespace_bindings removes it cleanly.
    conn.fail_unreg = False
    engine.reset_namespace_bindings()
    assert "df" not in conn.views
    assert id(conn) not in engine._duckdb_registered


def test_sqlite_insert_returning_over_101_rows_commits_and_splits_advanced_syntax(
    worker: WorkerClient, tmp_path: Path,
) -> None:
    db_file = tmp_path / "returning.sqlite"
    file_conn = {"name": "ret_file", "type": "sqlite", "path": str(db_file)}
    worker.execute_sql("r-create", "CREATE TABLE items (x INTEGER)", connection=file_conn)
    _, outcome, _ = worker.collect("r-create")
    assert outcome == "succeeded"

    worker.execute_sql(
        "r-ins",
        "INSERT INTO items WITH RECURSIVE s(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM s WHERE x < 102) "
        "SELECT x FROM s RETURNING x",
        connection=file_conn,
    )
    outputs, outcome, _ = worker.collect("r-ins")
    assert outcome == "succeeded", outputs
    tbl = json.loads(outputs[0]["data"][TABLE_MIME])
    assert len(tbl["rows"]) == 100 and tbl["row_count_exact"] is False and tbl["has_more"] is True

    # All 102 rows MUST have been committed to the file-backed SQLite database!
    worker.execute_sql("r-cnt", "SELECT COUNT(*) AS n FROM items", connection=file_conn)
    outputs, outcome, _ = worker.collect("r-cnt")
    assert outcome == "succeeded", outputs
    assert json.loads(outputs[0]["data"][TABLE_MIME])["rows"] == [[102]]

    # SQLite splitter handles [a;b], `a;b`, and CREATE TRIGGER ... BEGIN ...; END; + trailing comment.
    mem_conn = {"name": "adv_sq", "type": "sqlite", "path": ":memory:"}
    worker.execute_sql(
        "sq-adv",
        "CREATE TABLE br ([a;b] INTEGER, `c;d` TEXT); "
        "CREATE TABLE log (v INTEGER); "
        "CREATE TRIGGER tr AFTER INSERT ON br BEGIN INSERT INTO log VALUES (NEW.[a;b]); INSERT INTO log VALUES (NEW.[a;b] * 10); END; "
        "INSERT INTO br VALUES (3, 'ok'); "
        "SELECT [a;b], `c;d` FROM br; -- trailing comment",
        connection=mem_conn,
    )
    outputs, outcome, _ = worker.collect("sq-adv")
    assert outcome == "succeeded", outputs
    assert json.loads(outputs[0]["data"][TABLE_MIME])["rows"] == [[3, "ok"]]

    worker.execute_sql("sq-log", "SELECT v FROM log ORDER BY v", connection=mem_conn)
    outputs, outcome, _ = worker.collect("sq-log")
    assert outcome == "succeeded", outputs
    assert json.loads(outputs[0]["data"][TABLE_MIME])["rows"] == [[3], [30]]


def test_duckdb_trailing_comment_and_multischema_plus_sqlite_temp_schema(worker: WorkerClient) -> None:
    pytest.importorskip("duckdb")
    # DuckDB trailing comment & multi-schema inspection
    worker.execute_sql("ddb-tc", "SELECT 42 AS v; -- trailing comment", connection=None)
    outputs, outcome, _ = worker.collect("ddb-tc")
    assert outcome == "succeeded", outputs
    assert json.loads(outputs[0]["data"][TABLE_MIME])["rows"] == [[42]]

    worker.execute_sql(
        "ddb-ms",
        "CREATE TABLE dup_t (a INTEGER); CREATE SCHEMA other; CREATE TABLE other.dup_t (b VARCHAR);",
        connection=None,
    )
    _, outcome, _ = worker.collect("ddb-ms")
    assert outcome == "succeeded"

    worker.send_raw({"command": "introspect_schema", "request_id": "ddb-ms-sch", "connection": None})
    sch = worker.read()
    by_name = {t["name"]: [c["name"] for c in t["columns"]] for t in sch["tables"]}
    assert by_name["dup_t"] == ["a"]
    assert by_name["other.dup_t"] == ["b"]

    # SQLite persistent :memory: schema qualifies both main.main_t and temp.main_t when shadowed.
    mem_conn = {"name": "tmp_sch", "type": "sqlite", "path": ":memory:"}
    worker.execute_sql(
        "sq-tmp",
        "CREATE TABLE main_t (id INTEGER); CREATE TEMP TABLE temp_only (v TEXT); CREATE TEMP TABLE main_t (shadow REAL);",
        connection=mem_conn,
    )
    _, outcome, _ = worker.collect("sq-tmp")
    assert outcome == "succeeded"
    worker.send_raw({"command": "introspect_schema", "request_id": "sq-tmp-sch", "connection": mem_conn})
    sch_sq = worker.read()
    sq_by_name = {t["name"]: [c["name"] for c in t["columns"]] for t in sch_sq["tables"]}
    assert "main_t" not in sq_by_name
    assert sq_by_name["main.main_t"] == ["id"]
    assert sq_by_name["temp_only"] == ["v"]
    assert sq_by_name["temp.main_t"] == ["shadow"]


def test_duckdb_rollback_does_not_restore_deleted_dataframe_and_reset_cleans_up(
    worker: WorkerClient,
) -> None:
    pytest.importorskip("duckdb")
    pytest.importorskip("pandas")

    # Exact P1 #1 repro: register [41] -> BEGIN -> empty DF -> fail + auto-rollback -> del df -> SELECT + %reset.
    worker.execute("tx-init", 'import pandas as pd; df = pd.DataFrame({"x": [41]})')
    assert worker.collect("tx-init")[1] == "succeeded"
    worker.execute_sql("tx-q1", "SELECT * FROM df", connection=None)
    outs, outcome, _ = worker.collect("tx-q1")
    assert outcome == "succeeded", outs
    assert json.loads(outs[0]["data"][TABLE_MIME])["rows"] == [[41]]

    worker.execute_sql("tx-begin", "BEGIN", connection=None)
    assert worker.collect("tx-begin")[1] == "succeeded"

    worker.execute("tx-empty", "df = pd.DataFrame()")
    assert worker.collect("tx-empty")[1] == "succeeded"

    worker.execute_sql("tx-fail", "SELECT * FROM df", connection=None)
    assert worker.collect("tx-fail")[1] == "failed"

    worker.execute("tx-del", "del df")
    assert worker.collect("tx-del")[1] == "succeeded"

    worker.execute_sql("tx-after-del", "SELECT * FROM df", connection=None)
    assert worker.collect("tx-after-del")[1] == "failed"

    worker.execute("tx-reset", "%reset -f")
    assert worker.collect("tx-reset")[1] == "succeeded"
    worker.execute_sql("tx-after-reset", "SELECT * FROM df", connection=None)
    assert worker.collect("tx-after-reset")[1] == "failed"

    # Explicit SQL ROLLBACK after deleting DF inside BEGIN also never restores stale view.
    worker.execute("tx2-init", 'import pandas as pd; df2 = pd.DataFrame({"x": [77]})')
    assert worker.collect("tx2-init")[1] == "succeeded"
    worker.execute_sql("tx2-q1", "SELECT * FROM df2", connection=None)
    assert worker.collect("tx2-q1")[1] == "succeeded"
    worker.execute_sql("tx2-begin", "BEGIN", connection=None)
    assert worker.collect("tx2-begin")[1] == "succeeded"
    worker.execute("tx2-del", "del df2")
    assert worker.collect("tx2-del")[1] == "succeeded"
    worker.execute_sql("tx2-rb", "SELECT 1; ROLLBACK;", connection=None)
    assert worker.collect("tx2-rb")[1] == "succeeded"
    worker.execute_sql("tx2-q2", "SELECT * FROM df2", connection=None)
    assert worker.collect("tx2-q2")[1] == "failed"

    # %reset -f inside an open BEGIN followed by ROLLBACK also cannot restore stale view.
    worker.execute("tx3-init", 'import pandas as pd; df3 = pd.DataFrame({"x": [99]})')
    assert worker.collect("tx3-init")[1] == "succeeded"
    worker.execute_sql("tx3-q1", "SELECT * FROM df3", connection=None)
    assert worker.collect("tx3-q1")[1] == "succeeded"
    worker.execute_sql("tx3-begin", "BEGIN", connection=None)
    assert worker.collect("tx3-begin")[1] == "succeeded"
    worker.execute("tx3-reset", "%reset -f")
    assert worker.collect("tx3-reset")[1] == "succeeded"
    worker.execute_sql("tx3-rb", "ROLLBACK", connection=None)
    assert worker.collect("tx3-rb")[1] == "succeeded"
    worker.execute_sql("tx3-q2", "SELECT * FROM df3", connection=None)
    assert worker.collect("tx3-q2")[1] == "failed"


def test_schema_unambiguous_sqlite_temp_and_duckdb_multicatalog(worker: WorkerClient) -> None:
    pytest.importorskip("duckdb")
    mod = _load_worker_module()

    # 1. SQLite permanent main.t + temp.t both qualified and previewable unambiguously.
    sq_conn = {"name": "sq_amb", "type": "sqlite", "path": ":memory:"}
    worker.execute_sql(
        "sq-a1",
        "CREATE TABLE t (perm_col INTEGER); INSERT INTO main.t VALUES (1); "
        "CREATE TEMP TABLE t (temp_col TEXT); INSERT INTO temp.t VALUES ('tmp');",
        connection=sq_conn,
    )
    assert worker.collect("sq-a1")[1] == "succeeded"
    worker.send_raw({"command": "introspect_schema", "request_id": "sq-a-sch", "connection": sq_conn})
    sq_tables = {t["name"]: t for t in worker.read()["tables"]}
    assert "t" not in sq_tables
    assert sq_tables["main.t"]["schema"] == "main" and sq_tables["main.t"]["table"] == "t"
    assert sq_tables["temp.t"]["schema"] == "temp" and sq_tables["temp.t"]["table"] == "t"
    worker.execute_sql("sq-a-p1", "SELECT * FROM main.t", connection=sq_conn)
    outs, outc, _ = worker.collect("sq-a-p1")
    assert outc == "succeeded" and json.loads(outs[0]["data"][TABLE_MIME])["rows"] == [[1]]
    worker.execute_sql("sq-a-p2", "SELECT * FROM temp.t", connection=sq_conn)
    outs, outc, _ = worker.collect("sq-a-p2")
    assert outc == "succeeded" and json.loads(outs[0]["data"][TABLE_MIME])["rows"] == [["tmp"]]

    # 2. DuckDB permanent + temp `t` AND multi-catalog `memory.other.z` + `other.main.z`.
    worker.execute_sql(
        "ddb-a1",
        "CREATE TABLE memory.main.t (perm_v INTEGER); INSERT INTO memory.main.t VALUES (10); "
        "CREATE TEMP TABLE t (tmp_v VARCHAR); INSERT INTO temp.main.t VALUES ('hi'); "
        "ATTACH ':memory:' AS other; "
        "CREATE SCHEMA memory.other; "
        "CREATE TABLE memory.other.z (mem_z INTEGER); INSERT INTO memory.other.z VALUES (100); "
        "CREATE TABLE other.main.z (cat_z VARCHAR); INSERT INTO other.main.z VALUES ('cat');",
        connection=None,
    )
    outs, outc, _ = worker.collect("ddb-a1")
    assert outc == "succeeded", outs
    worker.send_raw({"command": "introspect_schema", "request_id": "ddb-a-sch", "connection": None})
    ddb_tables = {t["name"]: t for t in worker.read()["tables"]}
    assert "t" not in ddb_tables and "other.z" not in ddb_tables
    assert ddb_tables["memory.main.t"]["catalog"] == "memory" and ddb_tables["memory.main.t"]["schema"] == "main"
    assert ddb_tables["temp.t"]["catalog"] == "temp" and ddb_tables["temp.t"]["table"] == "t"
    assert ddb_tables["memory.other.z"]["catalog"] == "memory" and ddb_tables["memory.other.z"]["schema"] == "other"
    assert ddb_tables["other.main.z"]["catalog"] == "other" and ddb_tables["other.main.z"]["schema"] == "main"

    for run_id, name, expected in [
        ("ddb-p1", "memory.main.t", [[10]]),
        ("ddb-p2", "temp.t", [["hi"]]),
        ("ddb-p3", "memory.other.z", [[100]]),
        ("ddb-p4", "other.main.z", [["cat"]]),
    ]:
        worker.execute_sql(run_id, f"SELECT * FROM {name}", connection=None)
        outs, outc, _ = worker.collect(run_id)
        assert outc == "succeeded", (name, outs)
        assert json.loads(outs[0]["data"][TABLE_MIME])["rows"] == expected

    # Segment quoting helper quotes each segment individually.
    assert mod._format_sql_table_name(("alpha", "two words")) == 'alpha."two words"'
    assert mod._format_sql_table_name(("a.b",)) == '"a.b"'
    assert mod._preview_sql_for_table({"catalog": "other", "schema": "main", "table": 'my "tbl"'}) == 'SELECT * FROM "other"."main"."my ""tbl""" LIMIT 50'


def test_assigned_widget_receives_updates_after_256_newer_widgets(worker: WorkerClient) -> None:
    worker.execute("w256-init", 'a = _tb.slider("Slider A", 0, 100, value=1)')
    outputs, outcome, _ = worker.collect("w256-init")
    assert outcome == "succeeded", outputs
    wid_a = json.loads(outputs[0]["data"][WIDGET_MIME])["widget_id"]

    worker.execute(
        "w256-churn",
        """for i in range(256):
    _tb.slider(f"Other {i}", 0, 10, value=i)
import gc; gc.collect()""",
    )
    assert worker.collect("w256-churn")[1] == "succeeded"

    # Retained widget A still receives updates via WeakValueDictionary even before re-display!
    worker.send_raw({"command": "widget_update", "widget_id": wid_a, "value": 42})
    worker.execute("w256-check1", "a.value")
    outputs, outcome, _ = worker.collect("w256-check1")
    assert outcome == "succeeded" and outputs[0]["text"] == "42"

    # Re-display A and send another update.
    worker.execute("w256-redisplay", "a")
    assert worker.collect("w256-redisplay")[1] == "succeeded"
    worker.send_raw({"command": "widget_update", "widget_id": wid_a, "value": 84})
    worker.execute("w256-check2", "a.value")
    outputs, outcome, _ = worker.collect("w256-check2")
    assert outcome == "succeeded" and outputs[0]["text"] == "84"

    # %reset -f clears both strong and weak widget registries.
    worker.execute("w256-reset", "%reset -f")
    assert worker.collect("w256-reset")[1] == "succeeded"
    worker.send_raw({"command": "widget_update", "widget_id": wid_a, "value": 99})
    worker.execute("w256-after-reset", "1 + 2")
    outputs, outcome, _ = worker.collect("w256-after-reset")
    assert outcome == "succeeded" and outputs[0]["text"] == "3"


def test_sqlite_splitter_linear_time_and_edge_cases() -> None:
    import time

    mod = _load_worker_module()
    huge = "SELECT '" + ";" * 32000 + "'; SELECT \"" + ";" * 1000 + "\"; SELECT `" + ";" * 1000 + "`; SELECT [" + ";" * 1000 + "] FROM t;"
    t0 = time.perf_counter()
    stmts = mod._split_sqlite_statements(huge)
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    assert len(stmts) == 4
    assert elapsed_ms < 50.0, f"SQLite splitter took {elapsed_ms:.1f} ms (expected < 50 ms)"

    # Escaped doubled quotes, comments with semicolons, and trigger BEGIN ... END;
    complex_sql = (
        "CREATE TABLE br ([a;b] INT, `c``;d` TEXT, \"e\"\";f\" TEXT); "
        "CREATE TRIGGER tr AFTER INSERT ON br BEGIN "
        "/* END; */ INSERT INTO log VALUES ('x'';y'); INSERT INTO log VALUES (NEW.[a;b]); END; "
        "SELECT 1; -- trailing; comment"
    )
    parts = mod._split_sqlite_statements(complex_sql)
    assert len(parts) == 3
    assert parts[0].startswith("CREATE TABLE br")
    assert parts[1].startswith("CREATE TRIGGER tr") and parts[1].endswith("END")
    assert parts[2] == "SELECT 1"
    # Unclosed block comment stays as a statement so SQLite reports a syntax error.
    assert mod._split_sqlite_statements("/* unclosed; comment") == ["/* unclosed; comment"]


def test_colab_table_formatter_supports_polars() -> None:
    from runtime.turbobook_runtime.tables import register_table_formatter

    pl = pytest.importorskip("polars")
    shell = pytest.importorskip("IPython.core.interactiveshell").InteractiveShell()
    register_table_formatter(shell)
    frame = pl.DataFrame({"city": ["NYC", "SF"], "temp": [22.5, 18.0]})
    data, _ = shell.display_formatter.format(frame)
    assert TABLE_MIME in data
    assert data[TABLE_MIME]["columns"] == [
        {"name": "city", "dtype": "String"},
        {"name": "temp", "dtype": "Float64"},
    ]
    assert data[TABLE_MIME]["rows"] == [["NYC", 22.5], ["SF", 18.0]]


def test_duckdb_same_cell_rollback_and_commit_reconcile_before_next_statement(
    worker: WorkerClient,
) -> None:
    pytest.importorskip("duckdb")
    pytest.importorskip("pandas")

    # Exact 5-step P1 #1 repro: df=[41] -> BEGIN -> del df -> ROLLBACK; CREATE TABLE saved AS SELECT * FROM df -> SELECT * FROM saved fails.
    worker.execute("sc-1", 'import pandas as pd; df = pd.DataFrame({"x": [41]}); keep = pd.DataFrame({"y": [7]})')
    assert worker.collect("sc-1")[1] == "succeeded"
    worker.execute_sql("sc-1q", "SELECT * FROM df", connection=None)
    outs, outc, _ = worker.collect("sc-1q")
    assert outc == "succeeded" and json.loads(outs[0]["data"][TABLE_MIME])["rows"] == [[41]]

    worker.execute_sql("sc-2", "BEGIN", connection=None)
    assert worker.collect("sc-2")[1] == "succeeded"

    worker.execute("sc-3", 'del df; keep = pd.DataFrame({"y": [99]})')
    assert worker.collect("sc-3")[1] == "succeeded"

    worker.execute_sql("sc-4", "ROLLBACK; CREATE TABLE saved AS SELECT * FROM df", connection=None)
    assert worker.collect("sc-4")[1] == "failed"

    worker.execute_sql("sc-5", "SELECT * FROM saved", connection=None)
    assert worker.collect("sc-5")[1] == "failed"

    # Surviving & updated DataFrames are immediately re-registered after same-cell ROLLBACK!
    worker.execute_sql("sc-6", "BEGIN", connection=None)
    assert worker.collect("sc-6")[1] == "succeeded"
    worker.execute("sc-7", 'keep = pd.DataFrame({"y": [123]})')
    assert worker.collect("sc-7")[1] == "succeeded"
    worker.execute_sql("sc-8", "ROLLBACK; CREATE TABLE saved_keep AS SELECT * FROM keep; SELECT * FROM saved_keep", connection=None)
    outs, outc, _ = worker.collect("sc-8")
    assert outc == "succeeded", outs
    assert json.loads(outs[0]["data"][TABLE_MIME])["rows"] == [[123]]

    # Same-cell COMMIT after deleting a DataFrame also reconciles before next statement.
    worker.execute_sql("sc-9", "BEGIN", connection=None)
    assert worker.collect("sc-9")[1] == "succeeded"
    worker.execute("sc-10", "del keep")
    assert worker.collect("sc-10")[1] == "succeeded"
    worker.execute_sql("sc-11", "COMMIT; CREATE TABLE saved_gone AS SELECT * FROM keep", connection=None)
    assert worker.collect("sc-11")[1] == "failed"


def test_duckdb_use_schema_qualifies_non_active_tables_and_previews_correctly(
    worker: WorkerClient,
) -> None:
    pytest.importorskip("duckdb")
    mod = _load_worker_module()

    conn = {"name": "use_sales_ddb", "type": "duckdb", "path": ":memory:"}
    worker.execute_sql(
        "us-1",
        "CREATE TABLE memory.main.q (v INTEGER); INSERT INTO memory.main.q VALUES (111); "
        "CREATE SCHEMA memory.sales; CREATE TABLE memory.sales.q (v INTEGER); INSERT INTO memory.sales.q VALUES (222); "
        "CREATE TABLE memory.sales.only_sales (v INTEGER); INSERT INTO memory.sales.only_sales VALUES (555); "
        "USE memory.sales;",
        connection=conn,
    )
    assert worker.collect("us-1")[1] == "succeeded"

    worker.send_raw({"command": "introspect_schema", "request_id": "us-sch-1", "connection": conn})
    entries = worker.read()["tables"]
    by_key = {(e["catalog"], e["schema"], e["table"]): e for e in entries}
    main_q = by_key[("memory", "main", "q")]
    sales_q = by_key[("memory", "sales", "q")]
    only_sales = by_key[("memory", "sales", "only_sales")]

    assert main_q["name"] != "q"
    assert only_sales["name"] == "only_sales"

    for rid, entry, expected in [
        ("us-p1", main_q, [[111]]),
        ("us-p2", sales_q, [[222]]),
        ("us-p3", only_sales, [[555]]),
    ]:
        worker.execute_sql(rid, f"SELECT * FROM {entry['name']} LIMIT 50", connection=conn)
        outs, outc, _ = worker.collect(rid)
        assert outc == "succeeded", (entry, outs)
        assert json.loads(outs[0]["data"][TABLE_MIME])["rows"] == expected
        worker.execute_sql(rid + "-q", mod._preview_sql_for_table(entry), connection=conn)
        outs2, outc2, _ = worker.collect(rid + "-q")
        assert outc2 == "succeeded", (entry, outs2)
        assert json.loads(outs2[0]["data"][TABLE_MIME])["rows"] == expected

    # Even with a shadowing TEMP TABLE q, all three remain unambiguous!
    worker.execute_sql("us-tmp", "CREATE TEMP TABLE q (v INTEGER); INSERT INTO temp.main.q VALUES (333);", connection=conn)
    assert worker.collect("us-tmp")[1] == "succeeded"
    worker.send_raw({"command": "introspect_schema", "request_id": "us-sch-2", "connection": conn})
    by_key2 = {(e["catalog"], e["schema"], e["table"]): e for e in worker.read()["tables"]}
    for rid, key, expected in [
        ("us-t1", ("memory", "main", "q"), [[111]]),
        ("us-t2", ("memory", "sales", "q"), [[222]]),
        ("us-t3", ("temp", "main", "q"), [[333]]),
    ]:
        entry = by_key2[key]
        worker.execute_sql(rid, f"SELECT * FROM {entry['name']} LIMIT 50", connection=conn)
        outs, outc, _ = worker.collect(rid)
        assert outc == "succeeded", (entry, outs)
        assert json.loads(outs[0]["data"][TABLE_MIME])["rows"] == expected


def test_sqlite_splitter_trigger_body_is_linear_in_complete_statement_bytes(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import sqlite3

    mod = _load_worker_module()
    body = " ".join("SELECT 1;" for _ in range(2048))
    sql = (
        f"CREATE TRIGGER big_tr AFTER INSERT ON t BEGIN "
        f"SELECT CASE WHEN 1 THEN CASE WHEN 2 THEN 3 END END; "
        f"{body} END; "
        f"CREATE TEMP TRIGGER tr2 AFTER INSERT ON t WHEN CASE WHEN NEW.x > 0 THEN 1 ELSE 0 END = 1 BEGIN SELECT 1; SELECT 2; END; "
        f"EXPLAIN CREATE TRIGGER tr3 AFTER INSERT ON t BEGIN SELECT 1; END; "
        f"SELECT 42;"
    )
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
    assert len(stmts) == 4
    assert stmts[0].startswith("CREATE TRIGGER big_tr") and stmts[0].endswith("END")
    assert stmts[1].startswith("CREATE TEMP TRIGGER tr2") and stmts[1].endswith("END")
    assert stmts[2].startswith("EXPLAIN CREATE TRIGGER tr3") and stmts[2].endswith("END")
    assert stmts[3] == "SELECT 42"
    assert calls == 4, f"Expected 4 complete_statement calls (1 per top-level stmt), got {calls}"
    assert total_bytes <= len(sql) + 16, f"Expected O(N) bytes <= {len(sql) + 16}, got {total_bytes}"


def test_sqlite_splitter_trigger_body_end_identifier_and_alias_stay_linear(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import sqlite3

    mod = _load_worker_module()
    body = " ".join("SELECT end FROM t;" for _ in range(2048))
    sql = (
        f"CREATE TRIGGER tr_end AFTER INSERT ON t BEGIN "
        f"SELECT 1 AS end; "
        f"SELECT CASE WHEN 1 THEN end ELSE 2 END FROM t; "
        f"{body} /* comment */ END; "
        f"CREATE TRIGGER tr_alias AFTER INSERT ON t BEGIN SELECT 1 AS end; SELECT 2 AS end; END; "
        f"SELECT 7;"
    )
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
    assert len(stmts) == 3
    assert stmts[0].startswith("CREATE TRIGGER tr_end") and stmts[0].endswith("END")
    assert stmts[1].startswith("CREATE TRIGGER tr_alias") and stmts[1].endswith("END")
    assert stmts[2] == "SELECT 7"
    assert calls == 3, f"Expected 3 complete_statement calls, got {calls}"
    assert total_bytes <= len(sql) + 16, f"Expected O(N) bytes <= {len(sql) + 16}, got {total_bytes}"

    # Verify SQLite executes split triggers containing `SELECT end FROM t;` and `SELECT 1 AS end;`.
    monkeypatch.setattr(sqlite3, "complete_statement", orig_complete)
    exec_sql = (
        'CREATE TABLE t ("end" INTEGER); '
        'CREATE TABLE log (v INTEGER); '
        'CREATE TRIGGER tr_exec AFTER INSERT ON t BEGIN '
        'INSERT INTO log SELECT "end" FROM t; '
        'SELECT 1 AS end; '
        'SELECT end FROM (SELECT 9 AS end); '
        'END; '
        'INSERT INTO t VALUES (5); '
        'SELECT v FROM log;'
    )
    parts = mod._split_sqlite_statements(exec_sql)
    assert len(parts) == 5
    with sqlite3.connect(":memory:") as db:
        cur = db.cursor()
        for stmt in parts:
            cur.execute(stmt)
        assert cur.fetchall() == [(5,)]


def test_reserved_sql_keywords_generate_valid_preview_sql(worker: WorkerClient) -> None:
    pytest.importorskip("duckdb")
    mod = _load_worker_module()

    assert mod._preview_sql_for_table({"name": "select"}) == 'SELECT * FROM "select" LIMIT 50'
    assert mod._preview_sql_for_table({"name": "order"}) == 'SELECT * FROM "order" LIMIT 50'
    assert mod._preview_sql_for_table({"name": "group"}) == 'SELECT * FROM "group" LIMIT 50'
    assert mod._preview_sql_for_table({"catalog": "memory", "schema": "main", "table": "select"}) == 'SELECT * FROM "memory"."main"."select" LIMIT 50'

    for label, conn in [
        ("ddb", {"name": "kw_ddb", "type": "duckdb", "path": ":memory:"}),
        ("sq", {"name": "kw_sq", "type": "sqlite", "path": ":memory:"}),
    ]:
        worker.execute_sql(
            f"kw-{label}-mk",
            'CREATE TABLE "select" (x INTEGER); INSERT INTO "select" VALUES (7); '
            'CREATE TABLE "order" (x INTEGER); INSERT INTO "order" VALUES (8); '
            'CREATE TABLE "group" (x INTEGER); INSERT INTO "group" VALUES (9);',
            connection=conn,
        )
        assert worker.collect(f"kw-{label}-mk")[1] == "succeeded"

        worker.send_raw({"command": "introspect_schema", "request_id": f"kw-{label}-sch", "connection": conn})
        by_tbl = {e["table"]: e for e in worker.read()["tables"]}
        for tbl, val in [("select", 7), ("order", 8), ("group", 9)]:
            entry = by_tbl[tbl]
            assert entry["name"] == f'"{tbl}"'
            for suffix, preview_sql in [
                ("name", f"SELECT * FROM {entry['name']} LIMIT 50"),
                ("helper", mod._preview_sql_for_table(entry)),
            ]:
                rid = f"kw-{label}-{tbl}-{suffix}"
                worker.execute_sql(rid, preview_sql, connection=conn)
                outs, outc, _ = worker.collect(rid)
                assert outc == "succeeded", (preview_sql, outs)
                assert json.loads(outs[0]["data"][TABLE_MIME])["rows"] == [[val]]
