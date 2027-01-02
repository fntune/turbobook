"""Shared pytest fixtures and test harnesses for runtime Python tests."""

from __future__ import annotations

from collections.abc import Callable, Iterator, Sequence
from contextlib import ExitStack, closing, contextmanager
import ctypes
from dataclasses import dataclass
import http.server
import importlib.util
import json
import os
from pathlib import Path
import socket
import socketserver
import sqlite3
import ssl
import subprocess
import sys
import threading
import time
from types import SimpleNamespace
from typing import Any

import pytest

from runtime.tests.mock_colab_server import MockColabServer
from runtime.tests.worker_source import RUNTIME, WORKER_SOURCE
from runtime.turbobook_runtime import colab_worker

WORKER_SCRIPT = RUNTIME / "worker.py"
COLAB_WORKER_SCRIPT = RUNTIME / "colab_worker.py"
TABLE_MIME = "application/vnd.turbobook.table+json"
WIDGET_MIME = "application/vnd.turbobook.widget+json"
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"

DEADLINES_SRC = (RUNTIME / "deadlines.py").read_text(encoding="utf-8")
EXPLORATION_STATE_SRC = (RUNTIME / "exploration_state.py").read_text(encoding="utf-8")
CHECKPOINTS_SRC = (RUNTIME / "checkpoints.py").read_text(encoding="utf-8")
EXPLORATION_SRC = DEADLINES_SRC + "\n" + (RUNTIME / "exploration.py").read_text(encoding="utf-8")
SNAPSHOT_CODEC_SRC = EXPLORATION_STATE_SRC + "\n" + CHECKPOINTS_SRC


def can_import(module_name: str) -> bool:
    if importlib.util.find_spec(module_name) is None:
        return False
    try:
        __import__(module_name)
    except Exception:
        return False
    return True


def load_worker_module() -> Any:
    spec = importlib.util.spec_from_file_location("turbobook_worker_unit", WORKER_SCRIPT)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def load_exploration_env(
    *, include_checkpoints: bool = True, name: str = "_tb_explore_test",
) -> dict[str, Any]:
    parts = [EXPLORATION_STATE_SRC]
    if include_checkpoints:
        parts.append(CHECKPOINTS_SRC)
    parts.append(EXPLORATION_SRC)
    ext: dict[str, Any] = {"__name__": name}
    exec(compile("\n".join(parts), f"<{name}>", "exec", dont_inherit=True), ext)
    return ext


def call_colab_api(action: str, params: dict[str, Any], env_extra: dict[str, str]) -> dict[str, Any]:
    env = {**os.environ, **env_extra}
    proc = subprocess.run(
        [sys.executable, "-u", str(COLAB_WORKER_SCRIPT), "--api"],
        input=json.dumps({"action": action, "params": params}),
        capture_output=True,
        text=True,
        env=env,
        timeout=20,
        check=True,
    )
    return json.loads(proc.stdout.strip().splitlines()[-1])


def encode_json_line(msg: dict[str, Any], *, ensure_ascii: bool = True) -> bytes:
    return (json.dumps(msg, ensure_ascii=ensure_ascii, separators=(",", ":")) + "\n").encode("utf-8")


