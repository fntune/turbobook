"""Google Colab remote Jupyter kernel WebSocket bridge worker.

Embedded by ``src/worker.rs`` after ``deadlines.py`` and ``colab_http.py``
(``COLAB_BRIDGE_SCRIPT``) for live notebook execution over a private socketpair.
"""

import base64, hashlib, logging, queue, select, ssl, struct, uuid
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from typing import Any, NamedTuple

if "_inspection_deadline" not in globals() or "_http_json" not in globals():
    import contextlib, datetime, importlib, json, os, re, secrets, socket, sys, threading, time, urllib.parse
    from pathlib import Path
    _pfx = f"{__package__}." if __package__ else ("" if __name__ == "__main__" else "runtime.turbobook_runtime.")
    for _mn, _ck in (("deadlines", "_inspection_deadline"), ("colab_http", "_http_json")):
        if _ck not in globals():
            _m = importlib.import_module(f"{_pfx}{_mn}")
            globals().update({k: getattr(_m, k) for k in dir(_m) if not (k.startswith("__") and k.endswith("__"))})
    del _pfx, _mn, _ck, _m

WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
MAX_FRAME_BYTES, MAX_PNG_BYTES = 8 * 1024 * 1024, 2 * 1024 * 1024
MAX_PNG_B64_BYTES = 4 * ((MAX_PNG_BYTES + 2) // 3)
MAX_EVALUE_BYTES, MAX_TB_LINE_BYTES, MAX_TB_LINES, MAX_STDIN_PROMPT_BYTES, MAX_WS_FRAGMENTS = 4096, 2048, 20, 4096, 1024
PROXY_REFRESH_MARGIN_SECS, MAX_EXPLORATIONS, EXPERIMENT_TIMEOUT = 300, 4, 120.0
KERNEL_CREATE_TIMEOUT, KERNEL_CHANNEL_TIMEOUT, KERNEL_DELETE_TIMEOUT, KERNEL_CHECK_TIMEOUT = 30.0, 20.0, 8.0, 3.0
INTERRUPT_TIMEOUT, INTERRUPT_DRAIN_TIMEOUT = 10.0, 12.0
INSPECT_VARS_TIMEOUT, COMPLETE_TIMEOUT, SCHEMA_TIMEOUT, MAX_PENDING_INSPECTIONS = 8.0, 8.0, 10.0, 4
_SQL_ERROR = "Colab supports DuckDB and SQLite with a runtime file path or :memory: only."
_JSON_MIMES = frozenset(("application/json", "application/vnd.turbobook.table+json", "application/vnd.turbobook.chart+json"))


def _ws_xor(data: bytes, key: bytes) -> bytes:
    n = len(data)
    return (int.from_bytes(data, "little") ^ int.from_bytes((key * ((n + 3) // 4))[:n], "little")).to_bytes(n, "little") if n else b""


def _encode_ws_frame(opcode: int, payload: bytes) -> bytes:
    mask_key, n, hdr = secrets.token_bytes(4), len(payload), bytearray([0x80 | (opcode & 0x0F)])
    if n < 126:
        hdr.append(0x80 | n)
    elif n < 65536:
        hdr.append(0x80 | 126)
        hdr.extend(struct.pack("!H", n))
    else:
        hdr.append(0x80 | 127)
        hdr.extend(struct.pack("!Q", n))
    hdr.extend(mask_key)
    return bytes(hdr) + _ws_xor(payload, mask_key)


class _WebSocketClient:
    """Minimal RFC 6455 client with monotonic send deadlines and TLS partial-frame shutdown."""

    def __init__(self, url: str, headers: dict[str, str] | None = None, timeout: float = 15.0) -> None:
        timeout, parsed = _remaining_timeout(timeout), urllib.parse.urlsplit(url)
        if parsed.scheme not in {"ws", "wss"}:
            raise ValueError(f"Unsupported WebSocket scheme: {parsed.scheme!r}")
        if not (host := parsed.hostname):
            raise ValueError("WebSocket URL missing host")
        port = parsed.port or (443 if parsed.scheme == "wss" else 80)
        path = (parsed.path or "/") + (f"?{parsed.query}" if parsed.query else "")
        raw_sock = socket.create_connection((host, port), timeout=timeout)
        if parsed.scheme == "wss":
            try:
                sock: socket.socket = ssl.create_default_context().wrap_socket(raw_sock, server_hostname=host)
            except BaseException:
                raw_sock.close()
                raise
        else:
            sock = raw_sock

        def _fail(msg: str) -> None:
            sock.close()
            raise RuntimeError(msg)

        sock.settimeout(timeout)
        ws_key = base64.b64encode(secrets.token_bytes(16)).decode("ascii")
        req_lines = [
            f"GET {path} HTTP/1.1", f"Host: {host if parsed.port is None else f'{host}:{port}'}",
            "Upgrade: websocket", "Connection: Upgrade", f"Sec-WebSocket-Key: {ws_key}", "Sec-WebSocket-Version: 13",
            *(f"{k}: {v}" for k, v in (headers or {}).items()), "\r\n",
        ]
        sock.sendall("\r\n".join(req_lines).encode("utf-8"))
        rbuf = bytearray()
        while b"\r\n\r\n" not in rbuf:
            if not (chunk := sock.recv(4096)):
                _fail("WebSocket handshake closed by server")
            rbuf.extend(chunk)
            if len(rbuf) > 65536:
                _fail("WebSocket handshake header too large")
        hend = rbuf.index(b"\r\n\r\n")
        htext, self._leftover = bytes(rbuf[:hend]).decode("latin-1"), bytes(rbuf[hend + 4 :])
        if " 101 " not in (sline := htext.splitlines()[0]):
            _fail(f"WebSocket upgrade failed: {sline}")
        exp = base64.b64encode(hashlib.sha1((ws_key + WS_GUID).encode("ascii")).digest()).decode("ascii")
        hdrs = {k.strip().lower(): v.strip() for ln in htext.splitlines()[1:] if ":" in ln for k, v in (ln.split(":", 1),)}
        if hdrs.get("sec-websocket-accept") != exp:
            _fail("Invalid Sec-WebSocket-Accept from server")
        sock.settimeout(None)
        self._sock, self._send_lock, self._closed = sock, threading.Lock(), False

    def _recv_exact(self, n: int) -> bytes:
        out = bytearray()
        if self._leftover:
            take = min(n, len(self._leftover))
            out.extend(self._leftover[:take])
            self._leftover = self._leftover[take:]
        while len(out) < n:
            try:
                chunk = self._sock.recv(n - len(out))
            except (ssl.SSLWantReadError, BlockingIOError):
                select.select([self._sock], [], [], 0.05)
                continue
            except ssl.SSLWantWriteError:
                select.select([], [self._sock], [], 0.05)
                continue
            if not chunk:
                raise EOFError("WebSocket connection closed")
            out.extend(chunk)
        return bytes(out)

    def _send_frame(self, opcode: int, payload: bytes, deadline: float | None = None) -> None:
        dl, timeout_msg = (getattr(_THREAD_LOCAL, "ws_dl", None) if deadline is None else deadline), "WebSocket send timed out."
        if dl is not None and _now() >= dl:
            raise TimeoutError(timeout_msg)
        data = _encode_ws_frame(opcode, payload)
        acquired = self._send_lock.acquire() if dl is None else ((r := dl - _now()) > 0 and self._send_lock.acquire(timeout=r))
        if not acquired:
            raise TimeoutError(timeout_msg)
        try:
            if self._closed:
                raise RuntimeError("WebSocket is closed")
            sock = self._sock
            if dl is None:
                sock.sendall(data)
                return
            if dl - _now() <= 0:
                raise TimeoutError(timeout_msg)
            view, sent, dirty, want_read = memoryview(data), 0, False, False
            while view:
                if (rem := dl - _now()) <= 0:
                    break
                ready = select.select([sock] if want_read else [], [] if want_read else [sock], [], rem)[0 if want_read else 1]
                # Re-check deadline after select() AND settimeout(0.0) so expired frames never leak bytes.
                if not ready or _now() >= dl:
                    break
                want_read, prev = False, sock.gettimeout()
                sock.settimeout(0.0)
                try:
                    if _now() >= dl:
                        break
                    if (wrote := sock.send(view[:8192])) <= 0:
                        raise OSError("WebSocket send closed")
                    sent += wrote
                    view = view[wrote:]
                except ssl.SSLWantReadError:
                    dirty = want_read = True
                except ssl.SSLWantWriteError:
                    dirty = True
                except BlockingIOError:
                    pass
                finally:
                    with contextlib.suppress(Exception):
                        sock.settimeout(prev)
            if view:
                # Close socket if any frame bytes or TLS renegotiation state entered the stream.
                if sent or dirty:
                    self._closed = True
                    _shut_socks([sock])
                raise TimeoutError(timeout_msg)
        finally:
            self._send_lock.release()

    def send_text(self, text: str, deadline: float | None = None) -> None:
        self._send_frame(0x1, text.encode("utf-8"), deadline=deadline)

    def recv_text(self) -> str | None:
        frags, msg_op, total, count = [], None, 0, 0
        while True:
            head = self._recv_exact(2)
            fin, op, masked, n = (head[0] & 0x80) != 0, head[0] & 0x0F, (head[1] & 0x80) != 0, head[1] & 0x7F
            if n == 126:
                n = struct.unpack("!H", self._recv_exact(2))[0]
            elif n == 127:
                n = struct.unpack("!Q", self._recv_exact(8))[0]
            if n > MAX_FRAME_BYTES:
                raise RuntimeError(f"WebSocket frame too large ({n} bytes)")
            mask_key = self._recv_exact(4) if masked else b""
            payload = _ws_xor(self._recv_exact(n), mask_key) if (n and masked) else (self._recv_exact(n) if n else b"")
            if op == 0x8:
                with contextlib.suppress(Exception):
                    self._send_frame(0x8, payload[:2])
                self.close()
                return None
            if op == 0x9:
                with contextlib.suppress(Exception):
                    self._send_frame(0xA, payload)
                continue
            if op == 0xA:
                continue
            if op in (0x1, 0x2):
                if msg_op is not None:
                    raise RuntimeError("Interleaved WebSocket data frame")
                msg_op, frags, total, count = op, [payload], len(payload), 1
            elif op == 0x0:
                if msg_op is None:
                    raise RuntimeError("Unexpected WebSocket continuation frame")
                count, total = count + 1, total + len(payload)
                if count > MAX_WS_FRAGMENTS:
                    raise RuntimeError(f"WebSocket message exceeded {MAX_WS_FRAGMENTS} fragments")
                if total > MAX_FRAME_BYTES:
                    raise RuntimeError(f"WebSocket message too large ({total} bytes)")
                frags.append(payload)
            else:
                continue
            if fin:
                return b"".join(frags).decode("utf-8", errors="replace")

    def close(self) -> None:
        with self._send_lock:
            if self._closed:
                return
            self._closed = True
        with contextlib.suppress(OSError):
            self._sock.shutdown(socket.SHUT_RDWR)
        with contextlib.suppress(OSError):
            self._sock.close()


def _remote_isolated(code: str, with_ns: bool = False, ns_key: str = "_ns", extra: str = "") -> str:
    """Wrap remote kernel code with real __builtins__ (immune to user namespace shadowing)."""
    ns = f",{ns_key!r}:_f.__globals__" if with_ns else ""
    return (
        f"(lambda _f:(lambda _b:_b['exec']({code!r},{{'__builtins__':_b{ns}{extra}}}))"
        f"(_f.__builtins__ if '__getitem__' in _f.__builtins__.__class__.__dict__ else _f.__builtins__.__dict__))(lambda:0)"
    )


_REMOTE_INFO_CODE = _remote_isolated(
    'import json as _j,os as _o,resource as _r,sys as _s\n'
    '_m=_r.getrusage(_r.RUSAGE_SELF).ru_maxrss*(1024 if _s.platform.startswith("linux") else 1)\n'
    'print("__TB_INFO__"+_j.dumps({"pid":_o.getpid(),"python_version":f"{_s.version_info.major}.{_s.version_info.minor}.{_s.version_info.micro}","rss_bytes":int(_m)}))'
)

_REMOTE_VARS_CODE = _remote_isolated(
    r"""import json as _j,reprlib as _rl,sys as _sy,types as _t
_u=lambda s:str(s).encode("utf-8","replace").decode("utf-8")
_rp=_rl.Repr()
_rp.maxlevel,_rp.maxtuple,_rp.maxlist,_rp.maxarray=3,6,6,6
_rp.maxdict,_rp.maxset,_rp.maxfrozenset,_rp.maxdeque=4,6,6,6
_rp.maxstring,_rp.maxlong,_rp.maxother=96,40,120
_sk,_out={"In","Out","get_ipython","exit","quit","open","display"},[]
for _k,_v in list(_ns.items()):
 if not isinstance(_k,str) or _k.startswith("_") or _k in _sk or isinstance(_v,_t.ModuleType): continue
 try: _ty=_u(type(_v).__name__)
 except Exception: _ty="object"
 try: _m=getattr(type(_v),"__module__",None); _mod=_u(_m) if isinstance(_m,str) and _m!="builtins" else None
 except Exception: _mod=None
 _sh,_cs,_sz=None,[],None
 try:
  if hasattr(_v,"shape") and isinstance(_v.shape,tuple): _sh=_u(f"({', '.join(str(x) for x in _v.shape)})")
  elif isinstance(_v,(list,tuple,dict,set,frozenset,bytes,bytearray)): _sh=str(len(_v))
 except Exception: pass
 try:
  if hasattr(_v,"schema") and hasattr(_v.schema,"items"): _cs=[[_u(c),_u(d)] for c,d in list(_v.schema.items())[:200]]
  elif hasattr(_v,"dtypes") and hasattr(_v,"columns"): _cs=[[_u(c),_u(d)] for c,d in zip(list(_v.columns)[:200],list(_v.dtypes)[:200])]
 except Exception: pass
 try:
  if hasattr(_v,"memory_usage") and callable(_v.memory_usage): _sz=int(_v.memory_usage(deep=False).sum())
  elif hasattr(_v,"estimated_size") and callable(_v.estimated_size): _sz=int(_v.estimated_size())
  elif isinstance(getattr(_v,"nbytes",None),int): _sz=int(_v.nbytes)
  else: _sz=int(_sy.getsizeof(_v))
 except Exception: _sz=None
 try: _pv=_u(" ".join(_rp.repr(_v).splitlines())[:120])
 except Exception: _pv=f"<{_ty}>"
 _e={"name":_u(_k),"type_name":_ty,"module":_mod,"shape":_sh,"preview":_pv,"columns":_cs}
 if isinstance(_sz,int) and not isinstance(_sz,bool) and 0<=_sz<(1<<64): _e["size_bytes"]=_sz
 try: _j.dumps(_e,allow_nan=False); _out.append(_e)
 except Exception: _out.append({"name":_u(_k),"type_name":_ty,"module":None,"shape":None,"preview":f"<{_ty}>","columns":[]})
 if len(_out)>=200: break
print("\n__TB_VARS__"+_j.dumps(_out,allow_nan=False),flush=True)""",
    with_ns=True,
)


def _disk_sql_helpers() -> str:
    if "__file__" not in globals():
        return ""
    base = Path(__file__).resolve().parent
    parts = [p.read_text(encoding="utf-8") for p in (base / "sql_core.py", base / "colab_sql.py") if p.is_file()]
    return "\n".join(parts)


# Disk-backed fallback for unit tests / direct CLI; Rust embeds COLAB_SQL_CORE via argv[4].
_REMOTE_SQL_HELPERS = _disk_sql_helpers()


def _reject_json_const(token: str) -> Any:
    raise ValueError(f"Non-finite JSON constant: {token}")


def _valid_var_entry(entry: Any) -> dict[str, Any] | None:
    if not isinstance(entry, dict):
        return None
    nm, ty, mod, sh = entry.get("name"), entry.get("type_name"), entry.get("module"), entry.get("shape")
    pv, sz, cs = entry.get("preview", ""), entry.get("size_bytes"), entry.get("columns", [])
    if not (isinstance(nm, str) and nm and isinstance(ty, str) and isinstance(pv, str)):
        return None
    if (mod is not None and not isinstance(mod, str)) or (sh is not None and not isinstance(sh, str)):
        return None
    if sz is not None and (isinstance(sz, bool) or not isinstance(sz, int) or sz < 0 or sz >= 1 << 64):
        return None
    cs = [] if cs is None else cs
    if not isinstance(cs, list) or any(not isinstance(c, list) or len(c) != 2 or not isinstance(c[0], str) or not isinstance(c[1], str) for c in cs):
        return None
    out = _clean_json({"name": nm, "type_name": ty, "module": mod, "shape": sh, "preview": pv, "columns": cs})
    if sz is not None:
        out["size_bytes"] = sz
    return out


def _jupyter_output_to_turbobook(msg_type: str, content: dict[str, Any], secrets_to_scrub: list[str]):
    if msg_type == "stream":
        name = content.get("name", "stdout")
        name = name if name in ("stdout", "stderr") else "stdout"
        return {"type": name, "name": name, "text": _clip(_scrub_text(str(content.get("text", "")), secrets_to_scrub))}
    if msg_type in ("execute_result", "display_data"):
        data, notes = {}, []
        for mime, val in (content.get("data") or {}).items():
            if isinstance(val, list) and all(isinstance(x, str) for x in val):
                val = "".join(val)
            if mime == "image/png":
                if not isinstance(val, str):
                    continue
                pl = val.replace("\r", "").replace("\n", "")
                pad = 2 if pl.endswith("==") else (1 if pl.endswith("=") else 0)
                dlen = (len(pl) // 4) * 3 - pad if len(pl) % 4 == 0 else (len(pl.rstrip("=")) * 3) // 4
                if len(pl.encode("ascii", errors="ignore")) > MAX_PNG_B64_BYTES or dlen > MAX_PNG_BYTES:
                    notes.append("[PNG omitted: exceeds 2 MiB limit]")
                    continue
                data[mime] = pl
                continue
            if mime in _JSON_MIMES:
                try:
                    pl = val if isinstance(val, str) else json.dumps(val, ensure_ascii=False, separators=(",", ":"), allow_nan=False)
                except (TypeError, ValueError):
                    continue
                sc = _scrub_text(pl, secrets_to_scrub)
                if len(sc.encode("utf-8", errors="replace")) > MAX_TEXT_BYTES:
                    notes.append(f"[{mime} omitted: exceeds size limit]")
                    continue
                data[mime] = sc
                continue
            data[mime] = _clip(_scrub_text(val if isinstance(val, str) else json.dumps(val, ensure_ascii=False, default=str), secrets_to_scrub))
        if notes:
            data["text/plain"] = _clip((data.get("text/plain", "") + "\n" + "\n".join(notes)).lstrip("\n"))
        res = {"type": msg_type, "text": data.get("text/plain"), "data": data}
        while len(json.dumps(res, separators=(",", ":")).encode("utf-8", errors="replace")) > MAX_FRAME_BYTES - 4096:
            if not (drop := [k for k in data if k != "text/plain"]):
                data["text/plain"] = res["text"] = _clip(data.get("text/plain", ""), MAX_EVALUE_BYTES)
                break
            big = max(drop, key=lambda k: len(data[k]))
            del data[big]
            data["text/plain"] = res["text"] = _clip((data.get("text/plain", "") + f"\n[{big} omitted: frame exceeds 8 MiB limit]").lstrip("\n"))
        return res
    if msg_type == "error":
        en = _clip(_scrub_text(str(content.get("ename", "Error")), secrets_to_scrub), 256)
        ev = _clip(_scrub_text(str(content.get("evalue", "")), secrets_to_scrub), MAX_EVALUE_BYTES)
        tb = [_clip(_scrub_text(str(ln), secrets_to_scrub), MAX_TB_LINE_BYTES) for ln in list(content.get("traceback") or [])[-MAX_TB_LINES:]]
        return {"type": "error", "ename": en, "evalue": ev, "text": f"{en}: {ev}" if ev else en, "traceback": tb}
    return None


class _ProxyConnection(NamedTuple):
    url: str
    token: str
    expire_ts: float | None


@dataclass(slots=True)
class _RpcSlot:
    done: threading.Event = field(default_factory=threading.Event)
    stdout: list[str] | None = None
    reply: dict[str, Any] | None = None
    idle: bool = False
    fin: bool = False
    stale: bool = False
    stream_size: int = 0
    truncated: bool = False


def _colab_connection(spec: Any) -> dict[str, str]:
    if spec is None:
        return {"type": "duckdb", "path": ":memory:", "id": ":memory:"}
    if type(spec) is not dict or spec.keys() - {"type", "path", "name"} or spec.get("type") not in ("duckdb", "sqlite"):
        raise ValueError(_SQL_ERROR)
    path, name = spec.get("path", ":memory:"), spec.get("name")
    if type(path) is not str or not path or (path != ":memory:" and re.search(r"[:?#@\x00]", path)) or (name is not None and type(name) is not str):
        raise ValueError(_SQL_ERROR)
    return {"type": spec["type"], "path": path, "id": hashlib.sha256(name.encode("utf-8")).hexdigest()[:24] if name else ":memory:"}


def _validate_kernel_ids(kernels: Any) -> set[str]:
    if not isinstance(kernels, list):
        raise RuntimeError("Invalid Colab kernel list")
    ids: set[str] = set()
    for item in kernels:
        if not isinstance(item, dict) or not isinstance(item.get("id"), str) or not item["id"]:
            raise RuntimeError("Invalid Colab kernel entry")
        ids.add(item["id"])
    return ids


def _format_completion_items(reply: dict[str, Any]) -> list[dict[str, str]]:
    meta = {e.get("text"): e.get("type", "") for e in (reply.get("metadata") or {}).get("_jupyter_types_experimental", []) if isinstance(e, dict)}
    return [{"label": lb, "kind": meta.get(lb, "variable"), "source": "runtime"} for lb in (reply.get("matches") or [])[:80] if isinstance(lb, str)]


def _parse_trailing_marker(stdout: str, prefix: str, *, strict_last: bool = False, reject_nonfinite: bool = True) -> Any:
    lines = [ln for ln in stdout.splitlines() if ln]
    pc = _reject_json_const if reject_nonfinite else None
    if strict_last:
        return json.loads(lines[-1][len(prefix) :], parse_constant=pc) if lines and lines[-1].startswith(prefix) else None
    for line in reversed(lines):
        if line.startswith(prefix):
            return json.loads(line[len(prefix) :], parse_constant=pc)
    return None


def _proxy_prop(field_name: str) -> property:
    return property(lambda s: getattr(s._proxy_conn(), field_name), lambda s, v: s._upd_conn(field_name, v))


class _ColabKernelBridge:
    """Bridges Turbobook's local Unix socket protocol to a remote Colab Jupyter kernel."""

    def __init__(self, connection, snapshot_codec="", *, exploration=False, chart_formatter="", sql_core=""):
        self.connection, self.events, self.session_id, self.ws = connection, queue.Queue(), uuid.uuid4().hex, None
        self.access_token = self.runtime_name = self.kernel_id = ""
        # Shared mutable box so proxy token refreshes propagate to exploration children automatically.
        self._conn_lock, self._conn_state, self.stop_event = threading.Lock(), [_ProxyConnection("", "", None)], threading.Event()
        self._lock, self._kernel_op_lock, self._cleanup_lock = threading.Lock(), threading.Lock(), threading.Lock()
        self._interrupt_cv, self._inflight_interrupts, self._pending_inspections = threading.Condition(self._lock), 0, 0
        self._drain_interrupt = self._interrupt_unconfirmed = self._active_sent = self._active_idle = self._active_saw_error = False
        self._active_run = self._active_msg_id = self._stdin_waiting_run = self._active_reply = self._last_rss = self.active_exploration = None
        self._pending_interrupts, self._active_done, self._active_outcome, self._pending_rpc, self._busy_ops = set(), threading.Event(), "succeeded", {}, set()
        self.snapshot_codec, self.chart_formatter, self.sql_core, self.exploration = snapshot_codec, chart_formatter, sql_core, exploration
        self.personal = self.branch = self._unconfirmed_exploration_creation = False
        self._kernel_creation_done, self._exploration_kernels, self.explorations = threading.Event(), set(), {}
        self.exploration_enabled = bool(snapshot_codec) and os.environ.get("TURBOBOOK_COLAB_EXPLORE") == "1"
        self._t0 = _now()

    def _proxy_conn(self) -> _ProxyConnection:
        with self._conn_lock:
            return self._conn_state[0]

    def _set_proxy_conn(self, url, token, expire_ts):
        with self._conn_lock:
            self._conn_state[0] = _ProxyConnection(url, token, expire_ts)

    def _upd_conn(self, field_name, value):
        with self._conn_lock:
            self._conn_state[0] = self._conn_state[0]._replace(**{field_name: value})

    proxy_url, proxy_token, proxy_expire_ts = _proxy_prop("url"), _proxy_prop("token"), _proxy_prop("expire_ts")

    def _emit(self, event):
        self.events.put(event)

    def _schema_err(self, rid, msg):
        self._emit({"event": "schema", "request_id": rid, "tables": [], "error": msg})

    def _kernel_req(self, method, suffix="", *, conn=None, **kw):
        c = self._proxy_conn() if conn is None else conn
        return _http_json(method, f"{c.url}/api/kernels{suffix}", headers=_proxy_headers(c.token), secrets_to_scrub=self._secrets(c.token), **kw)

    def _table_source(self) -> str:
        sep = "\nregister_table_formatter(shell)\n"
        return self.chart_formatter.split(sep, 1)[0] if self.chart_formatter and sep in self.chart_formatter else Path(__file__).with_name("tables.py").read_text(encoding="utf-8")

    def _sql_core_source(self) -> str:
        return self.sql_core or _REMOTE_SQL_HELPERS

    def _scrub(self, val, proxy_token=None) -> str:
        return _scrub_text(str(val), self._secrets(proxy_token))
    def _secrets(self, proxy_token=None) -> list[str]:
        return [s for s in (self.access_token, self._proxy_conn().token if proxy_token is None else proxy_token) if s]

    def _encode_event_frame(self, item):
        enc = lambda o: json.dumps(_clean_json(o), ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode("utf-8") + b"\n"
        try:
            if len(frame := enc(item)) <= MAX_FRAME_BYTES:
                return frame
            reason = f"Event exceeded the {MAX_FRAME_BYTES // (1024 * 1024)} MiB frame limit."
        except (TypeError, ValueError) as err:
            reason = f"Event serialization failed: {err}"
        ev = item.get("event")
        if ev == "stdin_request" and "run" in item:
            return enc({"event": ev, "run": item["run"], "prompt": _clip(str(item.get("prompt", "")), 256), "password": bool(item.get("password", False))})
        if ev == "output" and "run" in item:
            return enc({"event": ev, "run": item["run"], "output": {"type": "error", "text": _clip(self._scrub(reason), 1024)}})
        if ev == "variables" and "request_id" in item:
            return enc({"event": ev, "request_id": item["request_id"], "variables": []})
        logging.getLogger(__name__).warning("Dropped unserializable Colab event: %s", reason)
        return None

    def _writer_loop(self):
        try:
            while (item := self.events.get()) is not None:
                if (frame := self._encode_event_frame(item)) is not None:
                    self.connection.sendall(frame)
        except OSError:
            return

    def _refresh_runtime_connection(self):
        connection = api_get_runtime({"runtime_name": self.runtime_name, "token": self.access_token or None}, include_token=True)
        self.personal = connection["personal"]
        if "TURBOBOOK_COLAB_EXPLORE" not in os.environ:
            self.exploration_enabled = bool(self.snapshot_codec) and connection["personal"]
        conn = connection["runtime"].get("connectionInfo") or {}
        url, ptok = str(conn.get("url") or "").rstrip("/"), str(conn.get("token") or "")
        if not url or not ptok:
            raise RuntimeError("Colab runtime connectionInfo missing url or token")
        self._set_proxy_conn(url, ptok, _parse_iso_timestamp(conn.get("expireTime")))

    def _create_kernel(self):
        resp = self._kernel_req("POST", body={"name": "python3"}, timeout=KERNEL_CREATE_TIMEOUT)
        kid = resp.get("id") if isinstance(resp, dict) else None
        if not isinstance(kid, str) or not kid:
            raise _HttpRequestError("Colab Jupyter proxy did not return a kernel ID")
        self.kernel_id = kid

    def _open_kernel_and_ws(self, *, restart=False):
        if self.kernel_id and restart:
            try:
                self._kernel_req("POST", f"/{_quote(self.kernel_id)}/restart", timeout=20.0)
            except Exception:
                self.kernel_id = ""
        if not self.kernel_id:
            self._create_kernel()

        def _dial_ws():
            conn = self._proxy_conn()
            parsed = urllib.parse.urlsplit(conn.url)
            ws_scheme = "wss" if parsed.scheme == "https" else "ws"
            qs = urllib.parse.urlencode({"session_id": self.session_id, "colab-runtime-proxy-token": conn.token, "colab-client-agent": "turbobook"})
            return _WebSocketClient(f"{ws_scheme}://{parsed.netloc}{parsed.path.rstrip('/')}/api/kernels/{_quote(self.kernel_id)}/channels?{qs}", headers=_proxy_headers(conn.token), timeout=KERNEL_CHANNEL_TIMEOUT)

        try:
            self.ws = _dial_ws()
        except Exception as err:
            if (isinstance(err, TimeoutError) and _env_dl() is not None) or restart or self.exploration or self.branch:
                raise
            self._create_kernel()
            self.ws = _dial_ws()
        with self._lock:
            self._pending_rpc.clear()
            self._busy_ops.clear()

    def _send_jupyter(self, channel, msg_type, content, *, parent_header=None, msg_id=None, deadline=None):
        if deadline is not None and _now() >= deadline:
            raise TimeoutError("Kernel request expired.")
        if channel == "shell":
            with self._lock:
                if self._interrupt_unconfirmed:
                    raise self._tainted_error()
        mid = msg_id or uuid.uuid4().hex
        msg = {
            "channel": channel,
            "header": {"msg_id": mid, "username": "turbobook", "session": self.session_id, "msg_type": msg_type, "version": "5.3", "date": datetime.datetime.now(datetime.timezone.utc).isoformat()},
            "parent_header": parent_header or {},
            "metadata": {},
            "content": content,
        }
        assert self.ws is not None
        prev = getattr(_THREAD_LOCAL, "ws_dl", None)
        if deadline is not None:
            _THREAD_LOCAL.ws_dl = deadline
        try:
            self.ws.send_text(json.dumps(msg))
        finally:
            _THREAD_LOCAL.ws_dl = prev
        return mid

    def _ws_reader_loop(self):
        reason = None
        try:
            while not self.stop_event.is_set() and self.ws is not None:
                if (raw := self.ws.recv_text()) is None:
                    if not self.stop_event.is_set():
                        reason = "WebSocket closed by remote kernel"
                    break
                try:
                    msg = json.loads(raw)
                except json.JSONDecodeError:
                    continue
                self._dispatch_jupyter_msg(msg)
        except Exception as err:
            if not self.stop_event.is_set():
                reason = str(err)
        finally:
            if reason is not None and not self.stop_event.is_set():
                if self._active_run is not None:
                    self._active_outcome = "failed"
                if not self.exploration:
                    self._emit({"event": "startup_error", "message": self._scrub(f"Colab kernel disconnected: {reason}")})
            self._active_done.set()
            with self._lock:
                for slot in self._pending_rpc.values():
                    slot.done.set()
                self._pending_rpc.clear()
                self._busy_ops.clear()

    def _dispatch_jupyter_msg(self, msg):
        hdr, par, cnt = msg.get("header") or {}, msg.get("parent_header") or {}, msg.get("content") or {}
        mt, pid = hdr.get("msg_type", ""), par.get("msg_id", "")
        with self._lock:
            rpc, active_run = self._pending_rpc.get(pid), self._active_run if pid == self._active_msg_id else None
            if rpc is not None:
                if mt == "stream" and cnt.get("name", "stdout") == "stdout":
                    if not rpc.stale and rpc.stdout is not None:
                        text = str(cnt.get("text", ""))
                        rpc.stream_size += len(text.encode("utf-8", errors="replace"))
                        if rpc.stream_size <= MAX_TEXT_BYTES:
                            rpc.stdout.append(text)
                        else:
                            rpc.truncated = True
                elif mt == "complete_reply":
                    rpc.reply, rpc.fin = cnt, True
                    rpc.done.set()
                elif mt == "execute_reply":
                    rpc.reply = cnt
                elif mt == "status" and cnt.get("execution_state") == "idle":
                    rpc.idle = True
                if rpc.idle and rpc.reply is not None:
                    rpc.fin = True
                    rpc.done.set()
                if rpc.fin and rpc.stale:
                    self._pending_rpc.pop(pid, None)
                    self._busy_ops.discard(pid)
                return
        if active_run is None:
            return
        if mt == "input_request":
            with self._lock:
                self._stdin_waiting_run = active_run
            self._emit({"event": "stdin_request", "run": active_run, "prompt": _clip(self._scrub(cnt.get("prompt", "")), MAX_STDIN_PROMPT_BYTES), "password": bool(cnt.get("password", False))})
            return
        if mt in ("execute_reply", "status"):
            if mt == "execute_reply":
                self._active_reply = cnt
            elif cnt.get("execution_state") == "idle":
                self._active_idle = True
            if self._active_reply is None or not self._active_idle:
                return
            st = (reply := self._active_reply).get("status")
            if st == "ok":
                self._active_outcome = "succeeded"
            elif st in ("abort", "aborted") or reply.get("ename") == "KeyboardInterrupt":
                self._active_outcome = "interrupted"
            else:
                self._active_outcome = "failed"
                if not self._active_saw_error and reply.get("ename") and (me := _jupyter_output_to_turbobook("error", reply, self._secrets())) is not None:
                    self._emit({"event": "output", "run": active_run, "output": me})
            self._active_done.set()
            return
        if mt == "error":
            self._active_saw_error = True
            if cnt.get("ename") == "KeyboardInterrupt":
                self._active_outcome = "interrupted"
        if (mapped := _jupyter_output_to_turbobook(mt, cnt, self._secrets())) is not None:
            self._emit({"event": "output", "run": active_run, "output": mapped})

    def _refresh_loop(self):
        while not self.stop_event.wait(30.0):
            if self.runtime_name and (exp := self._proxy_conn().expire_ts) is not None and (exp - time.time()) <= PROXY_REFRESH_MARGIN_SECS:
                with contextlib.suppress(Exception):
                    self._refresh_runtime_connection()

    def _finish_rpc(self, mid, slot, sent):
        # Quarantine timed-out remote RPCs in _busy_ops until the kernel signals idle+reply.
        with self._lock:
            if sent and mid in self._pending_rpc and not slot.fin:
                slot.stale = True
                if slot.stdout is not None:
                    slot.stdout.clear()
                self._busy_ops.add(mid)
            else:
                self._pending_rpc.pop(mid, None)

    def _silent_exec(self, code, timeout=10.0, *, checked=False, deadline=None):
        slot, mid, sent = _RpcSlot(stdout=[]), uuid.uuid4().hex, False
        with self._lock:
            self._pending_rpc[mid] = slot
        try:
            self._send_jupyter("shell", "execute_request", {"code": code, "silent": not checked, "store_history": False, "user_expressions": {}, "allow_stdin": False, "stop_on_error": True}, msg_id=mid, deadline=deadline)
            sent = True
            w = timeout if deadline is None else min(timeout, max(0.0, deadline - _now()))
            ok = slot.done.wait(timeout=w) if (deadline is None or w > 0) else slot.done.is_set()
            with self._lock:
                idle, reply, trunc, out = slot.idle, slot.reply, slot.truncated, "".join(slot.stdout or ())
            if checked and not ok:
                raise TimeoutError("Colab runtime operation timed out.")
            if checked and (not idle or reply is None or reply.get("status") != "ok"):
                raise RuntimeError("Colab could not complete the runtime operation.")
            if checked and trunc:
                raise RuntimeError("Colab runtime response exceeded the 1 MiB output limit.")
            return out
        finally:
            self._finish_rpc(mid, slot, sent)

    def _chart_setup(self) -> str:
        return f"if 'get_ipython' in globals(): exec({(self.chart_formatter + chr(10) + 'register_chart_formatter(shell)')!r}, {{'shell': get_ipython()}})" if self.chart_formatter else ""

    def connect(self, cfg):
        _env_dl()
        self.access_token, self.runtime_name, self.kernel_id, restart = str(cfg.get("access_token") or ""), str(cfg.get("runtime_name") or ""), str(cfg.get("kernel_id") or ""), bool(cfg.get("restart", False))
        self._set_proxy_conn(str(cfg.get("proxy_url") or "").rstrip("/"), str(cfg.get("proxy_token") or ""), _parse_iso_timestamp(cfg.get("expire_time")))
        if not (conn := self._proxy_conn()).url or not conn.token:
            if not self.runtime_name:
                raise RuntimeError("Colab connect requires runtime_name or proxy_url/proxy_token")
            self._refresh_runtime_connection()
        if cfg.get("branch") is True:
            if not self.personal:
                raise RuntimeError("Branches require an attached personal Colab runtime.")
            self.kernel_id, self.branch = "", True
        self._open_kernel_and_ws(restart=restart)
        _spawn_daemon(self._ws_reader_loop)
        _spawn_daemon(self._refresh_loop)
        try:
            info = {}
            try:
                for line in self._silent_exec(_REMOTE_INFO_CODE + "\n" + self._chart_setup(), timeout=_remaining_timeout(8.0)).splitlines():
                    if line.startswith("__TB_INFO__"):
                        info = json.loads(line[11:])
                        break
            except TimeoutError:
                if _env_dl() is not None:
                    raise
            except Exception:
                pass
            self._last_rss, self._t0 = info.get("rss_bytes"), _now()
            self._emit({"event": "ready", "version": 2, "pid": info.get("pid"), "python_version": info.get("python_version"), "rss_bytes": self._last_rss, "kernel_id": self.kernel_id})
        finally:
            os.environ.pop("TB_DEADLINE_EPOCH_MS", None)
            _env_dl()

    def _consume_pending_interrupt(self, run) -> bool:
        with self._lock:
            if run in self._pending_interrupts:
                self._pending_interrupts.discard(run)
                return True
            return False

    def _taint(self):
        with self._lock:
            self._interrupt_unconfirmed = True

    def _dec_inflight_interrupt(self):
        with self._lock:
            self._inflight_interrupts = max(0, self._inflight_interrupts - 1)
            self._interrupt_cv.notify_all()

    def _await_and_drain_interrupts(self, wait_deadline=None):
        deadline = _now() + INTERRUPT_DRAIN_TIMEOUT
        with self._lock:
            while self._inflight_interrupts > 0 and not self.stop_event.is_set():
                if (rem := deadline - _now()) <= 0:
                    self._interrupt_unconfirmed = True
                    break
                if wait_deadline is not None:
                    if (wrem := wait_deadline - _now()) <= 0:
                        raise TimeoutError("Kernel inspection timed out waiting for interrupt.")
                    rem = min(rem, wrem)
                self._interrupt_cv.wait(timeout=rem)
            if self._inflight_interrupts > 0:
                self._interrupt_unconfirmed = True
            if self._drain_interrupt and not self._interrupt_unconfirmed:
                if wait_deadline is not None and _now() >= wait_deadline:
                    raise TimeoutError(INSPECTION_TIMEOUT_ERROR)
                need_drain, self._drain_interrupt = True, False
                self._inflight_interrupts += 1
            else:
                need_drain = False
        if need_drain:
            full_end = _now() + min(3.0, INTERRUPT_DRAIN_TIMEOUT)
            probe_dl = full_end if wait_deadline is None else min(full_end, wait_deadline)
            try:
                if not self.stop_event.is_set():
                    if self.ws is None:
                        self._taint()
                    else:
                        self._silent_exec("pass", timeout=max(0.0, probe_dl - _now()), checked=True, deadline=probe_dl)
            except TimeoutError:
                # Preserve drain flag rather than permanently tainting if a shorter inspection deadline expired early.
                if wait_deadline is not None and probe_dl < full_end and _now() < full_end:
                    with self._lock:
                        self._drain_interrupt = True
                    raise
                self._taint()
            except Exception:
                self._taint()
            finally:
                self._dec_inflight_interrupt()

    def _tainted_error(self) -> RuntimeError:
        return RuntimeError("Exploration kernel has an unconfirmed interrupt and cannot be reused." if self.exploration else "Colab kernel has an unconfirmed interrupt; restart or reconnect the kernel before running more cells.")

    def _check_kernel_usable(self, wait_deadline=None):
        if self.stop_event.is_set():
            raise RuntimeError("The Colab connection closed.")
        self._await_and_drain_interrupts(wait_deadline=wait_deadline)
        with self._lock:
            if self._interrupt_unconfirmed:
                raise self._tainted_error()

    def _send_tracked_interrupt(self):
        with self._lock:
            self._inflight_interrupts += 1
            self._drain_interrupt = True
        try:
            self._handle_interrupt()
        finally:
            self._dec_inflight_interrupt()

    def _emit_run_error(self, run, err_or_text, *, with_ename=False):
        out = {"type": "error", "ename": type(err_or_text).__name__, "evalue": self._scrub(err_or_text), "text": self._scrub(f"{type(err_or_text).__name__}: {err_or_text}"), "traceback": []} if with_ename else {"type": "error", "text": self._scrub(err_or_text)}
        self._emit({"event": "output", "run": run, "output": out})

    def _handle_execute(self, run, source):
        with self._kernel_op_lock:
            self._active_done.clear()
            msg_id = uuid.uuid4().hex
            self._active_reply, self._active_idle, self._active_outcome, self._active_saw_error = None, False, "succeeded", False
            try:
                self._check_kernel_usable()
                with self._lock:
                    if run in self._pending_interrupts:
                        self._pending_interrupts.discard(run)
                        self._active_outcome = "interrupted"
                        return
                    if self._interrupt_unconfirmed:
                        raise self._tainted_error()
                    self._active_run, self._active_msg_id, self._active_sent, self._stdin_waiting_run = run, msg_id, False, None
                self._send_jupyter("shell", "execute_request", {"code": source, "silent": False, "store_history": not self.exploration, "user_expressions": {}, "allow_stdin": not self.exploration, "stop_on_error": True}, msg_id=msg_id)
                should_int = False
                with self._lock:
                    self._active_sent = True
                    if run in self._pending_interrupts:
                        self._pending_interrupts.discard(run)
                        should_int = True
                if should_int:
                    self._send_tracked_interrupt()
                if not self._active_done.wait(EXPERIMENT_TIMEOUT if self.exploration else None):
                    self._send_tracked_interrupt()
                    raise TimeoutError("The Colab experiment timed out.")
            except Exception as err:
                self._active_outcome = "failed"
                self._emit_run_error(run, err, with_ename=True)
            finally:
                with self._lock:
                    self._active_run = self._active_msg_id = self._stdin_waiting_run = None
                    self._active_sent = False
                    self._pending_interrupts.discard(run)
                self._emit({"event": "finished", "run": run, "outcome": self._active_outcome, "rss_bytes": None if self.exploration else self._last_rss})

    def _explore_eval(self, body, *, timeout=10.0):
        with self._kernel_op_lock:
            self._check_kernel_usable()
            stdout = self._silent_exec(_remote_isolated(body, True, "notebook_ns"), timeout=timeout, checked=True)
        if (parsed := _parse_trailing_marker(stdout, "__TB_EXPLORE__", reject_nonfinite=False)) is not None:
            return parsed
        raise RuntimeError("The Colab runtime did not return its exploration result.")

    def _new_exploration(self):
        if self._unconfirmed_exploration_creation:
            raise RuntimeError("Colab did not confirm the previous Explore kernel. Check the runtime before reconnecting and starting another.")
        self._release_stopped_explorations()
        ch = _ColabKernelBridge(self.connection, self.snapshot_codec, exploration=True, chart_formatter=self.chart_formatter, sql_core=self.sql_core)
        ch.events, ch.access_token, ch._conn_lock, ch._conn_state = self.events, self.access_token, self._conn_lock, self._conn_state
        with self._lock:
            if self.stop_event.is_set():
                raise RuntimeError("The Colab connection closed.")
            if len(self._exploration_kernels) >= MAX_EXPLORATIONS:
                raise ValueError("Close an exploration before starting another.")
            self._exploration_kernels.add(ch)
        try:
            try:
                ch._create_kernel()
                if ch.kernel_id == self.kernel_id:
                    ch.kernel_id = ""
                    raise RuntimeError("Colab did not create a separate Explore kernel.")
            except _HttpRequestError as err:
                if err.status is None or err.status >= 500 or err.status == 408:
                    self._unconfirmed_exploration_creation = True
                    raise RuntimeError(f"Colab did not confirm Explore kernel startup: {err}") from None
                raise RuntimeError(f"Colab rejected the Explore kernel request: {err}") from None
            finally:
                ch._kernel_creation_done.set()
            if self.stop_event.is_set():
                raise RuntimeError("The Colab connection closed.")
            try:
                ch._open_kernel_and_ws()
            except (OSError, RuntimeError, ValueError) as err:
                raise RuntimeError(f"Colab could not connect to the Explore kernel: {_scrub_text(str(err), ch._secrets())}") from None
            if self.stop_event.is_set():
                raise RuntimeError("The Colab connection closed.")
            _spawn_daemon(ch._ws_reader_loop)
            if setup := ch._chart_setup():
                ch._silent_exec(setup, timeout=5.0)
        except Exception:
            self._cleanup_exploration(ch)
            raise
        return ch

    def _delete_exploration_kernel(self, kid):
        c = self._proxy_conn()
        try:
            self._kernel_req("DELETE", f"/{_quote(kid)}", conn=c, timeout=KERNEL_CHECK_TIMEOUT if self.stop_event.is_set() else KERNEL_DELETE_TIMEOUT)
        except RuntimeError as delete_err:
            kernels = self._kernel_req("GET", conn=c, timeout=KERNEL_CHECK_TIMEOUT)
            try:
                ids = _validate_kernel_ids(kernels)
            except RuntimeError:
                raise delete_err from None
            if kid in ids or (not self.branch and self.kernel_id not in ids):
                raise

    def _remove_exploration(self, ch):
        ch.stop_event.set()
        with ch._lock:
            ch._interrupt_cv.notify_all()
        ch._kernel_creation_done.wait()
        with ch._cleanup_lock:
            try:
                with self._lock:
                    tracked = ch in self._exploration_kernels
                if not tracked:
                    return
                if ch.kernel_id:
                    self._delete_exploration_kernel(ch.kernel_id)
                with self._lock:
                    self._exploration_kernels.remove(ch)
            finally:
                if ch.ws is not None:
                    ch.ws.close()

    def _cleanup_exploration(self, ch):
        try:
            self._remove_exploration(ch)
        except (OSError, RuntimeError, ValueError) as err:
            logging.getLogger(__name__).warning("Could not delete a Colab exploration kernel: %s", _scrub_text(str(err), [*self._secrets(), *ch._secrets()]))

    def _release_stopped_explorations(self):
        with self._lock:
            stopped = {c for c in self._exploration_kernels if c.stop_event.is_set()}
        if not stopped:
            return
        try:
            with ThreadPoolExecutor(max_workers=len(stopped)) as pool:
                for fut in [pool.submit(self._remove_exploration, c) for c in stopped]:
                    fut.result()
        except (OSError, RuntimeError, ValueError) as err:
            raise RuntimeError(f"Colab could not release the previous Explore kernel: {err}") from None
        finally:
            with self._lock:
                released = stopped.difference(self._exploration_kernels)
            self.explorations = {k: c for k, c in self.explorations.items() if c not in released}

    def _codec_eval(self, snippet, *, timeout=10.0):
        return self._explore_eval(f"{self.snapshot_codec}\n{snippet}", timeout=timeout)

    def _import_exploration(self, ch, names):
        p = f"/tmp/.turbobook-input-{uuid.uuid4().hex}"
        try:
            sel = self._codec_eval(
                f'import os\nselected, skipped = make_snapshot(notebook_ns, {names!r})\n'
                f'fd = os.open({p!r}, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)\n'
                f'with os.fdopen(fd, "wb") as out:\n    out.write(_json_bytes(selected))\n'
                f'print("__TB_EXPLORE__" + json.dumps({{"skipped": skipped}}))'
            )
            rec = ch._codec_eval(
                f'import os\nwith open({p!r}, "rb") as snap:\n    values = json.loads(snap.read(MAX_SNAPSHOT_BYTES + 1))\n'
                f'os.unlink({p!r})\nprint("__TB_EXPLORE__" + json.dumps(install_snapshot(notebook_ns, values)))'
            )
        except (OSError, RuntimeError, ValueError):
            with contextlib.suppress(OSError, RuntimeError, ValueError):
                self._explore_eval(f'from pathlib import Path\nPath({p!r}).unlink(missing_ok=True)\nprint("__TB_EXPLORE__{{}}")')
            raise
        rec["skipped"].extend(sel["skipped"])
        return rec

    def _ensure_clean_exploration(self, eid):
        if (ch := self.explorations.get(eid)) is None:
            raise ValueError("This exploration is not open.")
        with ch._kernel_op_lock:
            ch._await_and_drain_interrupts()
            with ch._lock:
                tainted = ch._interrupt_unconfirmed
        if tainted:
            self.explorations.pop(eid, None)
            self._remove_exploration(ch)
            ch = self._new_exploration()
            self.explorations[eid] = ch
        return ch

    def _exploration_action(self, action):
        if not self.snapshot_codec:
            raise RuntimeError("This worker does not support runtime inspection.")
        op = action.get("op")
        if op == "inspect_runtime":
            return self._codec_eval('print("__TB_EXPLORE__" + json.dumps(inspect_runtime(notebook_ns)))')
        if op == "inspect_variable":
            if type(nm := action["name"]) is not str or not 0 < len(nm) <= 128:
                raise ValueError("Specify a valid variable name.")
            return self._codec_eval(f'print("__TB_EXPLORE__" + json.dumps(inspect_variable(notebook_ns, {nm!r})))')
        if not self.exploration_enabled:
            raise RuntimeError("Colab Explore is disabled pending verification on your runtime.")
        if type(eid := action["id"]) is not str or not 0 < len(eid) <= 128:
            raise ValueError("An exploration ID must contain 1 to 128 characters.")
        if op == "create_exploration":
            if action.get("sandbox", False):
                raise ValueError("Colab Explore shares the attached runtime's files and network.")
            if eid in self.explorations:
                raise ValueError("This exploration already exists.")
            self.explorations[eid] = self._new_exploration()
            return {"id": eid, "isolation": "colab_kernel"}
        if op == "close_exploration":
            if (ch := self.explorations.get(eid)) is not None:
                self._remove_exploration(ch)
                del self.explorations[eid]
            return {"id": eid}
        if op == "import_variables":
            ch, nms = self._ensure_clean_exploration(eid), action["names"]
            if type(nms) is not list or not 0 < len(nms) <= 32 or any(type(n) is not str or len(n) > 128 for n in nms):
                raise ValueError("Select 1 to 32 variable names.")
            return {"id": eid, **self._import_exploration(ch, nms)}
        raise ValueError("Unknown exploration operation.")

    def _handle_exploration(self, rid, action):
        ev = {"event": "exploration", "request_id": rid, "result": None}
        try:
            ev["result"] = self._exploration_action(action)
        except (OSError, ValueError, RuntimeError) as err:
            ev["error"] = self._scrub(err)[:1024]
        except (KeyError, TypeError):
            ev["error"] = "Invalid exploration request."
        self._emit(ev)

    def _handle_experiment(self, run, eid, src, nms):
        ch, intr = None, lambda: self._emit({"event": "finished", "run": run, "outcome": "interrupted"})
        try:
            if not self.exploration_enabled:
                raise RuntimeError("Colab Explore is disabled pending verification on your runtime.")
            if self._consume_pending_interrupt(run):
                intr()
                return
            ch = self._new_exploration() if eid == "" else self._ensure_clean_exploration(eid)
            if self._consume_pending_interrupt(run):
                intr()
                return
            if nms:
                if eid:
                    raise ValueError("Import variables before running a named exploration.")
                if self._import_exploration(ch, nms)["skipped"]:
                    raise ValueError("Cannot import all selected variables.")
            with self._lock:
                if run in self._pending_interrupts:
                    self._pending_interrupts.discard(run)
                    intr()
                    return
                self.active_exploration = (run, ch)
            ch._handle_execute(run, src)
        except (OSError, ValueError, RuntimeError) as err:
            self._emit_run_error(run, err)
            self._emit({"event": "finished", "run": run, "outcome": "failed"})
        finally:
            with self._lock:
                self.active_exploration = None
                self._pending_interrupts.discard(run)
            if not eid and ch is not None:
                self._cleanup_exploration(ch)

    def _prepare_interrupt(self, run):
        with self._lock:
            self._pending_interrupts.add(run)
            if (active := self.active_exploration) is not None and run == active[0]:
                child = active[1]
                with child._lock:
                    child._pending_interrupts.add(run)
                    if child._active_run == run and child._active_sent:
                        child._pending_interrupts.discard(run)
                        child._inflight_interrupts += 1
                        return child
            elif run == self._active_run and self._active_sent:
                self._pending_interrupts.discard(run)
                self._inflight_interrupts += 1
                return self
        return None

    def _finish_scheduled_interrupt(self, expected_run):
        try:
            with self._lock:
                if self._active_run != expected_run:
                    return
                self._drain_interrupt = True
            self._handle_interrupt()
        finally:
            self._dec_inflight_interrupt()

    def _interrupt_run(self, run):
        if (target := self._prepare_interrupt(run)) is not None:
            target._finish_scheduled_interrupt(run)

    def _handle_interrupt(self):
        if not (c := self._proxy_conn()).url or not self.kernel_id:
            return
        try:
            self._kernel_req("POST", f"/{_quote(self.kernel_id)}/interrupt", conn=c, timeout=INTERRUPT_TIMEOUT)
        except Exception:
            self._taint()

    def _handle_stdin_reply(self, text, run=None):
        if self.ws is None:
            return
        with self._lock:
            expected = self._stdin_waiting_run or self._active_run
            if run and expected is not None and run != expected:
                return
            self._stdin_waiting_run = None
        with contextlib.suppress(Exception):
            self._send_jupyter("stdin", "input_reply", {"value": "" if text is None else text})

    def _try_reserve_inspection(self) -> bool:
        with self._lock:
            if self._busy_ops or self._pending_inspections >= MAX_PENDING_INSPECTIONS:
                return False
            self._pending_inspections += 1
            return True

    def _release_inspection(self):
        with self._lock:
            self._pending_inspections = max(0, self._pending_inspections - 1)

    @contextlib.contextmanager
    def _inspection_slot(self, dl, reserved):
        if not reserved and not self._try_reserve_inspection():
            raise TimeoutError("Too many pending kernel inspections.")
        acq = False

        def _chk():
            with self._lock:
                if self._busy_ops:
                    raise TimeoutError("Colab kernel is busy; remote operation pending.")

        try:
            _chk()
            if (rem := dl - _now()) <= 0 or not self._kernel_op_lock.acquire(timeout=rem):
                raise TimeoutError(INSPECTION_TIMEOUT_ERROR)
            acq = True
            if dl - _now() <= 0:
                raise TimeoutError(INSPECTION_TIMEOUT_ERROR)
            _chk()
            self._check_kernel_usable(wait_deadline=dl)
            _chk()
            if (rem := dl - _now()) <= 0:
                raise TimeoutError(INSPECTION_TIMEOUT_ERROR)
            yield rem
        finally:
            if acq:
                self._kernel_op_lock.release()
            self._release_inspection()

    def _handle_inspect_vars(self, request_id, deadline=None, _reserved=False):
        dl, variables = (_now() + INSPECT_VARS_TIMEOUT) if deadline is None else deadline, []
        with contextlib.suppress(Exception), self._inspection_slot(dl, _reserved) as rem:
            out = self._silent_exec(_REMOTE_VARS_CODE, timeout=min(6.0, rem), checked=True, deadline=dl)
            # Strictly accept ONLY a trailing __TB_VARS__ marker so noisy reprs cannot spoof variables.
            if isinstance(parsed := _parse_trailing_marker(out, "__TB_VARS__", strict_last=True), list):
                variables = [v for e in parsed if (v := _valid_var_entry(e)) is not None]
        self._emit({"event": "variables", "request_id": request_id, "variables": variables})

    def _handle_complete(self, request_id, code, line, col, deadline=None, _reserved=False):
        dl = (_now() + COMPLETE_TIMEOUT) if deadline is None else deadline
        lines = code.splitlines(keepends=True)
        cursor_pos = min(sum(len(lines[i]) for i in range(min(line, len(lines)))) + col, len(code))
        slot, mid, items, reply = _RpcSlot(), uuid.uuid4().hex, [], {}
        try:
            with self._inspection_slot(dl, _reserved):
                sent = False
                with self._lock:
                    self._pending_rpc[mid] = slot
                try:
                    self._send_jupyter("shell", "complete_request", {"code": code, "cursor_pos": cursor_pos}, msg_id=mid, deadline=dl)
                    sent = True
                    w = min(3.0, dl - _now())
                    if slot.done.wait(timeout=w) if w > 0 else slot.done.is_set():
                        with self._lock:
                            reply = slot.reply or {}
                finally:
                    self._finish_rpc(mid, slot, sent)
            items = _format_completion_items(reply)
        except Exception:
            items = []
        self._emit({"event": "completions", "request_id": request_id, "items": items})

    def _handle_checkpoint(self, request):
        if not self.personal or not self.snapshot_codec:
            self.events.put({"event": "checkpoint", "request_id": request["request_id"], "result": None, "error": "Checkpoints require an attached personal Colab runtime."})
            return
        codec = {"__name__": "_turbobook_checkpoints"}
        exec(compile(self.snapshot_codec, "<checkpoints>", "exec"), codec)

        def rpc(message):
            return self._codec_eval(
                f'request = {message!r}\nreply = checkpoint_event(request, lambda: checkpoint_command(notebook_ns, request, "colab"))\n'
                'sys.stdout.write("__TB_EXPLORE__" + json.dumps(reply) + "\\n")',
                timeout=EXPERIMENT_TIMEOUT,
            )

        self.events.put(codec["checkpoint_event"](request, lambda: codec["relay_checkpoint"](request, rpc, sandbox=False)))

    def _handle_execute_sql(self, run, sql, connection, into):
        try:
            spec = _colab_connection(connection)
        except ValueError:
            self._emit_run_error(run, _SQL_ERROR)
            self._emit({"event": "finished", "run": run, "outcome": "failed"})
            return
        payload = json.dumps({"sql": sql, "connection": spec, "into": into})
        body = "\n".join((self._table_source(), self._sql_core_source(), "_run_remote_sql(_req_json, notebook_ns)"))
        self._handle_execute(run, _remote_isolated(body, True, "notebook_ns", f",'_req_json':{payload!r}"))

    def _handle_introspect_schema(self, request_id, connection, deadline=None, _reserved=False):
        dl = (_now() + SCHEMA_TIMEOUT) if deadline is None else deadline
        try:
            spec = _colab_connection(connection)
        except Exception as err:
            if _reserved:
                self._release_inspection()
            self._schema_err(request_id, _clip(self._scrub(err), 1024))
            return
        payload = json.dumps(spec)
        body = "\n".join((self._sql_core_source(), "_introspect_remote_sql(_spec_json, notebook_ns)"))
        try:
            with self._inspection_slot(dl, _reserved) as rem:
                out = self._silent_exec(_remote_isolated(body, True, "notebook_ns", f",'_spec_json':{payload!r}"), timeout=min(6.0, rem), checked=True, deadline=dl)
            tables = _parse_trailing_marker(out, "__TB_SCHEMA__")
            if tables is None:
                raise RuntimeError("Colab schema response was incomplete or missing its result marker.")
            if not isinstance(tables, list):
                raise RuntimeError("Colab returned an invalid schema response.")
            self._emit({"event": "schema", "request_id": request_id, "tables": tables})
        except Exception as err:
            self._schema_err(request_id, _clip(self._scrub(err), 1024))

    def _dispatch_inspection_cmd(self, kind, cmd):
        rid = str(cmd["request_id"])
        default_s = INSPECT_VARS_TIMEOUT if kind == "inspect_vars" else (COMPLETE_TIMEOUT if kind == "complete" else SCHEMA_TIMEOUT)
        dl = _inspection_deadline(cmd, default_s, self._t0)
        if dl <= _now():
            self._emit(_expired_inspection_event(kind, rid))
            return
        if not self._try_reserve_inspection():
            self._emit(
                {"event": "schema", "request_id": rid, "tables": [], "error": "Colab kernel is busy; schema inspection skipped."}
                if kind == "introspect_schema"
                else _expired_inspection_event(kind, rid)
            )
            return
        if kind == "inspect_vars":
            _spawn_daemon(self._handle_inspect_vars, rid, dl, True)
        elif kind == "complete":
            _spawn_daemon(self._handle_complete, rid, str(cmd.get("code", "")), int(cmd.get("line", 0)), int(cmd.get("col", 0)), dl, True)
        else:
            _spawn_daemon(self._handle_introspect_schema, rid, cmd.get("connection"), dl, True)

    def serve(self):
        wr, eq, rd = threading.Thread(target=self._writer_loop, daemon=True), queue.Queue(), self.connection.makefile("rb")
        wr.start()
        try:
            if not (fl := rd.readline()):
                return
            fm = json.loads(fl.decode("utf-8"))
            if fm.get("command") != "connect":
                self._emit({"event": "startup_error", "message": "Expected initial connect command for Colab worker"})
                return
            try:
                self.connect(fm)
            except Exception as err:
                self._emit({"event": "startup_error", "message": self._scrub(err)})
                return

            def _exec_loop():
                while (cmd := eq.get()) is not None and not self.stop_event.is_set():
                    k = cmd.get("command")
                    if k == "execute":
                        self._handle_execute(str(cmd["run"]), str(cmd.get("source", "")))
                    elif k == "execute_sql":
                        self._handle_execute_sql(str(cmd["run"]), str(cmd.get("sql", "")), cmd.get("connection"), cmd.get("into"))
                    elif isinstance(k, str) and k.startswith("checkpoint_"):
                        self._handle_checkpoint(cmd)
                    elif k == "exploration_request":
                        self._handle_exploration(cmd["request_id"], cmd["action"])
                    elif k == "execute_experiment":
                        self._handle_experiment(cmd["run"], cmd["exploration"], cmd["source"], cmd["names"])

            _spawn_daemon(_exec_loop)
            queued = {"execute", "execute_sql", "exploration_request", "execute_experiment", "checkpoint_capture", "checkpoint_restore", "checkpoint_delete", "checkpoint_download"}
            while ln := rd.readline():
                cmd = json.loads(ln.decode("utf-8"))
                k = cmd.get("command")
                if k in queued:
                    eq.put(cmd)
                elif k == "interrupt":
                    if (t := self._prepare_interrupt(cmd["run"])) is not None:
                        _spawn_daemon(t._finish_scheduled_interrupt, cmd["run"])
                elif k == "stdin_reply":
                    self._handle_stdin_reply(cmd.get("text"), cmd.get("run"))
                elif k in ("inspect_vars", "complete", "introspect_schema"):
                    self._dispatch_inspection_cmd(k, cmd)
        finally:
            rd.close()
            self.stop_event.set()
            with self._lock:
                self._interrupt_cv.notify_all()
            eq.put(None)
            with self._lock:
                chs = tuple(self._exploration_kernels)
            in_fl = KERNEL_CREATE_TIMEOUT if any(not c._kernel_creation_done.is_set() for c in chs) else KERNEL_DELETE_TIMEOUT + KERNEL_CHECK_TIMEOUT
            dl = _now() + in_fl + 2 * KERNEL_CHECK_TIMEOUT + 0.5
            cls = [threading.Thread(target=self._cleanup_exploration, args=(c,), daemon=True) for c in chs]
            for cl in cls:
                cl.start()
            for cl in cls:
                cl.join(timeout=max(0.0, dl - _now()))
            if any(cl.is_alive() for cl in cls):
                logging.getLogger(__name__).warning("Colab exploration kernel cleanup timed out.")
            if self.ws is not None:
                self.ws.close()
            if self.branch and self.kernel_id:
                try:
                    self._delete_exploration_kernel(self.kernel_id)
                except (RuntimeError, OSError, ValueError):
                    logging.getLogger(__name__).warning("Colab branch kernel cleanup failed.")
            self.events.put(None)
            wr.join(timeout=min(2.0, max(0.0, dl - _now())))


def run_bridge_main() -> None:
    if len(sys.argv) < 2:
        raise SystemExit("Usage: colab_bridge.py <socket_fd> [snapshot_codec] [chart_formatter] [sql_core]")
    with socket.socket(fileno=int(sys.argv[1])) as conn:
        _ColabKernelBridge(
            conn,
            sys.argv[2] if len(sys.argv) >= 3 else "",
            chart_formatter=sys.argv[3] if len(sys.argv) >= 4 else "",
            sql_core=sys.argv[4] if len(sys.argv) >= 5 else "",
        ).serve()
    raise SystemExit(0)


main = run_bridge_main

if __name__ == "__main__" and not globals().get("_TB_FACADE_LOAD"):
    run_bridge_main()
