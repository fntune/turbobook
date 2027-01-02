"""Shared Google Colab HTTP, deadline watchdog, keyring, and OAuth primitives.

Embedded ahead of ``colab_api.py`` (for ``--api`` calls) and ``colab_bridge.py``
(for live kernel sessions) in clean 4-space PEP-8 well under Linux's 128 KiB argv cap.
"""

import contextlib, datetime, http.client, importlib.util, json, os, re, secrets, shutil, socket, subprocess, sys, threading, time
import urllib.error, urllib.parse, urllib.request
from pathlib import Path
from typing import Any

if sys.flags.isolated and importlib.util.find_spec("colab_cli") is not None:
    import keyring
    from colab_cli import client as google_colab
    from colab_cli.commands import session as colab_session
    from google.auth.exceptions import GoogleAuthError
    from google.auth.transport.requests import AuthorizedSession, Request as GoogleRequest
    from google.oauth2.credentials import Credentials
    from keyring.errors import NoKeyringError
else:
    google_colab = None

COLAB_SCOPE = "https://www.googleapis.com/auth/colaboratory"
DEFAULT_COLAB_API_BASE = "https://colaboratory.googleapis.com"
DEFAULT_DRIVE_API_BASE = "https://www.googleapis.com"
DEFAULT_OAUTH_TOKEN_URL = "https://oauth2.googleapis.com/token"
KEYRING_COLAB_CLI_SERVICE, KEYRING_COLAB_CLI_USER = "google-colab-cli", "oauth_token"
COLAB_CLI_SOURCE = "google-colab-cli (keyring)"
KEYRING_TB_SERVICE, KEYRING_TB_USER = "turbobook-google-oauth", "oauth_token"
MAX_TEXT_BYTES = 1024 * 1024

_URL_CRED_RE = re.compile(r"([A-Za-z][A-Za-z0-9+.-]*://[^/\s:@?#]+:)[^/\s@?#]+(@)")
_BEARER_RE = re.compile(r"(Bearer\s+)[A-Za-z0-9._\-+/=]+", re.IGNORECASE)
_QUERY_TOKEN_RE = re.compile(r"((?:colab-runtime-proxy-token|access_token|token)=)[^&\s\"']+", re.IGNORECASE)
_HEX_RE = re.compile(rb"^[0-9a-fA-F]+$")
_KEYRING_LABEL_RE = re.compile(r"^[A-Za-z0-9._-]+$")
_RT_RE = re.compile(r"runtimes/[A-Za-z0-9._~:-]+")
_TRUNC_MARKER = "\n… [truncated]"
_TRUNC_MARKER_BYTES = len(_TRUNC_MARKER.encode("utf-8"))
_DEADLINE_MSG = "Colab operation timed out before deadline."

_THREAD_LOCAL = threading.local()
_KEYRING_CLI = (KEYRING_COLAB_CLI_SERVICE, KEYRING_COLAB_CLI_USER)
_KEYRING_TB = (KEYRING_TB_SERVICE, KEYRING_TB_USER)
_DL_LOCK = threading.Lock()
_DL_CACHE: tuple[str | None, float | None] = (None, None)


def _colab_api_base() -> str:
    return os.environ.get("TURBOBOOK_COLAB_API_BASE", DEFAULT_COLAB_API_BASE).rstrip("/")

def _oauth_token_url() -> str:
    return os.environ.get("TURBOBOOK_OAUTH_TOKEN_URL", DEFAULT_OAUTH_TOKEN_URL)

def _scrub_text(text: str, extra_secrets: list[str] | None = None) -> str:
    cleaned = _QUERY_TOKEN_RE.sub(r"\1[REDACTED]", _BEARER_RE.sub(r"\1[REDACTED]", _URL_CRED_RE.sub(r"\1[REDACTED]\2", text)))
    if extra_secrets:
        for secret in sorted((s for s in extra_secrets if s and len(s) >= 4), key=len, reverse=True):
            cleaned = cleaned.replace(secret, "[REDACTED]")
    return cleaned

def _quote(value: str, safe: str = "") -> str:
    return urllib.parse.quote(value, safe=safe)

def _spawn_daemon(fn: Any, *args: Any) -> None:
    threading.Thread(target=fn, args=args, daemon=True).start()

if "_now" not in globals():
    def _now() -> float:
        return time.monotonic()

def _raise_deadline(cause: BaseException | None = None) -> None:
    raise TimeoutError(_DEADLINE_MSG) from cause

def _close_quietly(obj: Any) -> None:
    with contextlib.suppress(Exception):
        obj.close()

def _env_dl() -> float | None:
    """Anchor TB_DEADLINE_EPOCH_MS once on monotonic clock so wall-clock rollbacks cannot extend it."""
    global _DL_CACHE
    raw = os.environ.get("TB_DEADLINE_EPOCH_MS", "").strip()
    if not raw:
        with _DL_LOCK:
            _DL_CACHE = (None, None)
        return None
    with _DL_LOCK:
        if _DL_CACHE[0] == raw:
            return _DL_CACHE[1]
        try:
            epoch_s = int(raw) / 1000.0
        except ValueError:
            return None
        mono_deadline = _now() + (epoch_s - time.time())
        _DL_CACHE = (raw, mono_deadline)
        return mono_deadline

def _dl_mono(reserve_s: float = 1.0) -> float | None:
    env_dl = _env_dl()
    end = (env_dl - reserve_s) if env_dl is not None else None
    if (local_end := getattr(_THREAD_LOCAL, "deadline", None)) is not None:
        end = local_end if end is None else min(end, local_end)
    return end

def _env_dl_expired() -> bool:
    return (env_dl := _env_dl()) is not None and (env_dl - _now() - 1.0) <= 0

def _has_deadline() -> bool:
    return _env_dl() is not None or getattr(_THREAD_LOCAL, "deadline", None) is not None

@contextlib.contextmanager
def _with_deadline(end: float):
    prev = getattr(_THREAD_LOCAL, "deadline", None)
    _THREAD_LOCAL.deadline = end if prev is None else min(prev, end)
    try:
        yield
    finally:
        _THREAD_LOCAL.deadline = prev

def _remaining_timeout(default_s: float, reserve_s: float = 1.0) -> float:
    if (end := _dl_mono(reserve_s)) is None:
        return default_s
    if (rem := end - _now()) <= 0:
        _raise_deadline()
    return min(default_s, rem)

def _check_deadline() -> None:
    _remaining_timeout(15.0)

