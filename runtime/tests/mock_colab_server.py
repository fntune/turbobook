"""Pure-stdlib mock Google Colaboratory, Drive v3, and Jupyter Proxy WebSocket server."""

from __future__ import annotations

import ast
import base64
import contextlib
import hashlib
import http.server
from http import HTTPStatus
import io
import json
import queue
import re
import socketserver
import struct
import threading
import time
import types
import urllib.parse
import uuid
from collections.abc import Callable
from typing import Any

WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
_EXEC_LOCK = threading.Lock()


def _ws_recv_frame(sock: Any) -> tuple[int, bytes] | None:
    def _read_exact(n: int) -> bytes:
        buf = bytearray()
        while len(buf) < n:
            chunk = sock.recv(n - len(buf))
            if not chunk:
                raise EOFError
            buf.extend(chunk)
        return bytes(buf)

    try:
        head = _read_exact(2)
    except (EOFError, OSError):
        return None
    opcode = head[0] & 0x0F
    masked = (head[1] & 0x80) != 0
    length = head[1] & 0x7F
    if length == 126:
        length = struct.unpack("!H", _read_exact(2))[0]
    elif length == 127:
        length = struct.unpack("!Q", _read_exact(8))[0]
    mask = _read_exact(4) if masked else b""
    payload = _read_exact(length) if length else b""
    if masked:
        payload = bytes(b ^ mask[i & 3] for i, b in enumerate(payload))
    return opcode, payload


def _ws_send_frame(sock: Any, opcode: int, payload: bytes) -> None:
    header = bytearray([0x80 | (opcode & 0x0F)])
    length = len(payload)
    if length < 126:
        header.append(length)
    elif length < 65536:
        header.append(126)
        header.extend(struct.pack("!H", length))
    else:
        header.append(127)
        header.extend(struct.pack("!Q", length))
    sock.sendall(bytes(header) + payload)


class _MockKernel:
    def __init__(self, kernel_id: str) -> None:
        self.kernel_id = kernel_id
        self.globals: dict[str, Any] = {}
        self.interrupt_event = threading.Event()
        self.stdin_queue: queue.Queue[str] = queue.Queue()
        self._exec_queue: queue.Queue[Callable[[], None] | None] = queue.Queue()
        self._closed = False
        self._worker = threading.Thread(
            target=self._run_loop, name=f"mock-kernel-{kernel_id}", daemon=True
        )
        self._worker.start()

    def _run_loop(self) -> None:
        while True:
            task = self._exec_queue.get()
            if task is None:
                return
            try:
                task()
            except (BrokenPipeError, ConnectionResetError, OSError):
                pass

    def submit(self, fn: Callable[[], None]) -> None:
        if not self._closed:
            self._exec_queue.put(fn)

    def reset(self) -> None:
        done = threading.Event()

        def _do_reset() -> None:
            conns = self.globals.get("__turbobook_sql_conns__")
            if isinstance(conns, dict):
                for c in list(conns.values()):
                    with contextlib.suppress(Exception):
                        c.close()
            self.globals.clear()
            self.interrupt_event.clear()
            done.set()

        if not self._closed:
            self._exec_queue.put(_do_reset)
            done.wait(timeout=5.0)
        else:
            self.globals.clear()
            self.interrupt_event.clear()

    def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        self._exec_queue.put(None)
        if self._worker.is_alive() and threading.current_thread() is not self._worker:
            self._worker.join(timeout=2.0)


class _ThreadingHTTPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