class JsonLineClient:
    """Framed JSON-lines client for worker, proxy, and Colab bridge sockets."""

    def __init__(
        self,
        connection: socket.socket,
        *,
        pid: int = 0,
        ready: dict[str, Any] | None = None,
    ) -> None:
        self.connection = connection
        self.reader = connection.makefile("rb")
        self.pid = pid
        self.ready: dict[str, Any] = ready or {}

    def send(self, payload: dict[str, Any], *, ensure_ascii: bool = True) -> None:
        self.connection.sendall(encode_json_line(payload, ensure_ascii=ensure_ascii))

    def send_bytes(self, data: bytes) -> None:
        self.connection.sendall(data)

    def request(self, command: str, **fields: Any) -> None:
        self.send({"command": command, **fields})

    def recv_raw(self) -> bytes:
        frame = self.reader.readline()
        assert frame, "worker disconnected"
        return frame

    def recv(self) -> dict[str, Any]:
        return json.loads(self.recv_raw().decode("utf-8"))

    def execute(self, run: str, source: str) -> None:
        self.request("execute", run=run, source=source)

    def execute_sql(
        self,
        run: str,
        sql: str,
        connection: dict[str, Any] | None = None,
        into: str | None = None,
    ) -> None:
        self.request("execute_sql", run=run, sql=sql, connection=connection, into=into)

    def collect(self, run: str) -> tuple[list[dict[str, Any]], str, dict[str, Any]]:
        outputs: list[dict[str, Any]] = []
        while True:
            event = self.recv()
            assert event.get("run") == run, event
            if event["event"] == "finished":
                return outputs, event["outcome"], event
            assert event["event"] == "output", event
            outputs.append(event["output"])

    def run(
        self,
        run: str,
        source: str,
        *,
        exploration: str | None = None,
        names: list[str] | None = None,
    ) -> tuple[list[dict[str, Any]], str]:
        if exploration is None:
            self.execute(run, source)
        else:
            self.request(
                "execute_experiment",
                run=run,
                exploration=exploration,
                source=source,
                names=names or [],
            )
        outputs, outcome, _ = self.collect(run)
        return outputs, outcome

    def exec_ok(self, run: str, source: str) -> list[dict[str, Any]]:
        outputs, outcome = self.run(run, source)
        assert outcome == "succeeded", outputs
        return outputs

    def sql(
        self,
        run: str,
        sql: str,
        connection: dict[str, Any] | None = None,
        into: str | None = None,
    ) -> tuple[list[dict[str, Any]], str]:
        self.execute_sql(run, sql, connection=connection, into=into)
        outputs, outcome, _ = self.collect(run)
        return outputs, outcome

    def sql_table(
        self,
        run: str,
        sql: str,
        connection: dict[str, Any] | None = None,
        into: str | None = None,
    ) -> dict[str, Any]:
        outputs, outcome = self.sql(run, sql, connection=connection, into=into)
        assert outcome == "succeeded", outputs
        return json.loads(outputs[0]["data"][TABLE_MIME])

    def explore(self, op: str, **fields: Any) -> dict[str, Any]:
        self.request("exploration_request", request_id=op, action={"op": op, **fields})
        event = self.recv()
        assert event["event"] == "exploration", event
        assert event["request_id"] == op, event
        assert "error" not in event, event
        return event["result"]

    def checkpoint(self, operation: str, root: Path, **fields: Any) -> dict[str, Any]:
        self.request(f"checkpoint_{operation}", request_id="test", root=str(root), **fields)
        event = self.recv()
        assert (event["event"], event["request_id"]) == ("checkpoint", "test"), event
        return event

    def close(self) -> None:
        self.reader.close()
        self.connection.close()


def assert_ready_event(message: dict[str, Any]) -> None:
    assert message["event"] == "ready", message
    assert message["version"] == 1
    assert isinstance(message["pid"], int) and message["pid"] > 0
    assert message["python_version"] == (
        f"{sys.version_info.major}.{sys.version_info.minor}.{sys.version_info.micro}"
    )
    assert isinstance(message["rss_bytes"], int) and message["rss_bytes"] > 0