def _pos_float(value: Any, default: float) -> float:
    return float(value) if isinstance(value, (int, float)) and not isinstance(value, bool) and value > 0 else default

def _dl_end(default_s: float = 30.0) -> float | None:
    return None if (end := _dl_mono()) is None else min(end, _now() + _pos_float(default_s, 30.0))

def _clamp_timeout(timeout: Any, default_s: float) -> Any:
    if isinstance(timeout, tuple) and len(timeout) == 2:
        rem = _remaining_timeout(default_s)
        return tuple(min(_pos_float(p, rem), rem) for p in timeout)
    return _remaining_timeout(_pos_float(timeout, default_s))


def _walk_io(obj: Any) -> tuple[http.client.HTTPResponse | None, Any, list[Any]]:
    pending, seen, http_resp, sock_io, sockets = [obj], set(), None, None, []
    while pending:
        cur = pending.pop()
        if cur is None or id(cur) in seen:
            continue
        seen.add(id(cur))
        if http_resp is None and isinstance(cur, http.client.HTTPResponse):
            http_resp = cur
        if sock_io is None and callable(getattr(cur, "readinto", None)) and getattr(cur, "_sock", None) is not None:
            sock_io = cur
        if callable(getattr(cur, "settimeout", None)):
            sockets.append(cur)
        for attr in ("_sock", "sock", "raw", "fp", "_fp", "_connection"):
            if (nxt := getattr(cur, attr, None)) is not None:
                pending.append(nxt)
    return http_resp, sock_io, sockets


def _header_values(headers: Any, key: str) -> list[str]:
    get_all = getattr(headers, "get_all", None)
    return (get_all(key) if callable(get_all) else ([val] if (val := headers.get(key)) is not None else None)) or []


def _harden_chunked(obj: Any) -> None:
    """Enforce strict RFC 9112 chunked framing so truncated/smuggled bodies raise IncompleteRead."""
    resp, _, _ = _walk_io(obj)
    if resp is None or getattr(resp, "_tb_sc", False):
        return

    def _reject() -> None:
        with contextlib.suppress(Exception):
            resp._close_conn()
        if obj is not resp:
            _close_quietly(obj)
        raise http.client.IncompleteRead(b"")

    if (headers := resp.headers) is not None and (te_vals := _header_values(headers, "transfer-encoding")):
        codings = [p.strip(" \t").lower() for val in te_vals for p in str(val).split(",")]
        if (
            _header_values(headers, "content-length")
            or not codings
            or any(c not in ("chunked", "identity") for c in codings)
            or codings.count("chunked") > 1
            or ("chunked" in codings and codings[-1] != "chunked")
        ):
            _reject()
        if codings[-1] == "chunked" and not (resp.status in (204, 304) or 100 <= (resp.status or 0) < 200 or resp._method == "HEAD"):
            resp.chunked, resp.chunk_left, resp.length = True, None, None
            if obj is not resp:
                for attr, val in (("chunked", True), ("length_remaining", None)):
                    if hasattr(obj, attr):
                        setattr(obj, attr, val)

    if not resp.chunked:
        return
    resp._tb_sc = True

    def _next_chunk_size() -> int:
        line = resp.fp.readline(http.client._MAXLINE + 1)
        if len(line) > http.client._MAXLINE:
            raise http.client.LineTooLong("chunk size")
        if not line.endswith(b"\r\n") or not _HEX_RE.fullmatch(size_tok := line[:-2].split(b";", 1)[0].strip(b" \t")):
            _reject()
        return int(size_tok, 16)

    def _discard_trailer() -> None:
        while True:
            line = resp.fp.readline(http.client._MAXLINE + 1)
            if len(line) > http.client._MAXLINE:
                raise http.client.LineTooLong("trailer line")
            if not line.endswith(b"\r\n"):
                _reject()
            if line == b"\r\n":
                break

    def _get_chunk_left() -> int | None:
        if not (chunk_left := resp.chunk_left):
            if chunk_left is not None and resp._safe_read(2) != b"\r\n":
                _reject()
            if (chunk_left := _next_chunk_size()) == 0:
                _discard_trailer()
                resp._close_conn()
                chunk_left = None
            resp.chunk_left = chunk_left
        return chunk_left

    resp._read_next_chunk_size, resp._read_and_discard_trailer, resp._get_chunk_left = _next_chunk_size, _discard_trailer, _get_chunk_left


def _shut_socks(sockets: list[Any]) -> None:
    for sock in sockets:
        for method, args in (("shutdown", (socket.SHUT_RDWR,)), ("close", ())):
            with contextlib.suppress(Exception):
                if callable(fn := getattr(sock, method, None)):
                    fn(*args)


class _DlWatch:
    """Bounds blocking socket/HTTP reads with a daemon timer + SocketIO.readinto deadline wrapper."""

    def __init__(self, end: float) -> None:
        self.end, self._lock, self._done, self.fired = end, threading.Lock(), False, False
        self._objs, self._socks, self._sock_ids, self._wrapped = [], [], set(), {}
        if (rem := end - _now()) <= 0:
            _raise_deadline()
        self._timer = threading.Timer(rem, self._fire)
        self._timer.daemon = True
        self._timer.start()

    def _fire(self) -> None:
        with self._lock:
            if self._done:
                return
            self.fired, socks = True, list(self._socks)
        _shut_socks(socks)

    def add(self, obj: Any) -> None:
        if obj is None:
            return
        _, sock_io, socks = _walk_io(obj)
        with self._lock:
            if self._done:
                return
            if self.fired or (rem := self.end - _now()) <= 0:
                self.fired = True
                dead = list(self._socks) + [s for s in socks if id(s) not in self._sock_ids]
            else:
                dead = None
                self._objs.append(obj)
                for sock in socks:
                    if id(sock) not in self._sock_ids:
                        self._sock_ids.add(id(sock))
                        self._socks.append(sock)
                    with contextlib.suppress(Exception):
                        sock.settimeout(rem)
                if sock_io is not None and id(sock_io) not in self._wrapped and callable(orig := getattr(sock_io, "readinto", None)):
                    raw_sock, watch = getattr(sock_io, "_sock", None), self

                    def _bounded_readinto(buf, _orig=orig, _sio=sock_io, _sk=raw_sock, _w=watch):
                        if _w.fired or (left := _w.end - _now()) <= 0:
                            _sio._timeout_occurred = True
                            _raise_deadline()
                        if callable(getattr(_sk, "settimeout", None)):
                            with contextlib.suppress(Exception):
                                _sk.settimeout(left)
                        try:
                            n = _orig(buf)
                        except BaseException as err:
                            if _w.fired or _is_timeout_err(err) or _now() >= _w.end:
                                _raise_deadline(err)
                            raise
                        if _w.fired or _now() >= _w.end:
                            _raise_deadline()
                        return n

                    self._wrapped[id(sock_io)] = (sock_io, orig)
                    sock_io.readinto = _bounded_readinto
        if dead is not None:
            _shut_socks(dead)
            _close_quietly(obj)
            _raise_deadline()

    def close_all(self) -> None:
        with self._lock:
            objs, socks = list(self._objs), list(self._socks)
        _shut_socks(socks)
        for obj in objs:
            _close_quietly(obj)

    def finish(self, timed_out: bool) -> bool:
        with self._lock:
            self._done, fired, wrapped = True, self.fired, list(self._wrapped.values())
            self._wrapped.clear()
        self._timer.cancel()
        if threading.current_thread() is not self._timer:
            self._timer.join(0.05)
        for sock_io, orig in wrapped:
            sock_io.readinto = orig
        if fired or timed_out:
            self.close_all()
        return fired