class MockColabServer:
    def __init__(self, expected_token: str = "test-colab-oauth-token") -> None:
        self.expected_token = expected_token
        self.lock = threading.Lock()
        self._rt_seq = 0
        self._kernel_seq = 0
        self._drive_seq = 0
        self.runtimes: dict[str, dict[str, Any]] = {}
        self.proxy_tokens: dict[str, str] = {}
        self.kernels: dict[str, _MockKernel] = {}
        self.deleted_runtimes: list[str] = []
        self.runtime_create_status = HTTPStatus.CREATED
        self.runtime_delete_status = HTTPStatus.OK
        self.restarts: dict[str, int] = {}
        self.interrupts: dict[str, int] = {}
        self.remote_files: dict[str, dict[str, bytes]] = {}
        self.drive_files: dict[str, dict[str, Any]] = {}
        self.specs: list[dict[str, Any]] = [
            {
                "key": {"variant": "VARIANT_CPU", "accelerator": "NONE", "shape": "SHAPE_STANDARD"},
                "eligible": True,
            },
            {
                "key": {"variant": "VARIANT_GPU", "accelerator": "T4", "shape": "SHAPE_STANDARD"},
                "eligible": True,
            },
            {
                "key": {"variant": "VARIANT_GPU", "accelerator": "L4", "shape": "SHAPE_STANDARD"},
            },
            {
                "key": {"variant": "VARIANT_GPU", "accelerator": "A100", "shape": "SHAPE_HIGHMEM"},
                "eligible": False,
            },
            {
                "key": {"variant": "VARIANT_TPU", "accelerator": "v5e1", "shape": "SHAPE_STANDARD"},
                "eligible": True,
            },
        ]

        server_ref = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                return

            def _send_json(self, code: int, obj: Any) -> None:
                body = json.dumps(obj).encode("utf-8")
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def _send_bytes(self, code: int, data: bytes, ctype: str = "application/octet-stream") -> None:
                self.send_response(code)
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def _check_bearer(self) -> bool:
                auth = self.headers.get("Authorization", "")
                if auth != f"Bearer {server_ref.expected_token}":
                    self._send_json(401, {"error": f"unauthorized bearer: {auth}"})
                    return False
                return True

            def _check_proxy_token(self, rt_id: str, query: dict[str, list[str]]) -> bool:
                expected = server_ref.proxy_tokens.get(rt_id)
                got = self.headers.get("X-Colab-Runtime-Proxy-Token") or (
                    query.get("colab-runtime-proxy-token", [None])[0]
                )
                if not expected or got != expected:
                    self._send_json(403, {"error": f"invalid proxy token: {got}"})
                    return False
                return True

            def _read_body(self) -> bytes:
                length = int(self.headers.get("Content-Length") or "0")
                return self.rfile.read(length) if length > 0 else b""

            def do_GET(self) -> None:  # noqa: N802
                parsed = urllib.parse.urlsplit(self.path)
                path = parsed.path
                query = urllib.parse.parse_qs(parsed.query)

                if path == "/v1beta/runtimespecs":
                    if not self._check_bearer():
                        return
                    self._send_json(200, {"runtimeSpecs": server_ref.specs})
                    return

                if path == "/v1beta/runtimes":
                    if not self._check_bearer():
                        return
                    with server_ref.lock:
                        items = list(server_ref.runtimes.values())
                    self._send_json(200, {"runtimes": items})
                    return

                if path.startswith("/v1beta/runtimes/"):
                    if not self._check_bearer():
                        return
                    rt_id = path.split("/v1beta/runtimes/", 1)[1]
                    with server_ref.lock:
                        rt = server_ref.runtimes.get(rt_id)
                    if rt is None:
                        self._send_json(404, {"error": "runtime not found"})
                    else:
                        self._send_json(200, rt)
                    return

                if path.startswith("/proxy/"):
                    self._handle_proxy_get(path, query)
                    return

                if path == "/drive/v3/files":
                    if not self._check_bearer():
                        return
                    q = query.get("q", [""])[0]
                    name_filter = None
                    m = re.search(r"name contains '([^']*)'", q)
                    if m and m.group(1) != ".ipynb":
                        name_filter = m.group(1).lower()
                    # Check if there's a second `name contains` after `.ipynb`
                    all_m = re.findall(r"name contains '([^']*)'", q)
                    if len(all_m) >= 2:
                        name_filter = all_m[-1].lower()
                    with server_ref.lock:
                        files = []
                        for f in server_ref.drive_files.values():
                            if name_filter and name_filter not in f["meta"]["name"].lower():
                                continue
                            files.append(dict(f["meta"]))
                    self._send_json(200, {"files": files})
                    return

                if path.startswith("/drive/v3/files/"):
                    if not self._check_bearer():
                        return
                    fid = urllib.parse.unquote(path.split("/drive/v3/files/", 1)[1])
                    with server_ref.lock:
                        entry = server_ref.drive_files.get(fid)
                    if entry is None:
                        self._send_json(404, {"error": "drive file not found"})
                        return
                    if query.get("alt", [""])[0] == "media":
                        self._send_bytes(200, entry["content"], "application/json")
                    else:
                        self._send_json(200, entry["meta"])
                    return

                self._send_json(404, {"error": f"unknown GET {path}"})

            def do_POST(self) -> None:  # noqa: N802
                parsed = urllib.parse.urlsplit(self.path)
                path = parsed.path
                query = urllib.parse.parse_qs(parsed.query)
                body = self._read_body()

                if path == "/v1beta/runtimes":
                    if not self._check_bearer():
                        return
                    req = json.loads(body.decode("utf-8") or "{}")
                    spec = req.get("runtimeSpec") or {
                        "variant": "VARIANT_CPU",
                        "accelerator": "NONE",
                        "shape": "SHAPE_STANDARD",
                    }
                    rt = server_ref.create_runtime_record(spec)
                    self._send_json(server_ref.runtime_create_status, rt)
                    return

                if path.startswith("/proxy/"):
                    parts = path.split("/")
                    # /proxy/<rt_id>/api/kernels[/{kid}/(interrupt|restart)]
                    rt_id = parts[2]
                    if not self._check_proxy_token(rt_id, query):
                        return
                    sub = "/" + "/".join(parts[3:])
                    if sub == "/api/kernels":
                        kid = server_ref.create_kernel_record()
                        self._send_json(201, {"id": kid, "name": "python3"})
                        return
                    if sub.startswith("/api/kernels/") and sub.endswith("/interrupt"):
                        kid = parts[5]
                        with server_ref.lock:
                            k = server_ref.kernels.get(kid)
                            server_ref.interrupts[kid] = server_ref.interrupts.get(kid, 0) + 1
                        if k is not None:
                            k.interrupt_event.set()
                        self._send_json(204, {})
                        return
                    if sub.startswith("/api/kernels/") and sub.endswith("/restart"):
                        kid = parts[5]
                        with server_ref.lock:
                            k = server_ref.kernels.get(kid)
                            server_ref.restarts[kid] = server_ref.restarts.get(kid, 0) + 1
                        if k is None:
                            self._send_json(404, {"error": "kernel not found"})
                            return
                        k.reset()
                        self._send_json(200, {"id": kid, "name": "python3"})
                        return

                if path == "/upload/drive/v3/files":
                    if not self._check_bearer():
                        return
                    ctype = self.headers.get("Content-Type", "")
                    m = re.search(r"boundary=([^\s;]+)", ctype)
                    if not m:
                        self._send_json(400, {"error": "missing multipart boundary"})
                        return
                    boundary = ("--" + m.group(1)).encode("utf-8")
                    chunks = body.split(boundary)
                    meta_part = json.loads(chunks[1].split(b"\r\n\r\n", 1)[1].strip())
                    raw_content = chunks[2].split(b"\r\n\r\n", 1)[1]
                    if raw_content.endswith(b"\r\n"):
                        raw_content = raw_content[:-2]
                    meta = server_ref.add_drive_file(
                        name=meta_part.get("name", "untitled.ipynb"),
                        content=raw_content,
                    )
                    self._send_json(200, meta)
                    return

                self._send_json(404, {"error": f"unknown POST {path}"})

            def do_PUT(self) -> None:  # noqa: N802
                parsed = urllib.parse.urlsplit(self.path)
                path = parsed.path
                query = urllib.parse.parse_qs(parsed.query)
                body = self._read_body()
                if path.startswith("/proxy/"):
                    parts = path.split("/")
                    rt_id = parts[2]
                    if not self._check_proxy_token(rt_id, query):
                        return
                    prefix = f"/proxy/{rt_id}/api/contents/"
                    if path.startswith(prefix):
                        remote_path = urllib.parse.unquote(path[len(prefix) :])
                        payload = json.loads(body.decode("utf-8"))
                        raw = base64.b64decode(payload["content"])
                        with server_ref.lock:
                            server_ref.remote_files.setdefault(rt_id, {})[remote_path] = raw
                        self._send_json(200, {"path": remote_path, "size": len(raw)})
                        return
                self._send_json(404, {"error": f"unknown PUT {path}"})

            def do_PATCH(self) -> None:  # noqa: N802
                parsed = urllib.parse.urlsplit(self.path)
                path = parsed.path
                body = self._read_body()
                if path.startswith("/upload/drive/v3/files/"):
                    if not self._check_bearer():
                        return
                    fid = urllib.parse.unquote(path.split("/upload/drive/v3/files/", 1)[1])
                    with server_ref.lock:
                        entry = server_ref.drive_files.get(fid)
                        if entry is None:
                            self._send_json(404, {"error": "file not found"})
                            return
                        entry["content"] = body
                        entry["rev"] += 1
                        entry["meta"]["headRevisionId"] = f"rev-{entry['rev']}"
                        entry["meta"]["modifiedTime"] = f"2026-12-05T12:{entry['rev']:02d}:00Z"
                        entry["meta"]["size"] = str(len(body))
                        meta = dict(entry["meta"])
                    self._send_json(200, meta)
                    return
                self._send_json(404, {"error": f"unknown PATCH {path}"})

            def do_DELETE(self) -> None:  # noqa: N802
                parsed = urllib.parse.urlsplit(self.path)
                path = parsed.path
                parts = path.split("/")
                if len(parts) == 6 and parts[1] == "proxy" and parts[3:5] == ["api", "kernels"]:
                    if not self._check_proxy_token(parts[2], urllib.parse.parse_qs(parsed.query)):
                        return
                    with server_ref.lock:
                        removed = server_ref.kernels.pop(parts[5], None)
                    if removed is None:
                        self._send_json(404, {"error": "kernel not found"})
                    else:
                        removed.close()
                        self._send_json(204, {})
                    return
                if path.startswith("/v1beta/runtimes/"):
                    if not self._check_bearer():
                        return
                    if server_ref.runtime_delete_status != HTTPStatus.OK:
                        self._send_json(server_ref.runtime_delete_status, {"error": "runtime deletion failed"})
                        return
                    rt_id = path.split("/v1beta/runtimes/", 1)[1]
                    with server_ref.lock:
                        existed = server_ref.runtimes.pop(rt_id, None)
                        server_ref.proxy_tokens.pop(rt_id, None)
                        if existed is not None:
                            server_ref.deleted_runtimes.append(f"runtimes/{rt_id}")
                    if existed is None:
                        self._send_json(404, {"error": "runtime not found"})
                    else:
                        self._send_json(200, {})
                    return
                self._send_json(404, {"error": f"unknown DELETE {path}"})

            def _handle_proxy_get(self, path: str, query: dict[str, list[str]]) -> None:
                parts = path.split("/")
                rt_id = parts[2]
                if not self._check_proxy_token(rt_id, query):
                    return
                files_prefix = f"/proxy/{rt_id}/files/"
                if path.startswith(files_prefix):
                    remote_path = urllib.parse.unquote(path[len(files_prefix) :])
                    with server_ref.lock:
                        raw = server_ref.remote_files.get(rt_id, {}).get(remote_path)
                    if raw is None:
                        self._send_json(404, {"error": "remote file not found"})
                    else:
                        self._send_bytes(200, raw)
                    return

                if path.endswith("/channels") and self.headers.get("Upgrade", "").lower() == "websocket":
                    kid = parts[5]
                    with server_ref.lock:
                        kernel = server_ref.kernels.get(kid)
                    if kernel is None:
                        self._send_json(404, {"error": "kernel not found"})
                        return
                    ws_key = self.headers.get("Sec-WebSocket-Key", "")
                    accept = base64.b64encode(
                        hashlib.sha1((ws_key + WS_GUID).encode("ascii")).digest()
                    ).decode("ascii")
                    handshake = (
                        "HTTP/1.1 101 Switching Protocols\r\n"
                        "Upgrade: websocket\r\n"
                        "Connection: Upgrade\r\n"
                        f"Sec-WebSocket-Accept: {accept}\r\n\r\n"
                    )
                    self.connection.sendall(handshake.encode("ascii"))
                    self.close_connection = True
                    server_ref._serve_ws_kernel(self.connection, kernel)
                    return

                self._send_json(404, {"error": f"unknown proxy GET {path}"})

        self._httpd = _ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self._httpd.server_address[1]
        self.base_url = f"http://127.0.0.1:{self.port}"
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)
        self._thread.start()

    def create_kernel_record(self) -> str:
        with self.lock:
            self._kernel_seq += 1
            kernel_id = f"k-{self._kernel_seq}"
            self.kernels[kernel_id] = _MockKernel(kernel_id)
            return kernel_id

    def create_runtime_record(self, spec: dict[str, Any]) -> dict[str, Any]:
        with self.lock:
            self._rt_seq += 1
            rt_id = f"mock-{self._rt_seq}"
            ptok = f"mock-proxy-secret-{rt_id}"
            self.proxy_tokens[rt_id] = ptok
            rt = {
                "name": f"runtimes/{rt_id}",
                "runtimeSpec": spec,
                "version": "2026-04-mock",
                "connectionInfo": {
                    "url": f"{self.base_url}/proxy/{rt_id}",
                    "token": ptok,
                    "expireTime": "2099-01-01T00:00:00Z",
                },
            }
            self.runtimes[rt_id] = rt
            return rt

    def add_drive_file(
        self,
        name: str,
        content: bytes,
        *,
        file_id: str | None = None,
    ) -> dict[str, Any]:
        with self.lock:
            self._drive_seq += 1
            fid = file_id or f"driveFileId{self._drive_seq:08d}"
            meta = {
                "id": fid,
                "name": name,
                "modifiedTime": "2026-12-05T10:00:00Z",
                "headRevisionId": "rev-1",
                "webViewLink": f"https://colab.research.google.com/drive/{fid}",
                "mimeType": "application/vnd.google.colaboratory",
                "size": str(len(content)),
            }
            self.drive_files[fid] = {"meta": meta, "content": content, "rev": 1}
            return dict(meta)

    def bump_remote_drive_file(self, file_id: str, new_content: bytes) -> dict[str, Any]:
        with self.lock:
            entry = self.drive_files[file_id]
            entry["content"] = new_content
            entry["rev"] += 1
            entry["meta"]["headRevisionId"] = f"rev-{entry['rev']}"
            entry["meta"]["modifiedTime"] = f"2026-12-05T15:{entry['rev']:02d}:00Z"
            entry["meta"]["size"] = str(len(new_content))
            return dict(entry["meta"])

    def env_vars(self) -> dict[str, str]:
        return {
            "TURBOBOOK_COLAB_API_BASE": self.base_url,
            "TURBOBOOK_DRIVE_API_BASE": self.base_url,
            "TURBOBOOK_COLAB_TOKEN": self.expected_token,
        }

    def close(self) -> None:
        self._httpd.shutdown()
        self._httpd.server_close()
        with self.lock:
            kernels = list(self.kernels.values())
        for kernel in kernels:
            kernel.close()

    def _serve_ws_kernel(self, sock: Any, kernel: _MockKernel) -> None:
        send_lock = threading.Lock()

        def send_msg(channel: str, msg_type: str, content: dict[str, Any], parent_header: dict[str, Any]) -> bool:
            envelope = {
                "channel": channel,
                "header": {
                    "msg_id": uuid.uuid4().hex,
                    "msg_type": msg_type,
                    "version": "5.3",
                },
                "parent_header": parent_header,
                "metadata": {},
                "content": content,
            }
            try:
                with send_lock:
                    _ws_send_frame(sock, 0x1, json.dumps(envelope).encode("utf-8"))
                return True
            except (BrokenPipeError, ConnectionResetError, OSError):
                return False

        def run_code(code: str, parent_header: dict[str, Any], silent: bool) -> None:
            kernel.interrupt_event.clear()

            def _mock_input(prompt: str = "") -> str:
                if not send_msg("stdin", "input_request", {"prompt": str(prompt), "password": False}, parent_header):
                    raise EOFError("client disconnected")
                return kernel.stdin_queue.get(timeout=10.0)

            def _mock_display(data: Any, raw: bool = False) -> None:
                if raw and isinstance(data, dict):
                    send_msg("iopub", "display_data", {"data": data, "metadata": {}}, parent_header)
                else:
                    send_msg(
                        "iopub",
                        "display_data",
                        {"data": {"text/plain": repr(data)}, "metadata": {}},
                        parent_header,
                    )

            fake_ipy_display = types.ModuleType("IPython.display")
            fake_ipy_display.display = _mock_display  # type: ignore[attr-defined]
            fake_ipy = types.ModuleType("IPython")
            fake_ipy.display = fake_ipy_display  # type: ignore[attr-defined]

            out_buf = io.StringIO()
            err_buf = io.StringIO()

            # Provide mock helper for interruptible wait & rich display
            def _wait_interruptible(secs: float) -> None:
                send_msg(
                    "iopub",
                    "stream",
                    {"name": "stdout", "text": "__WAIT_READY__\n"},
                    parent_header,
                )
                deadline = time.time() + secs
                while time.time() < deadline:
                    if kernel.interrupt_event.is_set():
                        raise KeyboardInterrupt("interrupted")
                    time.sleep(0.02)

            ns = kernel.globals
            ns.setdefault("__builtins__", __builtins__)
            ns["input"] = _mock_input
            ns["display"] = _mock_display
            ns["_wait_interruptible"] = _wait_interruptible

            import sys

            with _EXEC_LOCK:
                prev_ipy = sys.modules.get("IPython")
                prev_ipy_disp = sys.modules.get("IPython.display")
                sys.modules["IPython"] = fake_ipy
                sys.modules["IPython.display"] = fake_ipy_display
                try:
                    tree = ast.parse(code, mode="exec")
                    last_expr = None
                    if tree.body and isinstance(tree.body[-1], ast.Expr):
                        last_expr = ast.Expression(tree.body.pop().value)
                    with contextlib.redirect_stdout(out_buf), contextlib.redirect_stderr(err_buf):
                        exec(compile(tree, "<colab>", "exec"), ns)
                        result = eval(compile(last_expr, "<colab>", "eval"), ns) if last_expr is not None else None
                    stdout_text = out_buf.getvalue()
                    stderr_text = err_buf.getvalue()
                    # A shell reply can arrive before the final IOPub data.
                    if stdout_text:
                        send_msg("shell", "execute_reply", {"status": "ok"}, parent_header)
                        send_msg("iopub", "stream", {"name": "stdout", "text": stdout_text}, parent_header)
                    if stderr_text:
                        send_msg("iopub", "stream", {"name": "stderr", "text": stderr_text}, parent_header)
                    if result is not None and not silent:
                        send_msg(
                            "iopub",
                            "execute_result",
                            {"data": {"text/plain": repr(result)}, "metadata": {}},
                            parent_header,
                        )
                    send_msg("iopub", "status", {"execution_state": "idle"}, parent_header)
                    if not stdout_text:
                        send_msg("shell", "execute_reply", {"status": "ok"}, parent_header)
                except KeyboardInterrupt:
                    send_msg(
                        "iopub",
                        "error",
                        {"ename": "KeyboardInterrupt", "evalue": "interrupted", "traceback": ["KeyboardInterrupt"]},
                        parent_header,
                    )
                    send_msg(
                        "shell",
                        "execute_reply",
                        {"status": "abort", "ename": "KeyboardInterrupt", "evalue": "interrupted"},
                        parent_header,
                    )
                    send_msg("iopub", "status", {"execution_state": "idle"}, parent_header)
                except Exception as err:
                    stdout_text = out_buf.getvalue()
                    if stdout_text:
                        send_msg("iopub", "stream", {"name": "stdout", "text": stdout_text}, parent_header)
                    send_msg(
                        "iopub",
                        "error",
                        {
                            "ename": type(err).__name__,
                            "evalue": str(err),
                            "traceback": [f"{type(err).__name__}: {err}"],
                        },
                        parent_header,
                    )
                    send_msg(
                        "shell",
                        "execute_reply",
                        {"status": "error", "ename": type(err).__name__, "evalue": str(err)},
                        parent_header,
                    )
                    send_msg("iopub", "status", {"execution_state": "idle"}, parent_header)
                finally:
                    if prev_ipy is None:
                        sys.modules.pop("IPython", None)
                    else:
                        sys.modules["IPython"] = prev_ipy
                    if prev_ipy_disp is None:
                        sys.modules.pop("IPython.display", None)
                    else:
                        sys.modules["IPython.display"] = prev_ipy_disp

        while True:
            frame = _ws_recv_frame(sock)
            if frame is None:
                break
            opcode, payload = frame
            if opcode == 0x8:
                try:
                    _ws_send_frame(sock, 0x8, b"")
                except OSError:
                    pass
                break
            if opcode == 0x9:
                try:
                    _ws_send_frame(sock, 0xA, payload)
                except (BrokenPipeError, ConnectionResetError, OSError):
                    break
                continue
            if opcode != 0x1:
                continue
            msg = json.loads(payload.decode("utf-8"))
            header = msg.get("header") or {}
            msg_type = header.get("msg_type")
            content = msg.get("content") or {}
            if msg_type == "execute_request":
                code = str(content.get("code", ""))
                silent = bool(content.get("silent", False))
                kernel.submit(lambda c=code, h=header, s=silent: run_code(c, h, s))
            elif msg_type == "input_reply":
                kernel.stdin_queue.put(str(content.get("value", "")))
            elif msg_type == "complete_request":
                code = str(content.get("code", ""))
                cursor_pos = int(content.get("cursor_pos", len(code)))
                prefix = re.split(r"[^A-Za-z0-9_]", code[:cursor_pos])[-1]
                matches = sorted(
                    k
                    for k in kernel.globals
                    if not k.startswith("_") and k.startswith(prefix)
                )
                send_msg("shell", "complete_reply", {"status": "ok", "matches": matches}, header)