@contextmanager
def spawn_local_worker(
    cwd: Path,
    *,
    args: Sequence[str] = (),
    env_extra: dict[str, str] | None = None,
    timeout: float = 45.0,
    sock_buf: int | None = None,
    script: str | None = None,
    check_ready_meta: bool = False,
    wait_timeout: float = 5.0,
    kill_on_exit: bool = False,
) -> Iterator[JsonLineClient]:
    connection, endpoint = socket.socketpair()
    if sock_buf is not None:
        connection.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, sock_buf)
        endpoint.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, sock_buf)
    connection.settimeout(timeout)
    cmd = (
        [sys.executable, "-u", script, str(endpoint.fileno()), *args]
        if script is not None
        else [sys.executable, "-u", "-c", WORKER_SOURCE, str(endpoint.fileno()), *args]
    )
    env = {**os.environ, **env_extra} if env_extra else None
    with subprocess.Popen(
        cmd,
        cwd=cwd,
        env=env,
        pass_fds=(endpoint.fileno(),),
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    ) as process:
        endpoint.close()
        client = JsonLineClient(connection, pid=process.pid)
        try:
            ready = client.recv()
            if check_ready_meta:
                assert_ready_event(ready)
            else:
                assert ready["event"] == "ready", ready
            client.ready = ready
            yield client
        finally:
            client.close()
            if kill_on_exit:
                process.kill()
                process.wait(timeout=wait_timeout)
            else:
                try:
                    process.wait(timeout=wait_timeout)
                except subprocess.TimeoutExpired:
                    process.kill()
                    raise


@dataclass
class ContainerProxyEnv:
    host: JsonLineClient
    peer: JsonLineClient | None
    fake_peer: Any
    ext: dict[str, Any]
    thread: threading.Thread


@contextmanager
def container_proxy_harness(
    *,
    real_worker_cwd: Path | None = None,
    relay_checkpoint: Any = None,
    sock_buf: int | None = None,
    timeout: float = 15.0,
    env_patch: Callable[[dict[str, Any], Any, socket.socket], None] | None = None,
    name: str = "_tb_container_proxy",
) -> Iterator[ContainerProxyEnv]:
    ext = load_exploration_env(include_checkpoints=True, name=name)
    host_end, worker_end = socket.socketpair()
    peer_host_end, peer_other_end = socket.socketpair()
    if sock_buf is not None:
        for sock in (host_end, peer_host_end):
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, sock_buf)
        for sock in (worker_end, peer_other_end):
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, sock_buf)
    host_end.settimeout(timeout)
    if real_worker_cwd is None:
        peer_other_end.settimeout(timeout)

    proc: Any
    peer_client: JsonLineClient | None = None
    if real_worker_cwd is not None:
        proc = subprocess.Popen(
            [sys.executable, "-u", "-c", WORKER_SOURCE, str(peer_other_end.fileno())],
            cwd=real_worker_cwd,
            pass_fds=(peer_other_end.fileno(),),
            stdin=subprocess.DEVNULL,
            start_new_session=True,
        )
        peer_other_end.close()
    else:
        proc = SimpleNamespace(pid=os.getpid(), kill=lambda: None, wait=lambda: 0)
        peer_client = JsonLineClient(peer_other_end)

    fake_peer = ext["_Peer"](proc, peer_host_end)
    ext["_container_peer"] = lambda _launch, *, experiment=False: fake_peer
    if relay_checkpoint is not None:
        ext["relay_checkpoint"] = relay_checkpoint
    if env_patch is not None:
        env_patch(ext, fake_peer, peer_host_end)

    proxy_thread = threading.Thread(
        target=ext["run_container_worker"],
        args=(worker_end, ("", "", "")),
        daemon=True,
    )
    proxy_thread.start()
    host_client = JsonLineClient(host_end)
    try:
        yield ContainerProxyEnv(
            host=host_client,
            peer=peer_client,
            fake_peer=fake_peer,
            ext=ext,
            thread=proxy_thread,
        )
    finally:
        host_client.close()
        if peer_client is not None:
            peer_client.close()
        proxy_thread.join(timeout=5.0)
        worker_end.close()
        if real_worker_cwd is not None:
            fake_peer.close()
        else:
            peer_host_end.close()


@dataclass
class ColabBridgeEnv:
    client: JsonLineClient
    bridge: Any | None
    server: MockColabServer
    runtime: dict[str, Any]
    ready: dict[str, Any]