@contextlib.contextmanager
def _dl_watch(end: float | None, obj: Any = None):
    if end is None:
        yield
        return
    outer = getattr(_THREAD_LOCAL, "watch", None)
    owns = outer is None or outer.end > end
    watch = _DlWatch(end) if owns else outer
    if owns:
        _THREAD_LOCAL.watch = watch
    raised = timed_out = False
    try:
        watch.add(obj)
        yield
    except BaseException as err:
        if watch.fired or _is_timeout_err(err) or _now() >= watch.end:
            raised = timed_out = True
            if not owns:
                watch.close_all()
            _raise_deadline(err)
        raise
    finally:
        if owns:
            _THREAD_LOCAL.watch = outer
            if (watch.finish(timed_out or _now() >= watch.end) or _now() >= watch.end) and not raised:
                _raise_deadline()
        elif not raised and (watch.fired or _now() >= watch.end):
            watch.close_all()
            _raise_deadline()


def _watch_add(obj: Any) -> _DlWatch | None:
    if (watch := getattr(_THREAD_LOCAL, "watch", None)) is not None:
        watch.add(obj)
    return watch


class _DlHTTPResp(http.client.HTTPResponse):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        _watch_add(self)

    def begin(self):
        _watch_add(self)
        super().begin()


class _DlConnMixin:
    response_class = _DlHTTPResp

    def _new_conn(self):
        sock = super()._new_conn()
        _watch_add(sock)
        return sock

    def _watched_call(self, fn):
        watch = _watch_add(self)
        try:
            return fn()
        except BaseException:
            if watch is not None:
                _close_quietly(self)
            raise

    def _tunnel(self):
        return self._watched_call(super()._tunnel)

    def connect(self):
        self._watched_call(super().connect)
        _watch_add(self)

    def request(self, *args, **kwargs):
        _watch_add(self)
        return super().request(*args, **kwargs)

    def getresponse(self):
        resp = self._watched_call(super().getresponse)
        _watch_add(resp)
        return resp


class _DlHTTPConn(_DlConnMixin, http.client.HTTPConnection): ...
class _DlHTTPSConn(_DlConnMixin, http.client.HTTPSConnection): ...


class _DlHTTPHandler(urllib.request.HTTPHandler):
    def http_open(self, req):
        return self.do_open(_DlHTTPConn, req)


class _DlHTTPSHandler(urllib.request.HTTPSHandler):
    def https_open(self, req):
        return self.do_open(_DlHTTPSConn, req, context=self._context)


_U3_POOLS: dict[type, type] = {}


def _dl_u3_pools(orig: dict[str, type]) -> dict[str, type]:
    return {
        scheme: _U3_POOLS.setdefault(
            cls, type(f"_Dl{cls.__name__}", (cls,), {"ConnectionCls": type(f"_Dl{cls.ConnectionCls.__name__}", (_DlConnMixin, cls.ConnectionCls), {})})
        )
        for scheme, cls in orig.items()
    }


def _dl_pool_manager(pm: Any) -> Any:
    if pm is not None and not getattr(pm, "_tb_dl", False) and (pools := getattr(pm, "pool_classes_by_scheme", None)) is not None:
        pm._tb_dl = True
        pm.pool_classes_by_scheme = _dl_u3_pools(pools)
        with contextlib.suppress(Exception):
            pm.clear()
    return pm


def _is_timeout_err(err: BaseException) -> bool:
    seen, cur = set(), err
    while cur is not None and id(cur) not in seen:
        seen.add(id(cur))
        if isinstance(cur, TimeoutError) or "Timeout" in type(cur).__name__:
            return True
        nxt = cur.__cause__ or cur.__context__ or getattr(cur, "reason", None)
        if nxt is None and cur.args and isinstance(cur.args[0], BaseException):
            nxt = cur.args[0]
        cur = nxt if isinstance(nxt, BaseException) else None
    return False


def _check_complete(obj: Any, data: bytes) -> None:
    fp = getattr(obj, "_fp", None)
    for rem in (getattr(obj, "length_remaining", None), getattr(obj, "length", None), getattr(fp, "length", None)):
        if isinstance(rem, int) and rem > 0:
            _close_quietly(obj)
            raise http.client.IncompleteRead(data, rem)
    chunked = bool(getattr(obj, "chunked", False) or getattr(fp, "chunked", False))
    if chunked and (getattr(obj, "chunk_left", None) is not None or getattr(fp, "chunk_left", None) is not None):
        _close_quietly(obj)
        raise http.client.IncompleteRead(data)
    if not chunked and getattr(obj, "status", None) not in (204, 304) and getattr(obj, "_method", None) != "HEAD":
        hdr_get = getattr(getattr(obj, "headers", None), "get", None)
        cl = hdr_get("Content-Length") if callable(hdr_get) else None
        enc = str((hdr_get("Content-Encoding") if callable(hdr_get) else "") or "").strip().lower()
        if cl is not None and enc in ("", "identity"):
            with contextlib.suppress(ValueError):
                if len(data) < (expected := int(str(cl).strip())):
                    _close_quietly(obj)
                    raise http.client.IncompleteRead(data, expected - len(data))


def _read_bounded_chunks(stream, end: float | None, *, max_bytes: int | None = None, decode_content: bool = False) -> bytes:
    read1 = getattr(stream, "read1", None)
    if not callable(read1):
        if end is not None and _now() >= end:
            _raise_deadline()
        return stream.read() if max_bytes is None else stream.read(max_bytes)
    chunks, got = [], 0
    while max_bytes is None or got < max_bytes:
        if end is not None and _now() >= end:
            _raise_deadline()
        want = 16384 if max_bytes is None else min(16384, max_bytes - got)
        chunk = read1(want, decode_content=True) if decode_content else read1(want)
        if not chunk:
            break
        chunks.append(chunk)
        got += len(chunk)
    return b"".join(chunks)


def _drain_resp(resp: Any, default_s: float) -> Any:
    end, raw = _dl_end(default_s), getattr(resp, "raw", None)
    try:
        if getattr(resp, "_content", None) is False and not getattr(resp, "_content_consumed", False):
            if getattr(resp, "status_code", None) == 0 or raw is None:
                resp._content, resp._content_consumed = None, True
            else:
                _harden_chunked(raw)
                use_r1 = callable(getattr(raw, "read1", None))
                with _dl_watch(end, raw):
                    if use_r1:
                        data = _read_bounded_chunks(raw, end, decode_content=True)
                    else:
                        data = b"".join(ch for ch in resp.iter_content(chunk_size=16384) if ch)
                _check_complete(raw, data)
                if use_r1:
                    with contextlib.suppress(Exception):
                        raw.release_conn()
                resp._content, resp._content_consumed = data, True
        if end is not None and _now() >= end:
            _raise_deadline()
        return resp
    except Exception as err:
        if raw is not None:
            _close_quietly(raw)
        _close_quietly(resp)
        if end is not None and (_is_timeout_err(err) or _now() >= end):
            _raise_deadline(err)
        raise


def _read_deadline_body(resp: Any, timeout: float, *, max_bytes: int | None = None) -> bytes:
    _harden_chunked(resp)
    if (end := _dl_end(timeout)) is None:
        try:
            data = resp.read() if max_bytes is None else resp.read(max_bytes)
            if max_bytes is None:
                _check_complete(resp, data)
            return data
        except Exception:
            _close_quietly(resp)
            raise
    try:
        with _dl_watch(end, resp):
            data = _read_bounded_chunks(resp, end, max_bytes=max_bytes)
        if max_bytes is None:
            _check_complete(resp, data)
        if _now() >= end:
            _raise_deadline()
        return data
    except Exception as err:
        _close_quietly(resp)
        if _is_timeout_err(err) or _now() >= end:
            _raise_deadline(err)
        raise


def _run_deadline_call(fn, read_t, /, *args, _drain=False, _unwrap_resp=False, **kwargs):
    limit = read_t[1] if isinstance(read_t, tuple) else read_t
    with _dl_watch(_dl_end(limit)):
        try:
            resp = fn(*args, **kwargs)
        except Exception as err:
            if _has_deadline() and _is_timeout_err(err):
                _raise_deadline(err)
            raise
        if _drain:
            target = getattr(resp, "_response", resp) if _unwrap_resp else resp
            drained = _drain_resp(target, limit)
            if not _unwrap_resp:
                resp = drained
    return resp


def _wrap_deadline_session(session: Any, default_s: float = 30.0) -> Any:
    if session is None or getattr(session, "_tb_dl", False):
        return session
    orig_req, orig_send, orig_redir = getattr(session, "request", None), getattr(session, "send", None), getattr(session, "resolve_redirects", None)
    if not (callable(orig_req) or callable(orig_send)):
        return session
    session._tb_dl = True
    for ad in getattr(session, "adapters", {}).values():
        _dl_pool_manager(getattr(ad, "poolmanager", None))
        for pm in (getattr(ad, "proxy_manager", None) or {}).values():
            _dl_pool_manager(pm)
        if callable(orig_pm := getattr(ad, "proxy_manager_for", None)) and not getattr(ad, "_tb_dl_pm", False):
            ad._tb_dl_pm = True
            ad.proxy_manager_for = lambda *a, _o=orig_pm, **kw: _dl_pool_manager(_o(*a, **kw))
    if callable(orig_req):
        def _req(method, url, *args, **kwargs):
            kwargs["timeout"] = _clamp_timeout(kwargs.get("timeout"), default_s)
            resp = orig_req(method, url, *args, **kwargs)
            if not callable(orig_send) and (cap := getattr(session, "_tb_cap", None)) is not None:
                cap.append(resp)
            return resp
        session.request = _req
    if callable(orig_redir):
        def _redir(resp, req, *args, **kwargs):
            if session.get_redirect_target(resp):
                _drain_resp(resp, default_s)
            yield from orig_redir(resp, req, *args, **kwargs)
        session.resolve_redirects = _redir
    if callable(orig_send):
        def _send(request, **kwargs):
            t = _clamp_timeout(kwargs.get("timeout"), default_s)
            kwargs["timeout"] = t
            drain = _has_deadline() or not bool(kwargs.get("stream", False))
            if drain:
                kwargs["stream"] = True
            resp = _run_deadline_call(orig_send, t, request, _drain=drain, **kwargs)
            if (cap := getattr(session, "_tb_cap", None)) is not None:
                cap.append(resp)
            return resp
        session.send = _send
    _wrap_deadline_session(getattr(session, "_auth_request_session", None), default_s)
    _wrap_deadline_session(getattr(getattr(session, "_auth_request", None), "session", None), default_s)
    return session


class _DeadlineTransport:
    def __init__(self, inner: Any, default_s: float = 15.0) -> None:
        self._inner, self._default_s = inner, default_s
        _wrap_deadline_session(getattr(inner, "session", None), default_s)

    def __call__(self, *args, **kwargs):
        t = _clamp_timeout(kwargs.get("timeout"), self._default_s)
        kwargs["timeout"] = t
        if hasattr(self._inner, "session") and (_has_deadline() or not kwargs.get("stream")):
            kwargs["stream"] = True
        return _run_deadline_call(self._inner, t, *args, _drain=True, _unwrap_resp=True, **kwargs)

    def __getattr__(self, name: str) -> Any:
        return getattr(self._inner, name)


def _clip(text: str, limit: int = MAX_TEXT_BYTES) -> str:
    raw = text.encode("utf-8", errors="replace")
    if len(raw) <= limit:
        return text
    if limit <= _TRUNC_MARKER_BYTES:
        return raw[: max(limit, 0)].decode("utf-8", errors="ignore")
    return raw[: limit - _TRUNC_MARKER_BYTES].decode("utf-8", errors="ignore") + _TRUNC_MARKER