@contextmanager
def colab_bridge_session(
    server: MockColabServer | None = None,
    *,
    runtime: dict[str, Any] | None = None,
    subprocess_mode: bool = False,
    runtime_spec: dict[str, Any] | None = None,
    connect_direct: bool = False,
    explore: bool = False,
    snapshot_codec: str | None = None,
    branch: bool = False,
    sock_buf: int | None = None,
    timeout: float = 15.0,
    env_extra: dict[str, str] | None = None,
    patch_bridge: Callable[[Any], None] | None = None,
    monkeypatch: pytest.MonkeyPatch | None = None,
) -> Iterator[ColabBridgeEnv]:
    orig_sqlite_connect = sqlite3.connect
    with ExitStack() as stack:
        stack.callback(setattr, sqlite3, "connect", orig_sqlite_connect)
        if server is None:
            server = stack.enter_context(closing(MockColabServer()))
        rt = runtime if runtime is not None else server.create_runtime_record(
            runtime_spec or {"variant": "VARIANT_CPU"}
        )
        host_end, child_end = socket.socketpair()
        if sock_buf is not None:
            host_end.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, sock_buf)
            child_end.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, sock_buf)
        host_end.settimeout(timeout)

        proc: subprocess.Popen[bytes] | None = None
        serve_thread: threading.Thread | None = None
        bridge: Any | None = None

        if subprocess_mode:
            env = {**os.environ, **server.env_vars(), **(env_extra or {})}
            if explore:
                env["TURBOBOOK_COLAB_EXPLORE"] = "1"
            cmd = [sys.executable, "-u", str(COLAB_WORKER_SCRIPT), str(child_end.fileno())]
            if snapshot_codec is not None:
                cmd.append(snapshot_codec)
            proc = subprocess.Popen(cmd, pass_fds=(child_end.fileno(),), env=env)
            child_end.close()
        else:
            if monkeypatch is not None:
                for k, v in server.env_vars().items():
                    monkeypatch.setenv(k, v)
                if explore:
                    monkeypatch.setenv("TURBOBOOK_COLAB_EXPLORE", "1")
                for k, v in (env_extra or {}).items():
                    monkeypatch.setenv(k, v)
            bridge = colab_worker._ColabKernelBridge(
                child_end,
                snapshot_codec=snapshot_codec or "",
            )
            if explore:
                bridge.exploration_enabled = True
            if patch_bridge is not None:
                patch_bridge(bridge)
            serve_thread = threading.Thread(target=bridge.serve, daemon=True)
            serve_thread.start()

        client = JsonLineClient(host_end)
        try:
            if connect_direct:
                ci = rt["connectionInfo"]
                client.request(
                    "connect",
                    access_token=server.expected_token,
                    proxy_url=ci["url"],
                    proxy_token=ci["token"],
                )
            else:
                fields: dict[str, Any] = {"runtime_name": rt["name"]}
                if branch:
                    fields["branch"] = True
                client.request("connect", **fields)
            ready = client.recv()
            assert ready["event"] == "ready", ready
            client.ready = ready
            yield ColabBridgeEnv(
                client=client,
                bridge=bridge,
                server=server,
                runtime=rt,
                ready=ready,
            )
        finally:
            client.close()
            if proc is not None:
                proc.wait(timeout=5.0)
            if serve_thread is not None:
                serve_thread.join(timeout=5.0)
                assert not serve_thread.is_alive()
            if not subprocess_mode:
                child_end.close()


class _ThreadedHTTPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True


@contextmanager
def run_http_server(handler_cls: type[http.server.BaseHTTPRequestHandler]) -> Iterator[str]:
    srv = _ThreadedHTTPServer(("127.0.0.1", 0), handler_cls)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        yield f"http://127.0.0.1:{srv.server_address[1]}"
    finally:
        srv.shutdown()
        srv.server_close()