def _clean_json(value: Any) -> Any:
    if isinstance(value, str):
        return value.encode("utf-8", "replace").decode("utf-8")
    if isinstance(value, (list, tuple)):
        return [_clean_json(item) for item in value]
    if isinstance(value, dict):
        return {(_clean_json(k) if isinstance(k, str) else k): _clean_json(v) for k, v in value.items()}
    return value


def _parse_iso_timestamp(value: Any) -> float | None:
    if not value or not isinstance(value, str):
        return None
    try:
        dt = datetime.datetime.fromisoformat(value.replace("Z", "+00:00"))
        return (dt.replace(tzinfo=datetime.timezone.utc) if dt.tzinfo is None else dt).timestamp()
    except ValueError:
        return None


def _macos_keychain():
    """Bind macOS Security/CoreFoundation C APIs via ctypes (no CLI argv exposure or length cap)."""
    if sys.platform != "darwin":
        return None
    try:
        import ctypes as ct

        sec = ct.CDLL("/System/Library/Frameworks/Security.framework/Security")
        cf = ct.CDLL("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")
        vp, u32, i32, cp, pv, pu = ct.c_void_p, ct.c_uint32, ct.c_int32, ct.c_char_p, ct.POINTER(ct.c_void_p), ct.POINTER(ct.c_uint32)
        for name, args in (
            ("SecKeychainAddGenericPassword", [vp, u32, cp, u32, cp, u32, cp, pv]),
            ("SecKeychainFindGenericPassword", [vp, u32, cp, u32, cp, pu, pv, pv]),
            ("SecKeychainItemModifyAttributesAndData", [vp, vp, u32, cp]),
            ("SecKeychainItemDelete", [vp]),
            ("SecKeychainItemFreeContent", [vp, vp]),
        ):
            fn = getattr(sec, name)
            fn.argtypes, fn.restype = args, i32
        cf.CFRelease.argtypes, cf.CFRelease.restype = [vp], None
        return sec, cf
    except Exception:
        return None


def _check_deadline_after_timeout() -> None:
    if (dl := _dl_mono()) is not None and _now() >= dl:
        _raise_deadline()

def _secret_tool(*args: str, input_text: str | None = None, timeout: float = 3.0):
    """Run Linux secret-tool passing secrets only via stdin (never argv)."""
    if not (sys.platform.startswith("linux") and shutil.which("secret-tool")):
        return None
    try:
        return subprocess.run(["secret-tool", *args], input=input_text, capture_output=True, text=True, timeout=_remaining_timeout(timeout), check=False)
    except subprocess.TimeoutExpired:
        _check_deadline_after_timeout()
        return None
    except TimeoutError:
        raise
    except Exception:
        return None


def _keychain_find(sec, svc: bytes, acct: bytes, *out_args) -> int:
    _check_deadline()
    return sec.SecKeychainFindGenericPassword(None, len(svc), svc, len(acct), acct, *out_args)


def _macos_kc_run(fn, default):
    if (kc := _macos_keychain()) is None:
        return default
    try:
        import ctypes as ct

        return fn(ct, kc[0], kc[1])
    except TimeoutError:
        raise
    except Exception:
        return default


def _read_keyring_secret(service: str, account: str) -> str | None:
    if sys.platform == "darwin":
        def _op(ct, sec, _cf):
            plen, pdata = ct.c_uint32(), ct.c_void_p()
            if _keychain_find(sec, service.encode(), account.encode(), ct.byref(plen), ct.byref(pdata), None) == 0:
                try:
                    if pdata.value and plen.value:
                        return ct.string_at(pdata.value, plen.value).decode("utf-8", errors="replace").strip() or None
                finally:
                    if pdata.value:
                        sec.SecKeychainItemFreeContent(None, pdata)
            return None
        return _macos_kc_run(_op, None)
    proc = _secret_tool("lookup", "service", service, "username", account)
    return proc.stdout.strip() if proc is not None and proc.returncode == 0 and proc.stdout.strip() else None


def _write_atomic_file(path: Path, data: bytes, *, mode: int = 0o600) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = None
    try:
        for _ in range(16):
            cand = path.parent / f".{path.name}.{secrets.token_hex(8)}.tmp"
            try:
                fd = os.open(cand, os.O_WRONLY | os.O_CREAT | os.O_EXCL, mode)
            except FileExistsError:
                continue
            tmp_path = cand
            with os.fdopen(fd, "wb") as h:
                h.write(data)
                h.flush()
                os.fsync(h.fileno())
            os.replace(tmp_path, path)
            tmp_path = None
            return
        raise OSError("Could not create a temporary file")
    except BaseException:
        if tmp_path is not None:
            with contextlib.suppress(OSError):
                os.unlink(tmp_path)
        raise


def _write_keyring_secret(service: str, account: str, secret: str) -> bool:
    if not _KEYRING_LABEL_RE.fullmatch(service) or not _KEYRING_LABEL_RE.fullmatch(account):
        return False
    if sys.platform == "darwin":
        def _op(ct, sec, cf):
            s, a, raw = service.encode(), account.encode(), secret.encode()
            _check_deadline()
            st = sec.SecKeychainAddGenericPassword(None, len(s), s, len(a), a, len(raw), raw, None)
            if st == 0:
                return True
            if st == -25299:  # errSecDuplicateItem
                item = ct.c_void_p()
                if _keychain_find(sec, s, a, None, None, ct.byref(item)) == 0 and item.value:
                    try:
                        _check_deadline()
                        return sec.SecKeychainItemModifyAttributesAndData(item, None, len(raw), raw) == 0
                    finally:
                        cf.CFRelease(item)
            return False
        return _macos_kc_run(_op, False)
    proc = _secret_tool("store", "--label=Turbobook Google OAuth", "service", service, "username", account, input_text=secret, timeout=5.0)
    return proc is not None and proc.returncode == 0


def _delete_keyring_secret(service: str, account: str) -> bool:
    if sys.platform == "darwin":
        def _op(ct, sec, cf):
            item = ct.c_void_p()
            st = _keychain_find(sec, service.encode(), account.encode(), None, None, ct.byref(item))
            if st == -25300:  # errSecItemNotFound
                return True
            if st == 0 and item.value:
                try:
                    _check_deadline()
                    return sec.SecKeychainItemDelete(item) == 0
                finally:
                    cf.CFRelease(item)
            return False
        return _macos_kc_run(_op, False)
    if sys.platform.startswith("linux") and shutil.which("secret-tool"):
        proc = _secret_tool("clear", "service", service, "username", account)
        if proc is None:
            return False
        if proc.returncode == 0:
            return True
        if proc.returncode == 1 and not (proc.stderr or "").strip():
            # Confirm entry is genuinely absent rather than a silent D-Bus/keyring error.
            chk = _secret_tool("lookup", "service", service, "username", account)
            return chk is not None and chk.returncode == 1 and not (chk.stderr or "").strip() and not (chk.stdout or "").strip()
        return False
    return True


def _config_dir() -> Path:
    return Path(ov) if (ov := os.environ.get("TURBOBOOK_CONFIG_DIR")) else Path.home() / ".config" / "turbobook"


def _save_custom_oauth_token(obj: dict[str, Any]) -> None:
    _check_deadline()
    encoded, token_file = json.dumps(obj), _config_dir() / "google-oauth-token.json"
    wrote = _write_keyring_secret(*_KEYRING_TB, encoded)
    _check_deadline()
    if wrote:
        try:
            token_file.unlink(missing_ok=True)
        except TimeoutError:
            raise
        except OSError:
            pass
        return
    # Never fall back to disk if an older keyring entry could remain and shadow the new login.
    deleted = _delete_keyring_secret(*_KEYRING_TB)
    _check_deadline()
    if not deleted:
        raise RuntimeError(
            "Could not save Google OAuth credentials to the system keyring or remove an existing keyring entry, "
            "so sign-in was aborted to avoid retaining a previous Google account. Unlock your system keyring "
            "or delete the 'turbobook-google-oauth' entry and sign in again."
        )
    _write_atomic_file(token_file, encoded.encode("utf-8"), mode=0o600)


def _read_oauth_file(path: Path, source: str, *, required: bool = False) -> str | None:
    try:
        return path.read_text(encoding="utf-8")
    except FileNotFoundError:
        if not required:
            return None
        raise RuntimeError(f"The configured {source} credential file is missing.") from None
    except TimeoutError:
        raise
    except (OSError, UnicodeError):
        raise RuntimeError(f"Cannot read the {source} credential file.") from None


def _parse_saved_oauth(raw: str, source: str, *, allow_plaintext: bool = False) -> dict[str, Any]:
    try:
        parsed = json.loads(raw)
    except json.JSONDecodeError:
        if allow_plaintext and len(raw) > 20 and not raw.startswith(("{", "[", '"')) and not any(c.isspace() for c in raw):
            return {"token": raw}
        raise RuntimeError(f"The saved {source} credential is invalid.") from None
    if not isinstance(parsed, dict):
        raise RuntimeError(f"The saved {source} credential is invalid.")
    return parsed


def _refresh_oauth_token(client_id: str, refresh_token: str, client_secret: str | None = None) -> dict[str, Any]:
    form = {"client_id": client_id, "refresh_token": refresh_token, "grant_type": "refresh_token"}
    if client_secret:
        form["client_secret"] = client_secret
    req = urllib.request.Request(_oauth_token_url(), data=urllib.parse.urlencode(form).encode("utf-8"), headers={"Content-Type": "application/x-www-form-urlencoded"}, method="POST")
    with _dl_watch(_dl_end(15.0)), _urlopen(req, _remaining_timeout(15.0)) as resp:
        payload = json.loads(_read_deadline_body(resp, 15.0).decode("utf-8"))
    if not isinstance(payload, dict) or not isinstance(payload.get("access_token"), str) or not payload["access_token"]:
        raise RuntimeError("OAuth token refresh did not return access_token")
    payload["expiry"] = time.time() + int(payload.get("expires_in", 3600))
    return payload


def _token_meta(source: str, scopes: Any = None, account: Any = None) -> dict[str, Any]:
    return {"source": source, "scopes": scopes or [], "account": account}

def _extract_token_from_json(raw_obj: dict[str, Any], source_name: str, *, save_fn: Any = None):
    tok, raw_exp = raw_obj.get("access_token") or raw_obj.get("token"), raw_obj.get("expiry")
    exp = float(raw_exp) if isinstance(raw_exp, (int, float)) else (_parse_iso_timestamp(raw_exp) if isinstance(raw_exp, str) else (float(raw_obj["expires_at"]) if isinstance(raw_obj.get("expires_at"), (int, float)) else None))
    acct = raw_obj.get("account") or raw_obj.get("email")
    if isinstance(tok, str) and tok and not (exp is not None and time.time() >= exp - 60):
        return tok, _token_meta(source_name, raw_obj.get("scopes") or raw_obj.get("scope"), acct)
    rtok, cid, csec = raw_obj.get("refresh_token"), raw_obj.get("client_id"), raw_obj.get("client_secret")
    if rtok and cid:
        _check_deadline()
        try:
            ref = _refresh_oauth_token(str(cid), str(rtok), csec)
        except TimeoutError:
            raise
        except (OSError, RuntimeError, ValueError):
            raise RuntimeError(f"Cannot refresh the saved {source_name} credential. Sign in again.") from None
        _check_deadline()
        upd = {**raw_obj, "access_token": ref["access_token"], "token": ref["access_token"], "expiry": ref["expiry"]}
        if ref.get("scope"):
            upd["scopes"] = str(ref["scope"]).split()
        if save_fn is not None:
            try:
                save_fn(upd)
            except TimeoutError:
                raise
            except (OSError, RuntimeError):
                pass
            _check_deadline()
        return str(ref["access_token"]), _token_meta(source_name, upd.get("scopes"), acct)
    raise RuntimeError(f"The saved {source_name} credential has no usable access token. Sign in again.")