@contextmanager
def run_raw_tcp_server(
    conn_handler: Callable[[socket.socket, int], None],
) -> Iterator[tuple[str, int]]:
    stop_srv = threading.Event()
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", 0))
    srv.listen(32)
    srv.settimeout(0.2)
    port = srv.getsockname()[1]

    def _run_conn(conn: socket.socket, peer_port: int) -> None:
        try:
            conn_handler(conn, peer_port)
        except OSError:
            pass
        finally:
            conn.close()

    def _serve() -> None:
        while not stop_srv.is_set():
            try:
                conn, addr = srv.accept()
            except TimeoutError:
                continue
            except OSError:
                break
            threading.Thread(target=_run_conn, args=(conn, addr[1]), daemon=True).start()

    thread = threading.Thread(target=_serve, daemon=True)
    thread.start()
    try:
        yield f"http://127.0.0.1:{port}", port
    finally:
        stop_srv.set()
        srv.close()
        thread.join(timeout=2.0)


def make_loopback_socket_pair(
    *, tls_tmp_path: Path | None = None, bufsize: int = 16384,
) -> tuple[socket.socket, socket.socket]:
    srv_ctx: ssl.SSLContext | None = None
    cli_ctx: ssl.SSLContext | None = None
    if tls_tmp_path is not None:
        cert = tls_tmp_path / "cert.pem"
        key = tls_tmp_path / "key.pem"
        if not cert.exists():
            subprocess.run(
                [
                    "openssl", "req", "-x509", "-newkey", "rsa:2048",
                    "-keyout", str(key), "-out", str(cert), "-days", "1", "-nodes",
                    "-subj", "/CN=127.0.0.1",
                ],
                check=True,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        srv_ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        srv_ctx.load_cert_chain(str(cert), str(key))
        cli_ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        cli_ctx.load_verify_locations(str(cert))
        cli_ctx.check_hostname = False

    ls = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    ls.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    ls.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, bufsize)
    ls.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, bufsize)
    ls.bind(("127.0.0.1", 0))
    ls.listen(1)
    port = ls.getsockname()[1]
    accepted: list[socket.socket] = []

    def _accept() -> None:
        conn, _ = ls.accept()
        conn.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, bufsize)
        conn.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, bufsize)
        accepted.append(srv_ctx.wrap_socket(conn, server_side=True) if srv_ctx else conn)

    thread = threading.Thread(target=_accept, daemon=True)
    thread.start()
    raw = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    raw.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, bufsize)
    raw.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, bufsize)
    raw.connect(("127.0.0.1", port))
    cli: socket.socket = cli_ctx.wrap_socket(raw, server_hostname="127.0.0.1") if cli_ctx else raw
    thread.join(timeout=5.0)
    ls.close()
    assert len(accepted) == 1
    return cli, accepted[0]


def make_sqlite_db(
    tmp_path: Path,
    name: str = "spy.sqlite",
    ddl: str = "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT)",
    *,
    conn_id: str | None = "spy-db",
) -> tuple[Path, dict[str, Any]]:
    db_path = tmp_path / name
    with closing(sqlite3.connect(db_path)) as con:
        con.execute(ddl)
        con.commit()
    spec: dict[str, Any] = {"type": "sqlite", "path": str(db_path)}
    if conn_id is not None:
        spec["id"] = conn_id
    return db_path, spec


def make_spy_cell_source(*, count_sqlite: bool = False) -> str:
    sqlite_part = (
        "import sqlite3, time\n"
        "sql_hits = 0\n"
        "_orig_connect = sqlite3.connect\n"
        "def _counted_connect(*a, **kw):\n"
        "    global sql_hits\n"
        "    sql_hits += 1\n"
        "    return _orig_connect(*a, **kw)\n"
        "sqlite3.connect = _counted_connect\n"
        if count_sqlite
        else ""
    )
    return (
        sqlite_part
        + "repr_hits = 0\n"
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
    )


def assert_deadline_helper_edge_cases(insp_dl_fn: Callable[[dict[str, Any], float, float], float]) -> None:
    t0 = time.monotonic() - 1.0
    for bad in (True, False, None, "10", float("nan"), float("inf"), float("-inf"), 10**400, -(10**400)):
        dl = insp_dl_fn({"timeout_ms": 500, "deadline_offset_ms": bad}, 8.0, t0)
        assert dl > time.monotonic() + 0.35
    for expired in (0, -1, -250.5, -1e308, -sys.float_info.max):
        assert insp_dl_fn({"timeout_ms": 5000, "deadline_offset_ms": expired}, 8.0, t0) <= time.monotonic()
        assert insp_dl_fn({"timeout_ms": expired}, 8.0, t0) <= time.monotonic()
    assert insp_dl_fn({"timeout_ms": 500, "deadline_offset_ms": sys.float_info.max}, 8.0, t0) > time.monotonic() + 0.35


def run_384k_host_deadline_scenario(
    client: JsonLineClient,
    sqlite_conn: dict[str, Any],
    host_ready_at: float,
    *,
    prefix: str,
    fill_char: str,
    complete_code: str = "spy.",
    complete_col: int = 4,
    expected_complete_label: str = "alpha_attr",
    check_dir_hits: bool = True,
    after_round_check: Callable[[], None] | None = None,
) -> None:
    """Exercise host-anchored deadline_offset_ms across 384 KiB stdin_reply + CPU work."""
    client.exec_ok("setup-spy", make_spy_cell_source(count_sqlite=True))
    big_reply = fill_char * (384 * 1024)

    def _run_round(run_id: str, source: str, req_prefix: str, *, slow_drain: bool) -> None:
        client.execute(run_id, source)
        ev = client.recv()
        assert ev["event"] == "stdin_request" and ev["run"] == run_id

        off = round((time.monotonic() + 0.12 - host_ready_at) * 1000.0, 3)
        inspections = (
            encode_json_line({"command": "inspect_vars", "request_id": f"{req_prefix}-v", "timeout_ms": 120, "deadline_offset_ms": off})
            + encode_json_line({"command": "complete", "request_id": f"{req_prefix}-c", "code": complete_code, "line": 0, "col": complete_col, "timeout_ms": 120, "deadline_offset_ms": off})
            + encode_json_line({"command": "introspect_schema", "request_id": f"{req_prefix}-s", "connection": sqlite_conn, "timeout_ms": 120, "deadline_offset_ms": off})
        )
        reply_bytes = encode_json_line({"command": "stdin_reply", "run": run_id, "text": big_reply})
        if slow_drain:
            for i in range(0, len(reply_bytes), 16384):
                client.send_bytes(reply_bytes[i : i + 16384])
                if i == 0:
                    time.sleep(0.17)
            client.send_bytes(inspections)
        else:
            client.send_bytes(reply_bytes + inspections)

        got: dict[str, dict[str, Any]] = {}
        finished = False
        while not finished or len(got) < 3:
            msg = client.recv()
            if msg["event"] == "finished" and msg.get("run") == run_id:
                assert msg["outcome"] == "succeeded"
                finished = True
            elif msg.get("request_id") in (f"{req_prefix}-v", f"{req_prefix}-c", f"{req_prefix}-s"):
                got[msg["request_id"]] = msg

        assert got[f"{req_prefix}-v"] == {"event": "variables", "request_id": f"{req_prefix}-v", "variables": []}
        assert got[f"{req_prefix}-c"] == {"event": "completions", "request_id": f"{req_prefix}-c", "items": []}
        sev = got[f"{req_prefix}-s"]
        assert sev["event"] == "schema" and sev["tables"] == [] and sev.get("error")
        if after_round_check is not None:
            after_round_check()

    # Case 1: 384 KiB stdin_reply followed by ~320ms CPU work.
    _run_round(
        f"{prefix}-cpu",
        (
            "answer = input('prompt: ')\n"
            "_end = time.monotonic() + 0.32\n"
            "_acc = 0\n"
            "while time.monotonic() < _end:\n"
            "    _acc += sum(range(2_000_000))\n"
        ),
        f"{prefix}1",
        slow_drain=False,
    )
    outs = client.exec_ok("chk-1", "(len(answer), repr_hits, dir_hits, sql_hits)")
    assert outs[0]["text"] == f"({384 * 1024}, 0, 0, 0)"

    # Case 2: Slow-drained 384 KiB stdin_reply (~170ms across 16 KiB chunks) + short CPU work.
    _run_round(
        f"{prefix}-stall",
        "answer2 = input('prompt2: ')\n_acc2 = sum(range(100_000))\n",
        f"{prefix}2",
        slow_drain=True,
    )
    outs = client.exec_ok("chk-2", "(len(answer2), repr_hits, dir_hits, sql_hits)")
    assert outs[0]["text"] == f"({384 * 1024}, 0, 0, 0)"

    # Case 3: Non-positive, extreme finite negative, and already-elapsed offsets expire immediately.
    for suffix, off in (("zero", 0), ("neg", -25), ("neg-1e308", -1e308), ("neg-fmax", -sys.float_info.max), ("past", 10)):
        client.request("inspect_vars", request_id=f"{prefix}3-v-{suffix}", timeout_ms=5000, deadline_offset_ms=off)
        assert client.recv() == {"event": "variables", "request_id": f"{prefix}3-v-{suffix}", "variables": []}
        client.request("complete", request_id=f"{prefix}3-c-{suffix}", code=complete_code, line=0, col=complete_col, timeout_ms=5000, deadline_offset_ms=off)
        assert client.recv() == {"event": "completions", "request_id": f"{prefix}3-c-{suffix}", "items": []}
        client.request("introspect_schema", request_id=f"{prefix}3-s-{suffix}", connection=sqlite_conn, timeout_ms=5000, deadline_offset_ms=off)
        sev = client.recv()
        assert sev["event"] == "schema" and sev["tables"] == [] and "timed out" in sev.get("error", "").lower()
    if after_round_check is not None:
        after_round_check()

    # Fresh non-expired inspections still succeed cleanly and invoke all spies.
    ok_off = round((time.monotonic() + 5.0 - host_ready_at) * 1000.0, 3)
    client.request("inspect_vars", request_id=f"{prefix}-ok-v", timeout_ms=5000, deadline_offset_ms=ok_off)
    assert any(v["name"] == "spy" for v in client.recv()["variables"])
    client.request("complete", request_id=f"{prefix}-ok-c", code=complete_code, line=0, col=complete_col, timeout_ms=5000, deadline_offset_ms=ok_off)
    assert any(i["label"] == expected_complete_label for i in client.recv()["items"])
    client.request("introspect_schema", request_id=f"{prefix}-ok-s", connection=sqlite_conn, timeout_ms=5000, deadline_offset_ms=ok_off)
    assert [t["table"] for t in client.recv()["tables"]] == ["items"]

    expr = "(repr_hits >= 1, dir_hits >= 1, sql_hits >= 1)" if check_dir_hits else "(repr_hits >= 1, sql_hits >= 1)"
    expected = "(True, True, True)" if check_dir_hits else "(True, True)"
    assert client.exec_ok("chk-3", expr)[0]["text"] == expected