def _iso_utc(ts: float) -> str:
    return datetime.datetime.fromtimestamp(ts, datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")

def _save_colab_cli_keyring(upd: dict[str, Any]) -> None:
    payload = {k: v for k, v in upd.items() if k != "access_token"}
    if isinstance(payload.get("expiry"), (int, float)) and not isinstance(payload["expiry"], bool):
        payload["expiry"] = _iso_utc(float(payload["expiry"]))
    _write_keyring_secret(*_KEYRING_CLI, json.dumps(payload))

def _resolve_colab_cli_token():
    _check_deadline()
    if google_colab is not None:
        try:
            raw = keyring.get_password(*_KEYRING_CLI)
        except NoKeyringError:
            raw = None
        _check_deadline()
        if raw is not None:
            info = _parse_saved_oauth(raw, COLAB_CLI_SOURCE)
            repaired = False
            raw_exp = info.get("expiry")
            if isinstance(raw_exp, (int, float)) and not isinstance(raw_exp, bool):
                try:
                    info = {**info, "expiry": _iso_utc(float(raw_exp))}
                    repaired = True
                except (OverflowError, OSError, ValueError):
                    raise RuntimeError("The saved Colab CLI credential is invalid. Sign in with `colab sessions`.") from None
            try:
                login = Credentials.from_authorized_user_info(info)
            except (AttributeError, TypeError, ValueError):
                raise RuntimeError("The saved Colab CLI credential is invalid. Sign in with `colab sessions`.") from None
            if not login.valid:
                _check_deadline()
                try:
                    login.refresh(_DeadlineTransport(GoogleRequest()))
                except GoogleAuthError as err:
                    if _has_deadline() and _is_timeout_err(err):
                        _raise_deadline()
                    raise RuntimeError("Cannot refresh the saved Colab CLI credential. Sign in with `colab sessions`.") from None
                _check_deadline()
                keyring.set_password(*_KEYRING_CLI, login.to_json())
                _check_deadline()
            elif repaired:
                _check_deadline()
                try:
                    keyring.set_password(*_KEYRING_CLI, login.to_json())
                except TimeoutError:
                    raise
                except (NoKeyringError, OSError):
                    pass
                _check_deadline()
            return login.token, _token_meta(COLAB_CLI_SOURCE, login.scopes, login.account)
    else:
        raw = _read_keyring_secret(*_KEYRING_CLI)
        _check_deadline()
        if raw is not None:
            return _extract_token_from_json(_parse_saved_oauth(raw, COLAB_CLI_SOURCE, allow_plaintext=True), COLAB_CLI_SOURCE, save_fn=_save_colab_cli_keyring)
    legacy_file = os.environ.get("TURBOBOOK_COLAB_CLI_TOKEN_FILE")
    legacy, source = Path(legacy_file) if legacy_file else Path.home() / ".config" / "colab-cli" / "token.json", "google-colab-cli (file)"
    raw = _read_oauth_file(legacy, source, required=bool(legacy_file))
    return None if raw is None else _extract_token_from_json(_parse_saved_oauth(raw, source), source)

def _resolve_custom_oauth_token():
    source = "turbobook-oauth"
    raw = _read_keyring_secret(*_KEYRING_TB)
    _check_deadline()
    raw = raw or _read_oauth_file(_config_dir() / "google-oauth-token.json", source)
    return None if raw is None else _extract_token_from_json(_parse_saved_oauth(raw, source), source, save_fn=_save_custom_oauth_token)

def _resolve_adc_token():
    adc_env, cloud_cfg = os.environ.get("GOOGLE_APPLICATION_CREDENTIALS"), os.environ.get("CLOUDSDK_CONFIG")
    path = Path(adc_env) if adc_env else (Path(cloud_cfg) if cloud_cfg else Path.home() / ".config" / "gcloud") / "application_default_credentials.json"
    source = "gcloud ADC"
    raw = _read_oauth_file(path, source, required=bool(adc_env))
    if raw is not None and (parsed := _parse_saved_oauth(raw, source)).get("type") == "authorized_user":
        return _extract_token_from_json(parsed, source)
    if gcloud := shutil.which("gcloud"):
        commands = [(source, [gcloud, "auth", "application-default", "print-access-token"])]
        if raw is None:
            commands.append(("gcloud CLI", [gcloud, "auth", "print-access-token"]))
        for source_name, args in commands:
            try:
                proc = subprocess.run(args, capture_output=True, text=True, timeout=_remaining_timeout(6.0), check=False)
            except TimeoutError:
                raise
            except subprocess.TimeoutExpired:
                _check_deadline_after_timeout()
                continue
            except OSError:
                continue
            if proc.returncode == 0 and (token := proc.stdout.strip()) and "\n" not in token:
                return token, _token_meta(source_name)
    if raw is not None:
        raise RuntimeError("Cannot get an access token from the configured gcloud ADC credential.")
    return None

def resolve_access_token(explicit_token: str | None = None):
    if explicit_token is not None:
        if not isinstance(explicit_token, str) or not explicit_token.strip():
            raise ValueError("An explicit Colab access token must be a nonempty string.")
        return explicit_token.strip(), _token_meta("explicit")
    if env_token := os.environ.get("TURBOBOOK_COLAB_TOKEN", "").strip():
        return env_token, _token_meta("TURBOBOOK_COLAB_TOKEN")
    for resolver in (_resolve_custom_oauth_token, _resolve_colab_cli_token, _resolve_adc_token):
        if (found := resolver()) is not None:
            return found
    raise RuntimeError(
        "No Google Colab credentials found. Sign in with `colab` (`uv tool install google-colab-cli && colab status`), "
        "`gcloud auth application-default login --scopes=openid,https://www.googleapis.com/auth/userinfo.email,"
        "https://www.googleapis.com/auth/colaboratory,https://www.googleapis.com/auth/drive`, or set TURBOBOOK_COLAB_TOKEN."
    )


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def http_error_302(self, req, fp, code, msg, headers):
        raise urllib.error.HTTPError(req.full_url, code, msg, headers, fp)

    http_error_301 = http_error_303 = http_error_307 = http_error_308 = http_error_302


class _DeadlineRedirect(urllib.request.HTTPRedirectHandler):
    def http_error_302(self, req, fp, code, msg, headers):
        if _has_deadline() and ("location" in headers or "uri" in headers):
            t = _pos_float(getattr(req, "timeout", None), 30.0)
            _read_deadline_body(fp, t)
            fp.close()
            req.timeout = _remaining_timeout(t)
        return super().http_error_302(req, fp, code, msg, headers)

    http_error_301 = http_error_303 = http_error_307 = http_error_308 = http_error_302


_ORIG_URLOPEN = urllib.request.urlopen


def _urlopen(req, timeout: float, *, allow_redirects: bool = True):
    fn = urllib.request.urlopen if allow_redirects and urllib.request.urlopen is not _ORIG_URLOPEN else urllib.request.build_opener(_DlHTTPHandler(), _DlHTTPSHandler(), _DeadlineRedirect() if allow_redirects else _NoRedirect()).open
    with _dl_watch(_dl_end(timeout)):
        return fn(req, timeout=timeout)


class _HttpRequestError(RuntimeError):
    def __init__(self, message: str, status: int | None = None) -> None:
        super().__init__(message)
        self.status = status


def _http_err_msg(err, extra_secrets, timeout: float = 15.0) -> str:
    detail = ""
    try:
        if _has_deadline():
            detail = _read_deadline_body(err, timeout, max_bytes=512).decode("utf-8", errors="replace")[:512]
        else:
            with contextlib.suppress(Exception):
                detail = err.read(512).decode("utf-8", errors="replace")[:512]
    except Exception as read_err:
        _close_quietly(err)
        if _has_deadline() and _is_timeout_err(read_err):
            _raise_deadline()
    else:
        _close_quietly(err)
    return _scrub_text(f"HTTP {err.code} {err.reason}: {detail}".strip(), extra_secrets)


def _http_json(method, url, *, headers=None, body=None, raw_bytes=None, timeout=30.0, secrets_to_scrub=None, include_http_status=False, allow_redirects=True, raw_response=False):
    timeout, req_headers, data = _remaining_timeout(timeout), dict(headers or {}), raw_bytes
    if body is not None:
        data = json.dumps(body).encode("utf-8")
        req_headers.setdefault("Content-Type", "application/json")
    req = urllib.request.Request(url, data=data, headers=req_headers, method=method)
    try:
        with _dl_watch(_dl_end(timeout)), _urlopen(req, timeout, allow_redirects=allow_redirects) as resp:
            payload, ctype = _read_deadline_body(resp, timeout), resp.headers.get("Content-Type", "")
            if raw_response:
                return resp.status, payload
            out = {} if not payload else (json.loads(payload.decode("utf-8")) if ("json" in ctype or payload.lstrip().startswith((b"{", b"["))) else payload)
            return (resp.status, out) if include_http_status else out
    except urllib.error.HTTPError as err:
        raise _HttpRequestError(_http_err_msg(err, secrets_to_scrub, timeout), status=err.code) from None
    except Exception as err:
        if _has_deadline() and _is_timeout_err(err):
            _raise_deadline()
        raise _HttpRequestError(_scrub_text(str(err), secrets_to_scrub)) from None


def _google_headers(access_token: str, api_base: str) -> dict[str, str]:
    headers = {"Authorization": f"Bearer {access_token}", "Accept": "application/json"}
    project = os.environ.get("GOOGLE_CLOUD_QUOTA_PROJECT")
    if project is not None and api_base in {DEFAULT_COLAB_API_BASE, DEFAULT_DRIVE_API_BASE}:
        if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9.:-]*", project):
            raise ValueError("GOOGLE_CLOUD_QUOTA_PROJECT must contain a Google Cloud project ID.")
        headers["X-Goog-User-Project"] = project
    return headers