def dispatch_jupyter_silent(
    bridge: Any,
    msg_id: str,
    chunks: Sequence[str],
    *,
    status: str = "ok",
) -> None:
    for text in chunks:
        bridge._dispatch_jupyter_msg({
            "header": {"msg_type": "stream"},
            "parent_header": {"msg_id": msg_id},
            "content": {"name": "stdout", "text": text},
        })
    bridge._dispatch_jupyter_msg({
        "header": {"msg_type": "execute_reply"},
        "parent_header": {"msg_id": msg_id},
        "content": {"status": status},
    })
    bridge._dispatch_jupyter_msg({
        "header": {"msg_type": "status"},
        "parent_header": {"msg_id": msg_id},
        "content": {"execution_state": "idle"},
    })


def install_fake_clock(
    monkeypatch: pytest.MonkeyPatch,
    module: Any,
    *,
    mono: float = 500.0,
    wall: float = 1_700_000_000.0,
) -> dict[str, float]:
    clock = {"mono": mono, "wall": wall}
    monkeypatch.setattr(module.time, "monotonic", lambda: clock["mono"])
    monkeypatch.setattr(module.time, "time", lambda: clock["wall"])
    return clock


class TimerTracker:
    def __init__(self, monkeypatch: pytest.MonkeyPatch, module: Any) -> None:
        self._orig_cls = threading.Timer
        self._created: list[threading.Timer] = []

        def _track(interval: float, fn: Any, *args: Any, **kwargs: Any) -> threading.Timer:
            timer = self._orig_cls(interval, fn, *args, **kwargs)
            self._created.append(timer)
            return timer

        monkeypatch.setattr(module.threading, "Timer", _track)

    def assert_zero_stray(self) -> None:
        live = [t for t in self._created if t.is_alive()]
        assert live == [], f"Stray deadline timers left alive: {live}"
        all_live = [t for t in threading.enumerate() if isinstance(t, self._orig_cls) and t.is_alive()]
        assert all_live == [], f"Global stray Timer threads left alive: {all_live}"
        self._created.clear()