def _colab_headers(access_token: str) -> dict[str, str]:
    return {**_google_headers(access_token, _colab_api_base()), "X-Colab-Client-Agent": "turbobook"}

def _proxy_headers(proxy_token: str) -> dict[str, str]:
    return {"X-Colab-Runtime-Proxy-Token": proxy_token, "X-Colab-Client-Agent": "turbobook", "Accept": "application/json"}

def _colab_req(method: str, path: str, token: str, **kwargs: Any) -> Any:
    return _http_json(method, f"{_colab_api_base()}/v1beta/{path}", headers=_colab_headers(token), secrets_to_scrub=[token], **kwargs)

def _runtime_access(params: dict[str, Any]):
    token, meta = resolve_access_token(params.get("token"))
    if google_colab is not None and meta["source"] == COLAB_CLI_SOURCE and _colab_api_base() == DEFAULT_COLAB_API_BASE:
        _remaining_timeout(30.0)
        session = _wrap_deadline_session(AuthorizedSession(Credentials(token=token)))
        client = google_colab.Client(google_colab.Prod(), session)
        with contextlib.suppress(Exception):
            client._tb_sess = session
        return token, client
    return token, None

def _cli_runtime(assignment, spec=None):
    if spec is None:
        v = assignment.variant.name
        spec = {"variant": "VARIANT_CPU" if v == "DEFAULT" else f"VARIANT_{v}", "accelerator": assignment.accelerator.value, "shape": "SHAPE_HIGHMEM" if assignment.machine_shape.name == "HIGH_RAM" else "SHAPE_STANDARD"}
    proxy = assignment.runtime_proxy_info
    return {"name": f"runtimes/{assignment.endpoint}", "runtimeSpec": spec, "connectionInfo": {"url": proxy.url, "token": proxy.token, "expireTime": proxy.expires_at().isoformat()}}

def _cli_assignment(client, name: str):
    for a in client.list_assignments():
        if f"runtimes/{a.endpoint}" == name:
            return a
    raise ValueError("This runtime is no longer in the signed-in Colab account.")

def _sanitize_runtime(rt: dict[str, Any]) -> dict[str, Any]:
    out: dict[str, Any] = {"name": rt.get("name", ""), "runtimeSpec": rt.get("runtimeSpec") or {}, "version": rt.get("version")}
    if isinstance(conn := rt.get("connectionInfo"), dict):
        out["connectionInfo"] = {"url": conn.get("url", ""), "expireTime": conn.get("expireTime"), "hasToken": bool(conn.get("token"))}
    return out

def _valid_runtime_name(raw: Any) -> str:
    """Validate and normalize runtime resource name strictly to ^runtimes/[A-Za-z0-9._~:-]+$."""
    if not isinstance(raw, str):
        raise ValueError("Invalid Colab runtime_name")
    name = raw[1:] if raw.startswith("/runtimes/") else raw
    if not name.startswith("runtimes/"):
        name = f"runtimes/{name}"
    if not _RT_RE.fullmatch(name) or name in ("runtimes/.", "runtimes/.."):
        raise ValueError(f"Invalid Colab runtime_name: {raw!r}")
    return name

def api_get_runtime(params: dict[str, Any], *, include_token: bool = False, timeout: float = 30.0) -> dict[str, Any]:
    runtime_name = _valid_runtime_name(params.get("runtime_name"))
    token, client = _runtime_access(params)
    if client is not None:
        data = _cli_runtime(_cli_assignment(client, runtime_name))
    else:
        try:
            data = _colab_req("GET", runtime_name, token, timeout=timeout, allow_redirects=False)
        except _HttpRequestError as err:
            if not include_token:
                return {"found": False, "runtime_not_found": err.status == 404, "runtime_name": runtime_name, "error": str(err)}
            raise
    if include_token:
        return {"found": True, "runtime_name": runtime_name, "runtime": data, "personal": client is not None}
    return {"found": True, "runtime_name": runtime_name, "runtime": _sanitize_runtime(data)}