class FakeMacosKeychain:
    """In-memory fake of macOS Security.framework + CoreFoundation ctypes APIs."""

    def __init__(self) -> None:
        self.store: dict[tuple[bytes, bytes], bytes] = {}
        self.items_by_id: dict[int, tuple[bytes, bytes]] = {}
        self.freed_ptrs: list[int] = []
        self.released_items: list[int] = []
        self._buffers: dict[int, Any] = {}
        self._next_id = 100

    def SecKeychainAddGenericPassword(
        self, _kc: Any, sl: int, svc: bytes, al: int, acct: bytes, dl: int, data: bytes, _out: Any,
    ) -> int:
        key = (svc[:sl], acct[:al])
        if key in self.store:
            return -25299
        self.store[key] = data[:dl]
        return 0

    def SecKeychainFindGenericPassword(
        self, _kc: Any, sl: int, svc: bytes, al: int, acct: bytes, plen: Any, pdata: Any, item: Any,
    ) -> int:
        key = (svc[:sl], acct[:al])
        if key not in self.store:
            return -25300
        val = self.store[key]
        if plen is not None and pdata is not None:
            buf = ctypes.create_string_buffer(val, len(val))
            addr = ctypes.addressof(buf)
            self._buffers[addr] = buf
            plen._obj.value = len(val)
            pdata._obj.value = addr
        if item is not None:
            self._next_id += 1
            self.items_by_id[self._next_id] = key
            item._obj.value = self._next_id
        return 0

    def SecKeychainItemModifyAttributesAndData(
        self, item: Any, _attr: Any, dl: int, data: bytes,
    ) -> int:
        self.store[self.items_by_id[item.value]] = data[:dl]
        return 0

    def SecKeychainItemDelete(self, item: Any) -> int:
        self.store.pop(self.items_by_id[item.value], None)
        return 0

    def SecKeychainItemFreeContent(self, _attr: Any, pdata: Any) -> int:
        self.freed_ptrs.append(pdata.value)
        self._buffers.pop(pdata.value, None)
        return 0

    def CFRelease(self, item: Any) -> None:
        self.released_items.append(int(item.value))


@pytest.fixture(autouse=True)
def _restore_sqlite_connect() -> Iterator[None]:
    orig_connect = sqlite3.connect
    try:
        yield
    finally:
        sqlite3.connect = orig_connect


@pytest.fixture
def local_worker(tmp_path: Path) -> Iterator[JsonLineClient]:
    with spawn_local_worker(tmp_path, check_ready_meta=True, wait_timeout=3.0) as client:
        yield client


@pytest.fixture
def mock_colab_server() -> Iterator[MockColabServer]:
    with closing(MockColabServer()) as server:
        yield server
