"""Self-contained Google Colab & Drive bridge worker for Turbobook."""

import base64, contextlib, datetime, hashlib, http.client, http.server, importlib.util, json, logging, os, queue, re, secrets, shutil, socket, ssl, struct, subprocess, sys, threading, time, urllib.error, urllib.parse, urllib.request, uuid, webbrowser
from concurrent.futures import ThreadPoolExecutor
from http import HTTPStatus
from pathlib import Path
from typing import NamedTuple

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
DRIVE_SCOPE = "https://www.googleapis.com/auth/drive"
EMAIL_SCOPE = "https://www.googleapis.com/auth/userinfo.email"
DEFAULT_COLAB_API_BASE = "https://colaboratory.googleapis.com"
DEFAULT_DRIVE_API_BASE = "https://www.googleapis.com"
DEFAULT_OAUTH_TOKEN_URL = "https://oauth2.googleapis.com/token"
KEYRING_COLAB_CLI_SERVICE = "google-colab-cli"
KEYRING_COLAB_CLI_USER = "oauth_token"
COLAB_CLI_SOURCE = "google-colab-cli (keyring)"
KEYRING_TB_SERVICE = "turbobook-google-oauth"
KEYRING_TB_USER = "oauth_token"
WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
MAX_TEXT_BYTES, MAX_FRAME_BYTES, MAX_PNG_BYTES = 1024 * 1024, 8 * 1024 * 1024, 2 * 1024 * 1024
MAX_PNG_B64_BYTES = 4 * ((MAX_PNG_BYTES + 2) // 3)
MAX_EVALUE_BYTES, MAX_TB_LINE_BYTES, MAX_TB_LINES, MAX_STDIN_PROMPT_BYTES, MAX_WS_FRAGMENTS = 4096, 2048, 20, 4096, 1024
PROXY_REFRESH_MARGIN_SECS, MAX_EXPLORATIONS, EXPERIMENT_TIMEOUT = 300, 4, 120.0
_SQL_ERROR = "Colab supports DuckDB and SQLite with a runtime file path or :memory: only."
KERNEL_CREATE_TIMEOUT, KERNEL_CHANNEL_TIMEOUT, KERNEL_DELETE_TIMEOUT, KERNEL_CHECK_TIMEOUT = 30.0, 20.0, 8.0, 3.0
INTERRUPT_TIMEOUT, INTERRUPT_DRAIN_TIMEOUT, DELETE_POLL_TIMEOUT = 10.0, 12.0, 3.0

_URL_CRED_RE = re.compile(r"([A-Za-z][A-Za-z0-9+.-]*://[^/\s:@?#]+:)[^/\s@?#]+(@)")
_BEARER_RE = re.compile(r"(Bearer\s+)[A-Za-z0-9._\-+/=]+", re.IGNORECASE)
_QUERY_TOKEN_RE = re.compile(r"((?:colab-runtime-proxy-token|access_token|token)=)[^&\s\"']+", re.IGNORECASE)

def _colab_api_base(): return os.environ.get("TURBOBOOK_COLAB_API_BASE", DEFAULT_COLAB_API_BASE).rstrip("/")
def _drive_api_base(): return os.environ.get("TURBOBOOK_DRIVE_API_BASE", DEFAULT_DRIVE_API_BASE).rstrip("/")
def _oauth_token_url(): return os.environ.get("TURBOBOOK_OAUTH_TOKEN_URL", DEFAULT_OAUTH_TOKEN_URL)

def _scrub_text(text, extra_secrets = None):
    cleaned = _QUERY_TOKEN_RE.sub(r"\1[REDACTED]", _BEARER_RE.sub(r"\1[REDACTED]", _URL_CRED_RE.sub(r"\1[REDACTED]\2", text)))
    if extra_secrets:
        for s in sorted((x for x in extra_secrets if x and len(x) >= 4), key=len, reverse=True): cleaned = cleaned.replace(s, "[REDACTED]")
    return cleaned

_TRUNC_MARKER = "\n… [truncated]"
_TRUNC_MARKER_BYTES = len(_TRUNC_MARKER.encode("utf-8"))
_DEADLINE_MSG = "Colab operation timed out before deadline."
_TL, _sup, _up = threading.local(), contextlib.suppress, urllib.parse


def _deadline_epoch_s():
    raw = os.environ.get("TB_DEADLINE_EPOCH_MS", "").strip()
    if not raw: return None
    try: return int(raw) / 1000.0
    except ValueError: return None


def _has_deadline():
    return _deadline_epoch_s() is not None or getattr(_TL, "deadline", None) is not None


@contextlib.contextmanager
def _with_deadline(end):
    prev = getattr(_TL, "deadline", None)
    _TL.deadline = end if prev is None else min(prev, end)
    try: yield
    finally: _TL.deadline = prev


def _remaining_timeout(default_s, reserve_s = 1.0):
    rem = (dl - time.time() - reserve_s) if (dl := _deadline_epoch_s()) is not None else None
    if (loc := getattr(_TL, "deadline", None)) is not None:
        lrem = loc - time.monotonic()
        rem = lrem if rem is None else min(rem, lrem)
    if rem is None: return default_s
    if rem <= 0: raise TimeoutError(_DEADLINE_MSG)
    return min(default_s, rem)


def _pos_float(x, d):
    return float(x) if isinstance(x, (int, float)) and not isinstance(x, bool) and x > 0 else d


def _clamp_timeout(t, default_s):
    if isinstance(t, tuple) and len(t) == 2:
        rem = _remaining_timeout(default_s)
        return tuple(min(_pos_float(x, rem), rem) for x in t)
    return _remaining_timeout(_pos_float(t, default_s))


def _set_sock_timeout(obj, rem):
    with _sup(Exception):
        q, seen = [obj], set()
        while q:
            cur = q.pop()
            if cur is None or id(cur) in seen: continue
            seen.add(id(cur))
            if callable(getattr(cur, "settimeout", None)): cur.settimeout(rem)
            for a in ("_sock", "sock", "raw", "fp", "_fp", "_connection"):
                if (nxt := getattr(cur, a, None)) is not None: q.append(nxt)


def _is_timeout_err(err):
    seen, cur = set(), err
    while cur is not None and id(cur) not in seen:
        seen.add(id(cur))
        if isinstance(cur, TimeoutError) or "Timeout" in type(cur).__name__: return True
        nxt = cur.__cause__ or cur.__context__ or getattr(cur, "reason", None)
        if nxt is None and cur.args and isinstance(cur.args[0], BaseException): nxt = cur.args[0]
        cur = nxt if isinstance(nxt, BaseException) else None
    return False


def _check_complete(obj, data):
    fp = getattr(obj, "_fp", None)
    for rem in (getattr(obj, "length_remaining", None), getattr(obj, "length", None), getattr(fp, "length", None)):
        if isinstance(rem, int) and rem > 0:
            with _sup(Exception): obj.close()
            raise http.client.IncompleteRead(data, rem)
    ch = bool(getattr(obj, "chunked", False) or getattr(fp, "chunked", False))
    if ch and (getattr(obj, "chunk_left", None) is not None or getattr(fp, "chunk_left", None) is not None):
        with _sup(Exception): obj.close()
        raise http.client.IncompleteRead(data)
    if not ch and getattr(obj, "status", None) not in (204, 304) and getattr(obj, "_method", None) != "HEAD":
        g = getattr(getattr(obj, "headers", None), "get", None)
        cl = g("Content-Length") if callable(g) else None
        enc = str((g("Content-Encoding") if callable(g) else "") or "").strip().lower()
        if cl is not None and enc in ("", "identity"):
            with _sup(ValueError):
                if len(data) < (exp := int(str(cl).strip())):
                    with _sup(Exception): obj.close()
                    raise http.client.IncompleteRead(data, exp - len(data))


def _drain_resp(resp, default_s):
    if not _has_deadline(): return resp
    try:
        if getattr(resp, "_content", None) is False and not getattr(resp, "_content_consumed", False):
            raw = getattr(resp, "raw", None)
            if getattr(resp, "status_code", None) == 0 or raw is None:
                resp._content, resp._content_consumed = None, True
            else:
                chunks, use_r1 = [], callable(getattr(raw, "read1", None))
                it = None if use_r1 else resp.iter_content(chunk_size=16384)
                while True:
                    _set_sock_timeout(raw, _remaining_timeout(default_s))
                    if use_r1:
                        ch = raw.read1(16384, decode_content=True)
                        if not ch: break
                    else:
                        try: ch = next(it)
                        except StopIteration: break
                    if ch: chunks.append(ch)
                data = b"".join(chunks)
                _check_complete(raw, data)
                if use_r1:
                    with _sup(Exception): raw.release_conn()
                resp._content, resp._content_consumed = data, True
        _remaining_timeout(default_s)
        return resp
    except Exception as err:
        with _sup(Exception):
            if callable(getattr(resp, "close", None)): resp.close()
        if _is_timeout_err(err): raise TimeoutError(_DEADLINE_MSG) from err
        raise


def _read_deadline_body(resp, timeout, *, max_bytes = None):
    if not _has_deadline():
        data = resp.read() if max_bytes is None else resp.read(max_bytes)
        if max_bytes is None: _check_complete(resp, data)
        return data
    read1 = getattr(resp, "read1", None)
    try:
        if not callable(read1):
            _set_sock_timeout(resp, _remaining_timeout(timeout))
            data = resp.read() if max_bytes is None else resp.read(max_bytes)
        else:
            chunks, got = [], 0
            while max_bytes is None or got < max_bytes:
                _set_sock_timeout(resp, _remaining_timeout(timeout))
                ch = read1(16384 if max_bytes is None else min(16384, max_bytes - got))
                if not ch: break
                chunks.append(ch); got += len(ch)
            data = b"".join(chunks)
        if max_bytes is None: _check_complete(resp, data)
        _remaining_timeout(timeout)
        return data
    except Exception as err:
        with _sup(Exception): resp.close()
        if _is_timeout_err(err): raise TimeoutError(_DEADLINE_MSG) from err
        raise


def _wrap_deadline_session(session, default_s = 30.0):
    if session is None or getattr(session, "_tb_dl", False): return session
    orig_req, orig_send, orig_redir = getattr(session, "request", None), getattr(session, "send", None), getattr(session, "resolve_redirects", None)
    if not (callable(orig_req) or callable(orig_send)): return session
    session._tb_dl = True
    if callable(orig_req):
        def _req(method, url, *args, **kwargs):
            kwargs["timeout"] = _clamp_timeout(kwargs.get("timeout"), default_s)
            resp = orig_req(method, url, *args, **kwargs)
            if not callable(orig_send) and (cap := getattr(session, "_tb_cap", None)) is not None: cap.append(resp)
            return resp
        session.request = _req
    if callable(orig_redir):
        def _redir(resp, req, *args, **kwargs):
            if _has_deadline() and session.get_redirect_target(resp): _drain_resp(resp, default_s)
            yield from orig_redir(resp, req, *args, **kwargs)
        session.resolve_redirects = _redir
    if callable(orig_send):
        def _send(request, **kwargs):
            t = _clamp_timeout(kwargs.get("timeout"), default_s)
            kwargs["timeout"] = t
            if _has_deadline(): kwargs["stream"] = True
            try: resp = orig_send(request, **kwargs)
            except Exception as err:
                if _has_deadline() and _is_timeout_err(err): raise TimeoutError(_DEADLINE_MSG) from err
                raise
            resp = _drain_resp(resp, t[1] if isinstance(t, tuple) else t)
            if (cap := getattr(session, "_tb_cap", None)) is not None: cap.append(resp)
            return resp
        session.send = _send
    _wrap_deadline_session(getattr(session, "_auth_request_session", None), default_s)
    _wrap_deadline_session(getattr(getattr(session, "_auth_request", None), "session", None), default_s)
    return session


class _DeadlineTransport:
    def __init__(self, inner, default_s = 15.0):
        self._inner, self._default_s = inner, default_s
        _wrap_deadline_session(getattr(inner, "session", None), default_s)
    def __call__(self, *args, **kwargs):
        t = _clamp_timeout(kwargs.get("timeout"), self._default_s)
        kwargs["timeout"] = t
        if _has_deadline() and hasattr(self._inner, "session"): kwargs["stream"] = True
        try: resp = self._inner(*args, **kwargs)
        except Exception as err:
            if _has_deadline() and _is_timeout_err(err): raise TimeoutError(_DEADLINE_MSG) from err
            raise
        if _has_deadline(): _drain_resp(getattr(resp, "_response", resp), t[1] if isinstance(t, tuple) else t)
        return resp
    def __getattr__(self, name): return getattr(self._inner, name)


def _clip(text, limit=MAX_TEXT_BYTES):
    raw = text.encode("utf-8", errors="replace")
    if len(raw) <= limit: return text
    if limit <= _TRUNC_MARKER_BYTES: return raw[: max(limit, 0)].decode("utf-8", errors="ignore")
    return raw[: limit - _TRUNC_MARKER_BYTES].decode("utf-8", errors="ignore") + _TRUNC_MARKER

def _parse_iso_timestamp(value):
    if not value or not isinstance(value, str): return None
    try:
        dt = datetime.datetime.fromisoformat(value.replace("Z", "+00:00"))
        return (dt.replace(tzinfo=datetime.timezone.utc) if dt.tzinfo is None else dt).timestamp()
    except ValueError: return None

def _macos_keychain():
    if sys.platform != "darwin": return None
    try:
        import ctypes as ct
        sec = ct.CDLL("/System/Library/Frameworks/Security.framework/Security")
        cf = ct.CDLL("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")
        vp, u32, i32, cp, pv, pu = ct.c_void_p, ct.c_uint32, ct.c_int32, ct.c_char_p, ct.POINTER(ct.c_void_p), ct.POINTER(ct.c_uint32)
        for name, args in (("SecKeychainAddGenericPassword", [vp, u32, cp, u32, cp, u32, cp, pv]), ("SecKeychainFindGenericPassword", [vp, u32, cp, u32, cp, pu, pv, pv]), ("SecKeychainItemModifyAttributesAndData", [vp, vp, u32, cp]), ("SecKeychainItemDelete", [vp]), ("SecKeychainItemFreeContent", [vp, vp])):
            fn = getattr(sec, name); fn.argtypes, fn.restype = args, i32
        cf.CFRelease.argtypes, cf.CFRelease.restype = [vp], None
        return sec, cf
    except Exception: return None

def _secret_tool(*args, input_text=None, timeout=3):
    if not (sys.platform.startswith("linux") and shutil.which("secret-tool")): return None
    try: return subprocess.run(["secret-tool", *args], input=input_text, capture_output=True, text=True, timeout=timeout, check=False)
    except Exception: return None

def _read_keyring_secret(service, account):
    if sys.platform == "darwin":
        if (kc := _macos_keychain()) is None: return None
        try:
            import ctypes as ct
            sec, _cf = kc
            svc, acct, plen, pdata = service.encode(), account.encode(), ct.c_uint32(), ct.c_void_p()
            if sec.SecKeychainFindGenericPassword(None, len(svc), svc, len(acct), acct, ct.byref(plen), ct.byref(pdata), None) == 0:
                try:
                    if pdata.value and plen.value: return ct.string_at(pdata.value, plen.value).decode("utf-8", errors="replace").strip() or None
                finally:
                    if pdata.value: sec.SecKeychainItemFreeContent(None, pdata)
        except Exception: return None
        return None
    proc = _secret_tool("lookup", "service", service, "username", account)
    return proc.stdout.strip() if proc is not None and proc.returncode == 0 and proc.stdout.strip() else None

_KEYRING_LABEL_RE = re.compile(r"^[A-Za-z0-9._-]+$")

def _write_atomic_file(path, data, *, mode=0o600):
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = None
    try:
        for _ in range(16):
            cand = path.parent / f".{path.name}.{secrets.token_hex(8)}.tmp"
            try: fd = os.open(cand, os.O_WRONLY | os.O_CREAT | os.O_EXCL, mode)
            except FileExistsError: continue
            tmp_path = cand
            with os.fdopen(fd, "wb") as h: h.write(data); h.flush(); os.fsync(h.fileno())
            os.replace(tmp_path, path); tmp_path = None; return
        raise OSError("Could not create a temporary file")
    except BaseException:
        if tmp_path is not None:
            with _sup(OSError): os.unlink(tmp_path)
        raise

def _write_keyring_secret(service, account, secret):
    if not _KEYRING_LABEL_RE.fullmatch(service) or not _KEYRING_LABEL_RE.fullmatch(account): return False
    if sys.platform == "darwin":
        if (kc := _macos_keychain()) is None: return False
        try:
            import ctypes as ct
            sec, cf = kc
            svc, acct, raw = service.encode(), account.encode(), secret.encode()
            st = sec.SecKeychainAddGenericPassword(None, len(svc), svc, len(acct), acct, len(raw), raw, None)
            if st == 0: return True
            if st == -25299:
                item = ct.c_void_p()
                if sec.SecKeychainFindGenericPassword(None, len(svc), svc, len(acct), acct, None, None, ct.byref(item)) == 0 and item.value:
                    try: return sec.SecKeychainItemModifyAttributesAndData(item, None, len(raw), raw) == 0
                    finally: cf.CFRelease(item)
        except Exception: return False
        return False
    proc = _secret_tool("store", "--label=Turbobook Google OAuth", "service", service, "username", account, input_text=secret, timeout=5)
    return proc is not None and proc.returncode == 0

def _delete_keyring_secret(service, account):
    if sys.platform == "darwin":
        if (kc := _macos_keychain()) is None: return False
        try:
            import ctypes as ct
            sec, cf = kc
            svc, acct, item = service.encode(), account.encode(), ct.c_void_p()
            st = sec.SecKeychainFindGenericPassword(None, len(svc), svc, len(acct), acct, None, None, ct.byref(item))
            if st == -25300: return True
            if st == 0 and item.value:
                try: return sec.SecKeychainItemDelete(item) == 0
                finally: cf.CFRelease(item)
        except Exception: return False
        return False
    if sys.platform.startswith("linux") and shutil.which("secret-tool"):
        proc = _secret_tool("clear", "service", service, "username", account)
        if proc is None: return False
        if proc.returncode == 0: return True
        if proc.returncode == 1 and not (proc.stderr or "").strip():
            p = _secret_tool("lookup", "service", service, "username", account)
            return p is not None and p.returncode == 1 and not (p.stderr or "").strip() and not (p.stdout or "").strip()
        return False
    return True

def _save_custom_oauth_token(obj):
    encoded, token_file = json.dumps(obj), _config_dir() / "google-oauth-token.json"
    if _write_keyring_secret(KEYRING_TB_SERVICE, KEYRING_TB_USER, encoded):
        with _sup(OSError): token_file.unlink(missing_ok=True)
        return
    if not _delete_keyring_secret(KEYRING_TB_SERVICE, KEYRING_TB_USER):
        raise RuntimeError("Could not save Google OAuth credentials to the system keyring or remove an existing keyring entry, so sign-in was aborted to avoid retaining a previous Google account. Unlock your system keyring or delete the 'turbobook-google-oauth' entry and sign in again.")
    _write_atomic_file(token_file, encoded.encode("utf-8"), mode=0o600)

def _config_dir():
    return Path(ov) if (ov := os.environ.get("TURBOBOOK_CONFIG_DIR")) else Path.home() / ".config" / "turbobook"

def _read_oauth_file(path, source, *, required=False):
    try: return path.read_text(encoding="utf-8")
    except FileNotFoundError:
        if not required: return None
        raise RuntimeError(f"The configured {source} credential file is missing.") from None
    except (OSError, UnicodeError): raise RuntimeError(f"Cannot read the {source} credential file.") from None

def _parse_saved_oauth(raw, source, *, allow_plaintext=False):
    try: parsed = json.loads(raw)
    except json.JSONDecodeError:
        if allow_plaintext and len(raw) > 20 and not raw.startswith(("{", "[", '"')) and not any(c.isspace() for c in raw): return {"token": raw}
        raise RuntimeError(f"The saved {source} credential is invalid.") from None
    if not isinstance(parsed, dict): raise RuntimeError(f"The saved {source} credential is invalid.")
    return parsed

def _refresh_oauth_token(client_id, refresh_token, client_secret=None):
    form = {"client_id": client_id, "refresh_token": refresh_token, "grant_type": "refresh_token"}
    if client_secret: form["client_secret"] = client_secret
    req = urllib.request.Request(_oauth_token_url(), data=_up.urlencode(form).encode("utf-8"), headers={"Content-Type": "application/x-www-form-urlencoded"}, method="POST")
    with _urlopen(req, _remaining_timeout(15.0)) as resp:
        payload = json.loads(_read_deadline_body(resp, 15.0).decode("utf-8"))
    if not isinstance(payload, dict) or not isinstance(payload.get("access_token"), str) or not payload["access_token"]:
        raise RuntimeError("OAuth token refresh did not return access_token")
    payload["expiry"] = time.time() + int(payload.get("expires_in", 3600))
    return payload


def _extract_token_from_json(raw_obj, source_name, *, save_fn = None):
    token = raw_obj.get("access_token") or raw_obj.get("token")
    expiry_ts = float(raw_obj["expiry"]) if isinstance(raw_obj.get("expiry"), (int, float)) else (_parse_iso_timestamp(raw_obj["expiry"]) if isinstance(raw_obj.get("expiry"), str) else (float(raw_obj["expires_at"]) if isinstance(raw_obj.get("expires_at"), (int, float)) else None))
    if isinstance(token, str) and token and not (expiry_ts is not None and time.time() >= expiry_ts - 60):
        return token, {"source": source_name, "scopes": raw_obj.get("scopes") or raw_obj.get("scope") or [], "account": raw_obj.get("account") or raw_obj.get("email")}
    refresh_token, client_id, client_secret = raw_obj.get("refresh_token"), raw_obj.get("client_id"), raw_obj.get("client_secret")
    if refresh_token and client_id:
        try: refreshed = _refresh_oauth_token(str(client_id), str(refresh_token), client_secret)
        except TimeoutError: raise
        except (OSError, RuntimeError, ValueError):
            raise RuntimeError(f"Cannot refresh the saved {source_name} credential. Sign in again.") from None
        _remaining_timeout(15.0)
        updated = dict(raw_obj)
        updated["access_token"] = updated["token"] = refreshed["access_token"]
        updated["expiry"] = refreshed["expiry"]
        if refreshed.get("scope"): updated["scopes"] = str(refreshed["scope"]).split()
        if save_fn is not None:
            with _sup(OSError, RuntimeError): save_fn(updated)
        return str(refreshed["access_token"]), {"source": source_name, "scopes": updated.get("scopes") or [], "account": updated.get("account") or updated.get("email")}
    raise RuntimeError(f"The saved {source_name} credential has no usable access token. Sign in again.")


def _resolve_colab_cli_token():
    if google_colab is not None:
        try: raw = keyring.get_password(KEYRING_COLAB_CLI_SERVICE, KEYRING_COLAB_CLI_USER)
        except NoKeyringError: raw = None
        if raw is not None:
            parsed = _parse_saved_oauth(raw, COLAB_CLI_SOURCE)
            try: login = Credentials.from_authorized_user_info(parsed)
            except (TypeError, ValueError):
                raise RuntimeError("The saved Colab CLI credential is invalid. Sign in with `colab sessions`.") from None
            if not login.valid:
                _remaining_timeout(15.0)
                try: login.refresh(_DeadlineTransport(GoogleRequest()))
                except GoogleAuthError:
                    raise RuntimeError("Cannot refresh the saved Colab CLI credential. Sign in with `colab sessions`.") from None
                _remaining_timeout(15.0)
                keyring.set_password(KEYRING_COLAB_CLI_SERVICE, KEYRING_COLAB_CLI_USER, login.to_json())
            return login.token, {"source": COLAB_CLI_SOURCE, "scopes": login.scopes or [], "account": login.account}
    elif (raw := _read_keyring_secret(KEYRING_COLAB_CLI_SERVICE, KEYRING_COLAB_CLI_USER)) is not None:
        return _extract_token_from_json(
            _parse_saved_oauth(raw, COLAB_CLI_SOURCE, allow_plaintext=True), COLAB_CLI_SOURCE,
            save_fn=lambda upd: _write_keyring_secret(KEYRING_COLAB_CLI_SERVICE, KEYRING_COLAB_CLI_USER, json.dumps(upd)),
        )
    legacy_file = os.environ.get("TURBOBOOK_COLAB_CLI_TOKEN_FILE")
    legacy = Path(legacy_file) if legacy_file else Path.home() / ".config" / "colab-cli" / "token.json"
    source = "google-colab-cli (file)"
    raw = _read_oauth_file(legacy, source, required=bool(legacy_file))
    return None if raw is None else _extract_token_from_json(_parse_saved_oauth(raw, source), source)


def _resolve_custom_oauth_token():
    source = "turbobook-oauth"
    raw = _read_keyring_secret(KEYRING_TB_SERVICE, KEYRING_TB_USER) or _read_oauth_file(_config_dir() / "google-oauth-token.json", source)
    return None if raw is None else _extract_token_from_json(_parse_saved_oauth(raw, source), source, save_fn=_save_custom_oauth_token)

def _resolve_adc_token():
    adc_env, cloud_config = os.environ.get("GOOGLE_APPLICATION_CREDENTIALS"), os.environ.get("CLOUDSDK_CONFIG")
    path = Path(adc_env) if adc_env else (Path(cloud_config) if cloud_config else Path.home() / ".config" / "gcloud") / "application_default_credentials.json"
    source = "gcloud ADC"
    raw = _read_oauth_file(path, source, required=bool(adc_env))
    if raw is not None:
        parsed = _parse_saved_oauth(raw, source)
        if parsed.get("type") == "authorized_user": return _extract_token_from_json(parsed, source)
    if gcloud := shutil.which("gcloud"):
        commands = [(source, [gcloud, "auth", "application-default", "print-access-token"])]
        if raw is None: commands.append(("gcloud CLI", [gcloud, "auth", "print-access-token"]))
        for source_name, args in commands:
            try: proc = subprocess.run(args, capture_output=True, text=True, timeout=_remaining_timeout(6.0), check=False)
            except (OSError, subprocess.TimeoutExpired): continue
            token = proc.stdout.strip()
            if proc.returncode == 0 and token and "\n" not in token: return token, {"source": source_name, "scopes": [], "account": None}
    if raw is not None: raise RuntimeError("Cannot get an access token from the configured gcloud ADC credential.")
    return None

def resolve_access_token(explicit_token=None):
    if explicit_token is not None:
        if not isinstance(explicit_token, str) or not explicit_token.strip(): raise ValueError("An explicit Colab access token must be a nonempty string.")
        return explicit_token.strip(), {"source": "explicit", "scopes": [], "account": None}
    if env_token := os.environ.get("TURBOBOOK_COLAB_TOKEN", "").strip(): return env_token, {"source": "TURBOBOOK_COLAB_TOKEN", "scopes": [], "account": None}
    for resolver in (_resolve_custom_oauth_token, _resolve_colab_cli_token, _resolve_adc_token):
        if (found := resolver()) is not None: return found
    raise RuntimeError("No Google Colab credentials found. Sign in with `colab` (`uv tool install google-colab-cli && colab status`), `gcloud auth application-default login --scopes=openid,https://www.googleapis.com/auth/userinfo.email,https://www.googleapis.com/auth/colaboratory,https://www.googleapis.com/auth/drive`, or set TURBOBOOK_COLAB_TOKEN.")

def _load_custom_oauth_client():
    cfg = _config_dir() / "google-oauth.json"
    if not cfg.is_file(): return None
    data = json.loads(cfg.read_text(encoding="utf-8"))
    section = data.get("installed") or data.get("web") or data
    client_id = section.get("client_id")
    return (str(client_id), section.get("client_secret")) if client_id else None


def _run_pkce_oauth_login():
    _remaining_timeout(180.0)
    if (client := _load_custom_oauth_client()) is None:
        raise RuntimeError(f"Missing custom OAuth client JSON at {_config_dir() / 'google-oauth.json'}.")
    client_id, client_secret = client
    verifier = base64.urlsafe_b64encode(secrets.token_bytes(32)).rstrip(b"=").decode("ascii")
    challenge = base64.urlsafe_b64encode(hashlib.sha256(verifier.encode("ascii")).digest()).rstrip(b"=").decode("ascii")
    state, result_box, done = secrets.token_urlsafe(16), {"code": None, "error": None}, threading.Event()
    class _Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):  # noqa: N802
            p = _up.urlsplit(self.path)
            if p.path != "/callback": self.send_response(404); self.send_header("Content-Length", "0"); self.end_headers(); return
            if not done.is_set():
                qs = _up.parse_qs(p.query)
                if qs.get("state", [None])[0] != state: result_box["error"] = "OAuth state mismatch"
                elif "error" in qs: result_box["error"] = qs["error"][0]
                else: result_box["code"] = qs.get("code", [None])[0]
                done.set()
            body = b"<html><body><h3>Turbobook Google sign-in complete.</h3><p>You can close this tab.</p></body></html>"
            self.send_response(200); self.send_header("Content-Type", "text/html; charset=utf-8"); self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
        def log_message(self, format, *args): return  # noqa: A002
    server = http.server.HTTPServer(("127.0.0.1", 0), _Handler)
    redirect_uri = f"http://127.0.0.1:{server.server_address[1]}/callback"
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        auth_url = "https://accounts.google.com/o/oauth2/v2/auth?" + _up.urlencode({"client_id": client_id, "redirect_uri": redirect_uri, "response_type": "code", "scope": f"openid {EMAIL_SCOPE} {COLAB_SCOPE} {DRIVE_SCOPE}", "access_type": "offline", "prompt": "consent", "state": state, "code_challenge": challenge, "code_challenge_method": "S256"})
        wait_s = _remaining_timeout(180.0); webbrowser.open(auth_url)
        if not done.wait(timeout=wait_s): raise RuntimeError("Timed out waiting for Google OAuth sign-in in browser.")
    finally: server.shutdown(); server.server_close()
    if result_box["error"] or not result_box["code"]: raise RuntimeError(f"Google OAuth sign-in failed: {result_box['error'] or 'missing code'}")
    form = {"client_id": client_id, "code": result_box["code"], "code_verifier": verifier, "grant_type": "authorization_code", "redirect_uri": redirect_uri}
    if client_secret: form["client_secret"] = client_secret
    req = urllib.request.Request(_oauth_token_url(), data=_up.urlencode(form).encode(), headers={"Content-Type": "application/x-www-form-urlencoded"}, method="POST")
    with _urlopen(req, _remaining_timeout(15.0)) as resp: tok = json.loads(_read_deadline_body(resp, 15.0).decode("utf-8"))
    tok["client_id"] = client_id
    if client_secret: tok["client_secret"] = client_secret
    tok["expiry"], tok["scopes"] = time.time() + int(tok.get("expires_in", 3600)), str(tok.get("scope", "")).split()
    _remaining_timeout(15.0); _save_custom_oauth_token(tok)
    return {"authenticated": True, "source": "turbobook-oauth"}


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def http_error_302(self, req, fp, code, msg, headers): raise urllib.error.HTTPError(req.full_url, code, msg, headers, fp)
    http_error_301 = http_error_303 = http_error_307 = http_error_308 = http_error_302


class _DeadlineRedirect(urllib.request.HTTPRedirectHandler):
    def http_error_302(self, req, fp, code, msg, headers):
        if _has_deadline() and ("location" in headers or "uri" in headers):
            t = _pos_float(getattr(req, "timeout", None), 30.0)
            _read_deadline_body(fp, t); fp.close(); req.timeout = _remaining_timeout(t)
        return super().http_error_302(req, fp, code, msg, headers)
    http_error_301 = http_error_303 = http_error_307 = http_error_308 = http_error_302


_ORIG_URLOPEN = urllib.request.urlopen
_NO_REDIRECT_OPENER = urllib.request.build_opener(_NoRedirect())
_DEADLINE_OPENER = urllib.request.build_opener(_DeadlineRedirect())


def _urlopen(req, timeout, *, allow_redirects = True):
    if not allow_redirects: return _NO_REDIRECT_OPENER.open(req, timeout=timeout)
    return (_DEADLINE_OPENER.open if urllib.request.urlopen is _ORIG_URLOPEN else urllib.request.urlopen)(req, timeout=timeout)


class _HttpRequestError(RuntimeError):
    def __init__(self, message, status = None): super().__init__(message); self.status = status


def _http_err_msg(err, secrets, timeout = 15.0):
    detail = ""
    try:
        if _has_deadline(): detail = _read_deadline_body(err, timeout, max_bytes=512).decode("utf-8", errors="replace")[:512]
        else:
            with _sup(Exception): detail = err.read(512).decode("utf-8", errors="replace")[:512]
    except Exception as e:
        with _sup(Exception): err.close()
        if _has_deadline() and _is_timeout_err(e): raise TimeoutError(_DEADLINE_MSG) from None
    else:
        with _sup(Exception): err.close()
    return _scrub_text(f"HTTP {err.code} {err.reason}: {detail}".strip(), secrets)


def _http_json(method, url, *, headers = None, body = None, raw_bytes = None, timeout = 30.0, secrets_to_scrub = None, include_http_status = False, allow_redirects = True, include_nonempty = False):
    timeout, req_headers, data = _remaining_timeout(timeout), dict(headers or {}), raw_bytes
    if body is not None: data = json.dumps(body).encode("utf-8"); req_headers.setdefault("Content-Type", "application/json")
    req = urllib.request.Request(url, data=data, headers=req_headers, method=method)
    try:
        with _urlopen(req, timeout, allow_redirects=allow_redirects) as resp:
            payload, ctype = _read_deadline_body(resp, timeout), resp.headers.get("Content-Type", "")
            out = {} if not payload else (json.loads(payload.decode("utf-8")) if ("json" in ctype or payload.lstrip().startswith((b"{", b"["))) else payload)
            return (resp.status, out, bool(payload)) if include_nonempty else ((resp.status, out) if include_http_status else out)
    except urllib.error.HTTPError as err: raise _HttpRequestError(_http_err_msg(err, secrets_to_scrub, timeout), status=err.code) from None
    except Exception as err:
        if _has_deadline() and _is_timeout_err(err): raise TimeoutError(_DEADLINE_MSG) from None
        raise _HttpRequestError(_scrub_text(str(err), secrets_to_scrub)) from None


def _http_bytes(method, url, *, headers = None, timeout = 60.0, secrets_to_scrub = None):
    timeout = _remaining_timeout(timeout)
    try:
        with _urlopen(urllib.request.Request(url, headers=dict(headers or {}), method=method), timeout) as resp:
            return _read_deadline_body(resp, timeout)
    except urllib.error.HTTPError as err: raise RuntimeError(_http_err_msg(err, secrets_to_scrub, timeout)) from None
    except Exception as err:
        if _has_deadline() and _is_timeout_err(err): raise TimeoutError(_DEADLINE_MSG) from None
        raise RuntimeError(_scrub_text(str(err), secrets_to_scrub)) from None


class _WebSocketClient:
    def __init__(self, url, headers = None, timeout = 15.0):
        timeout, parsed = _remaining_timeout(timeout), _up.urlsplit(url)
        if parsed.scheme not in {"ws", "wss"}: raise ValueError(f"Unsupported WebSocket scheme: {parsed.scheme!r}")
        if not (host := parsed.hostname): raise ValueError("WebSocket URL missing host")
        port, path = parsed.port or (443 if parsed.scheme == "wss" else 80), (parsed.path or "/") + (f"?{parsed.query}" if parsed.query else "")
        raw_sock = socket.create_connection((host, port), timeout=timeout)
        if parsed.scheme == "wss":
            try: sock = ssl.create_default_context().wrap_socket(raw_sock, server_hostname=host)
            except BaseException: raw_sock.close(); raise
        else: sock = raw_sock
        sock.settimeout(timeout)
        ws_key = base64.b64encode(secrets.token_bytes(16)).decode("ascii")
        req_lines = [f"GET {path} HTTP/1.1", f"Host: {host if parsed.port is None else f'{host}:{port}'}", "Upgrade: websocket", "Connection: Upgrade", f"Sec-WebSocket-Key: {ws_key}", "Sec-WebSocket-Version: 13", *(f"{k}: {v}" for k, v in (headers or {}).items()), "\r\n"]
        sock.sendall("\r\n".join(req_lines).encode("utf-8"))
        rbuf = bytearray()
        while b"\r\n\r\n" not in rbuf:
            if not (chunk := sock.recv(4096)): sock.close(); raise RuntimeError("WebSocket handshake closed by server")
            rbuf.extend(chunk)
            if len(rbuf) > 65536: sock.close(); raise RuntimeError("WebSocket handshake header too large")
        hend = rbuf.index(b"\r\n\r\n")
        htext, self._leftover = bytes(rbuf[:hend]).decode("latin-1"), bytes(rbuf[hend + 4 :])
        if " 101 " not in (sline := htext.splitlines()[0]): sock.close(); raise RuntimeError(f"WebSocket upgrade failed: {sline}")
        exp = base64.b64encode(hashlib.sha1((ws_key + WS_GUID).encode("ascii")).digest()).decode("ascii")
        if {k.strip().lower(): v.strip() for ln in htext.splitlines()[1:] if ":" in ln for k, v in (ln.split(":", 1),)}.get("sec-websocket-accept") != exp:
            sock.close(); raise RuntimeError("Invalid Sec-WebSocket-Accept from server")
        sock.settimeout(None)
        self._sock, self._send_lock, self._closed = sock, threading.Lock(), False

    def _recv_exact(self, n):
        out = bytearray()
        if self._leftover: take = min(n, len(self._leftover)); out.extend(self._leftover[:take]); self._leftover = self._leftover[take:]
        while len(out) < n:
            if not (chunk := self._sock.recv(n - len(out))): raise EOFError("WebSocket connection closed")
            out.extend(chunk)
        return bytes(out)

    def _send_frame(self, opcode, payload):
        mkey, n, hdr = secrets.token_bytes(4), len(payload), bytearray([0x80 | (opcode & 0x0F)])
        if n < 126: hdr.append(0x80 | n)
        elif n < 65536: hdr.append(0x80 | 126); hdr.extend(struct.pack("!H", n))
        else: hdr.append(0x80 | 127); hdr.extend(struct.pack("!Q", n))
        hdr.extend(mkey)
        masked = bytes(b ^ mkey[i & 3] for i, b in enumerate(payload))
        with self._send_lock:
            if self._closed: raise RuntimeError("WebSocket is closed")
            self._sock.sendall(bytes(hdr) + masked)

    def send_text(self, text): self._send_frame(0x1, text.encode("utf-8"))

    def recv_text(self):
        frags, mop, tot, cnt = [], None, 0, 0
        while True:
            head = self._recv_exact(2)
            fin, op, masked, n = (head[0] & 0x80) != 0, head[0] & 0x0F, (head[1] & 0x80) != 0, head[1] & 0x7F
            if n == 126: n = struct.unpack("!H", self._recv_exact(2))[0]
            elif n == 127: n = struct.unpack("!Q", self._recv_exact(8))[0]
            if n > MAX_FRAME_BYTES: raise RuntimeError(f"WebSocket frame too large ({n} bytes)")
            mkey = self._recv_exact(4) if masked else b""
            pl = self._recv_exact(n) if n else b""
            if masked: pl = bytes(b ^ mkey[i & 3] for i, b in enumerate(pl))
            if op == 0x8:
                with _sup(Exception): self._send_frame(0x8, pl[:2])
                self.close(); return None
            if op == 0x9:
                with _sup(Exception): self._send_frame(0xA, pl)
                continue
            if op == 0xA: continue
            if op in (0x1, 0x2):
                if mop is not None: raise RuntimeError("Interleaved WebSocket data frame")
                mop, frags, tot, cnt = op, [pl], len(pl), 1
            elif op == 0x0:
                if mop is None: raise RuntimeError("Unexpected WebSocket continuation frame")
                cnt += 1; tot += len(pl)
                if cnt > MAX_WS_FRAGMENTS: raise RuntimeError(f"WebSocket message exceeded {MAX_WS_FRAGMENTS} fragments")
                if tot > MAX_FRAME_BYTES: raise RuntimeError(f"WebSocket message too large ({tot} bytes)")
                frags.append(pl)
            else: continue
            if fin: return b"".join(frags).decode("utf-8", errors="replace")

    def close(self):
        with self._send_lock:
            if self._closed: return
            self._closed = True
        with _sup(OSError): self._sock.shutdown(socket.SHUT_RDWR)
        with _sup(OSError): self._sock.close()


def _google_headers(access_token, api_base):
    headers = {"Authorization": f"Bearer {access_token}", "Accept": "application/json"}
    project = os.environ.get("GOOGLE_CLOUD_QUOTA_PROJECT")
    if project is not None and api_base in {DEFAULT_COLAB_API_BASE, DEFAULT_DRIVE_API_BASE}:
        if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9.:-]*", project):
            raise ValueError("GOOGLE_CLOUD_QUOTA_PROJECT must contain a Google Cloud project ID.")
        headers["X-Goog-User-Project"] = project
    return headers


def _colab_headers(access_token):
    return {**_google_headers(access_token, _colab_api_base()), "X-Colab-Client-Agent": "turbobook"}


def _proxy_headers(proxy_token):
    return {"X-Colab-Runtime-Proxy-Token": proxy_token, "X-Colab-Client-Agent": "turbobook", "Accept": "application/json"}


def api_auth_status(params):
    base = {
        "colab_cli_available": google_colab is not None or shutil.which("colab") is not None,
        "gcloud_available": shutil.which("gcloud") is not None,
        "custom_oauth_configured": _load_custom_oauth_client() is not None,
    }
    try:
        token, meta = resolve_access_token(params.get("token"))
        return {"authenticated": True, "source": meta.get("source"), "account": meta.get("account"), "scopes": meta.get("scopes") or [], **base, "token_present": bool(token)}
    except Exception as err:
        return {"authenticated": False, "source": None, "account": None, "scopes": [], **base, "error": str(err)}


def api_list_specs(params):
    token, client = _runtime_access(params)
    if client is not None:
        choices = (("VARIANT_CPU", (google_colab.Accelerator.NONE,)), ("VARIANT_GPU", colab_session.GPU_ACCELERATORS.values()), ("VARIANT_TPU", colab_session.TPU_ACCELERATORS.values()))
        return {"specs": [{"variant": v, "accelerator": d.value, "shape": s} for v, ds in choices for d in ds for s in _personal_shapes(d)]}
    data = _http_json("GET", f"{_colab_api_base()}/v1beta/runtimespecs", headers=_colab_headers(token), secrets_to_scrub=[token])
    if not isinstance(data, dict): raise ValueError("Invalid Colab runtime specifications response")
    if not isinstance(entries := data.get("runtimeSpecs", []), list): raise ValueError("Invalid list of Colab runtime specifications")
    specs = []
    for entry in entries:
        if not isinstance(entry, dict): raise ValueError("Invalid Colab runtime specification")
        if entry.get("eligible") is not True: continue
        if not isinstance(key := entry.get("key"), dict): raise ValueError("Eligible Colab runtime specification has no key")
        spec = {}
        for f in ("variant", "accelerator", "shape"):
            if not isinstance(val := key.get(f), str) or not val: raise ValueError(f"Eligible Colab runtime specification has an invalid {f}")
            spec[f] = val
        specs.append(spec)
    return {"specs": specs}

def _personal_shapes(device):
    return ("SHAPE_STANDARD", "SHAPE_HIGHMEM") if google_colab.resolve_assign_shape(device, high_mem=True).name == "HIGH_RAM" else ("SHAPE_STANDARD",)

def _runtime_access(params):
    token, meta = resolve_access_token(params.get("token"))
    if google_colab is not None and meta["source"] == COLAB_CLI_SOURCE and _colab_api_base() == DEFAULT_COLAB_API_BASE:
        _remaining_timeout(30.0)
        session = _wrap_deadline_session(AuthorizedSession(Credentials(token=token)))
        client = google_colab.Client(google_colab.Prod(), session)
        with _sup(Exception): client._tb_sess = session
        return token, client
    return token, None


def _cli_runtime(assignment, spec=None):
    if spec is None:
        v = assignment.variant.name
        spec = {"variant": "VARIANT_CPU" if v == "DEFAULT" else f"VARIANT_{v}", "accelerator": assignment.accelerator.value, "shape": "SHAPE_HIGHMEM" if assignment.machine_shape.name == "HIGH_RAM" else "SHAPE_STANDARD"}
    proxy = assignment.runtime_proxy_info
    return {"name": f"runtimes/{assignment.endpoint}", "runtimeSpec": spec, "connectionInfo": {"url": proxy.url, "token": proxy.token, "expireTime": proxy.expires_at().isoformat()}}

def _cli_assignment(client, name):
    for a in client.list_assignments():
        if f"runtimes/{a.endpoint}" == name: return a
    raise ValueError("This runtime is no longer in the signed-in Colab account.")

def api_list_runtimes(params):
    token, client = _runtime_access(params)
    if client is not None: return {"runtimes": [_sanitize_runtime(_cli_runtime(a)) for a in client.list_assignments()]}
    data = _http_json("GET", f"{_colab_api_base()}/v1beta/runtimes", headers=_colab_headers(token), secrets_to_scrub=[token])
    return {"runtimes": [_sanitize_runtime(rt) for rt in (data.get("runtimes") or [])]}

def _sanitize_runtime(rt):
    out = {"name": rt.get("name", ""), "runtimeSpec": rt.get("runtimeSpec") or {}, "version": rt.get("version")}
    if isinstance(conn := rt.get("connectionInfo"), dict):
        out["connectionInfo"] = {"url": conn.get("url", ""), "expireTime": conn.get("expireTime"), "hasToken": bool(conn.get("token"))}
    return out

def api_create_runtime(params):
    token, client = _runtime_access(params)
    variant, accelerator, shape = params.get("variant") or "VARIANT_CPU", params.get("accelerator") or "NONE", params.get("shape") or "SHAPE_STANDARD"
    body = {"runtimeSpec": {"variant": variant, "accelerator": accelerator, "shape": shape}}
    if params.get("version"): body["version"] = params["version"]
    if client is not None:
        if "version" in body: raise ValueError("The Colab CLI cannot select a runtime version.")
        variants = {"VARIANT_CPU": google_colab.Variant.DEFAULT, "VARIANT_GPU": google_colab.Variant.GPU, "VARIANT_TPU": google_colab.Variant.TPU}
        if variant not in variants or shape not in {"SHAPE_STANDARD", "SHAPE_HIGHMEM"}: raise ValueError("Invalid Colab runtime variant or shape.")
        if not isinstance(accelerator, str): raise ValueError("A Colab accelerator name must be a string.")
        try: acc = google_colab.Accelerator(accelerator.upper())
        except ValueError:
            supported = ", ".join(m.value for m in google_colab.Accelerator)
            raise ValueError(f"Accelerator {accelerator!r} is unavailable with the personal Colab CLI. Supported accelerators are {supported}.") from None
        assigned = client.assign(uuid.uuid4(), variants[variant], acc, google_colab.resolve_assign_shape(acc, high_mem=shape == "SHAPE_HIGHMEM"))
        return {"runtime": _sanitize_runtime(_cli_runtime(assigned, body["runtimeSpec"])), "created": True}
    status, data = _http_json("POST", f"{_colab_api_base()}/v1beta/runtimes", headers=_colab_headers(token), body=body, timeout=60.0, secrets_to_scrub=[token], include_http_status=True)
    return {"runtime": _sanitize_runtime(data) if isinstance(data, dict) else {}, "created": status == HTTPStatus.CREATED}

_RT_RE = re.compile(r"runtimes/[A-Za-z0-9._~:-]+")

def _valid_runtime_name(raw):
    if not isinstance(raw, str): raise ValueError("Invalid Colab runtime_name")
    name = raw[1:] if raw.startswith("/runtimes/") else raw
    if not name.startswith("runtimes/"): name = f"runtimes/{name}"
    if not _RT_RE.fullmatch(name) or name in ("runtimes/.", "runtimes/.."): raise ValueError(f"Invalid Colab runtime_name: {raw!r}")
    return name

def api_get_runtime(params, *, include_token=False, timeout=30.0):
    runtime_name = _valid_runtime_name(params.get("runtime_name"))
    token, client = _runtime_access(params)
    if client is not None: data = _cli_runtime(_cli_assignment(client, runtime_name))
    else:
        try: data = _http_json("GET", f"{_colab_api_base()}/v1beta/{runtime_name}", headers=_colab_headers(token), timeout=timeout, secrets_to_scrub=[token], allow_redirects=False)
        except _HttpRequestError as err:
            if not include_token: return {"found": False, "runtime_not_found": err.status == HTTPStatus.NOT_FOUND, "runtime_name": runtime_name, "error": str(err)}
            raise
    if include_token: return {"found": True, "runtime_name": runtime_name, "runtime": data, "personal": client is not None}
    return {"found": True, "runtime_name": runtime_name, "runtime": _sanitize_runtime(data)}


def _valid_cli_ep(ep):
    return isinstance(ep, str) and bool(ep) and _RT_RE.fullmatch(f"runtimes/{ep}") is not None and ep not in (".", "..")

def _valid_cli_list_resp(resps, n_items):
    if not resps or getattr(r := resps[-1], "status_code", None) != 200 or not isinstance(raw := getattr(r, "content", None), (bytes, bytearray)): return False
    try:
        txt = raw.decode("utf-8")
        if txt.startswith(")]}'\n"): txt = txt[5:]
        if not (txt := txt.strip()): return False
        body = json.loads(txt)
    except (UnicodeDecodeError, ValueError): return False
    if isinstance(body, dict):
        coll = body.get("assignments") if "assignments" in body else body.get("runtimes")
        return isinstance(coll, list) and len(coll) == n_items
    return isinstance(body, list) and len(body) == n_items and all(isinstance(x, dict) for x in body)

def _poll_deleted(runtime_name, check_gone):
    end = time.monotonic() + _remaining_timeout(DELETE_POLL_TIMEOUT)
    with _with_deadline(end):
        while (rem := end - time.monotonic()) > 0:
            try: gone = check_gone(rem)
            except TimeoutError:
                if (dl := _deadline_epoch_s()) is not None and dl - time.time() - 1.0 <= 0: raise
                break
            if gone:
                if time.monotonic() > end: break
                return {"deleted": runtime_name}
            if (rem := end - time.monotonic()) <= 0: break
            time.sleep(min(0.1, rem))
    raise RuntimeError(f"Colab did not confirm deletion of {runtime_name}; runtime may still be active.")

def api_delete_runtime(params):
    runtime_name = _valid_runtime_name(params.get("runtime_name"))
    token, client = _runtime_access(params)
    if client is not None:
        ep, sess = _cli_assignment(client, runtime_name).endpoint, getattr(client, "_tb_sess", None)
        client.unassign(ep)
        def _cli_gone(_t):
            cap = [] if getattr(sess, "_tb_dl", False) else None
            if cap is not None: sess._tb_cap = cap
            try: items = client.list_assignments()
            except TimeoutError: raise
            except Exception: return False
            finally:
                if cap is not None: sess._tb_cap = None
            return isinstance(items, (list, tuple)) and (cap is None or _valid_cli_list_resp(cap, len(items))) and all(_valid_cli_ep(getattr(a, "endpoint", None)) and a.endpoint != ep for a in items)
        return _poll_deleted(runtime_name, _cli_gone)
    status, data, has_body = _http_json("DELETE", f"{_colab_api_base()}/v1beta/{runtime_name}", headers=_colab_headers(token), secrets_to_scrub=[token], allow_redirects=False, include_nonempty=True)
    if status not in (HTTPStatus.OK, HTTPStatus.ACCEPTED, HTTPStatus.NO_CONTENT) or not isinstance(data, dict) or ("error" in data and data["error"] is not None):
        raise RuntimeError(f"Colab did not confirm deletion of {runtime_name}: deletion failed (HTTP {status}).")
    if status == HTTPStatus.ACCEPTED or has_body:
        return _poll_deleted(runtime_name, lambda t: api_get_runtime({"runtime_name": runtime_name, "token": token}, timeout=t).get("runtime_not_found") is True)
    return {"deleted": runtime_name}


_DRIVE_FIELDS = "id,name,modifiedTime,headRevisionId,webViewLink,mimeType,size"


def _with_drive_link(meta):
    if not meta.get("webViewLink") and meta.get("id"): meta["webViewLink"] = f"https://colab.research.google.com/drive/{meta['id']}"
    return meta

def _runtime_proxy_info(params):
    conn = api_get_runtime(params, include_token=True)["runtime"].get("connectionInfo") or {}
    base_url, proxy_token = str(conn.get("url") or "").rstrip("/"), str(conn.get("token") or "")
    if not base_url or not proxy_token: raise RuntimeError("Colab runtime did not return connectionInfo")
    return base_url, proxy_token

def api_upload_file(params):
    base_url, ptok = _runtime_proxy_info(params)
    remote, raw = str(params["remote_path"]).lstrip("/"), Path(params["local_path"]).read_bytes()
    _http_json("PUT", f"{base_url}/api/contents/{_up.quote(remote, safe='/')}", headers=_proxy_headers(ptok), body={"type": "file", "format": "base64", "content": base64.b64encode(raw).decode("ascii")}, timeout=120.0, secrets_to_scrub=[ptok])
    return {"remote_path": remote, "bytes": len(raw)}

def api_download_file(params):
    base_url, ptok = _runtime_proxy_info(params)
    remote, local = str(params["remote_path"]).lstrip("/"), Path(params["local_path"])
    raw = _http_bytes("GET", f"{base_url}/files/{_up.quote(remote, safe='/')}", headers=_proxy_headers(ptok), timeout=120.0, secrets_to_scrub=[ptok])
    _write_atomic_file(local, raw)
    return {"local_path": str(local), "bytes": len(raw)}

def api_drive_list(params):
    token, _ = resolve_access_token(params.get("token"))
    qt, limit = str(params.get("query") or "").strip(), int(params.get("limit") or 30)
    q = "(mimeType = 'application/vnd.google.colaboratory' or name contains '.ipynb') and trashed = false"
    if qt: q = f"({q}) and name contains '{qt.replace(chr(92), chr(92)*2).replace(chr(39), chr(92)+chr(39))}'"
    qs = _up.urlencode({"q": q, "orderBy": "modifiedTime desc", "pageSize": str(max(1, min(limit, 100))), "fields": f"files({_DRIVE_FIELDS})"})
    data = _http_json("GET", f"{_drive_api_base()}/drive/v3/files?{qs}", headers=_google_headers(token, _drive_api_base()), secrets_to_scrub=[token])
    return {"files": [_with_drive_link(f) for f in (data.get("files") or [])]}

def api_drive_get_meta(params):
    token, _ = resolve_access_token(params.get("token"))
    qs = _up.urlencode({"fields": _DRIVE_FIELDS})
    meta = _http_json("GET", f"{_drive_api_base()}/drive/v3/files/{_up.quote(str(params['file_id']), safe='')}?{qs}", headers=_google_headers(token, _drive_api_base()), secrets_to_scrub=[token])
    return {"file": _with_drive_link(meta)}

def api_drive_download(params):
    token, _ = resolve_access_token(params.get("token"))
    fid = str(params["file_id"])
    meta = api_drive_get_meta({"file_id": fid, "token": token})["file"]
    raw = _http_bytes("GET", f"{_drive_api_base()}/drive/v3/files/{_up.quote(fid, safe='')}?alt=media", headers=_google_headers(token, _drive_api_base()), timeout=60.0, secrets_to_scrub=[token])
    dest = Path(params["local_path"])
    _write_atomic_file(dest, raw)
    return {"file": meta, "local_path": str(dest), "sha256": hashlib.sha256(raw).hexdigest(), "bytes": len(raw)}

def api_drive_upload_update(params):
    token, _ = resolve_access_token(params.get("token"))
    fid, force = str(params["file_id"]), bool(params.get("force", False))
    exp_rev, exp_mod = params.get("expected_revision_id"), params.get("expected_modified_time")
    if not force and (exp_rev or exp_mod):
        rem = api_drive_get_meta({"file_id": fid, "token": token})["file"]
        r_rev, r_mod = rem.get("headRevisionId"), rem.get("modifiedTime")
        if not ((exp_rev and r_rev and r_rev == exp_rev) or (not (exp_rev and r_rev) and exp_mod and r_mod and r_mod == exp_mod)):
            return {"conflict": True, "remote": rem}
    raw = Path(params["local_path"]).read_bytes()
    qs = _up.urlencode({"uploadType": "media", "fields": _DRIVE_FIELDS})
    upd = _http_json("PATCH", f"{_drive_api_base()}/upload/drive/v3/files/{_up.quote(fid, safe='')}?{qs}", headers={**_google_headers(token, _drive_api_base()), "Content-Type": "application/json"}, raw_bytes=raw, timeout=60.0, secrets_to_scrub=[token])
    return {"conflict": False, "file": _with_drive_link(upd), "sha256": hashlib.sha256(raw).hexdigest(), "bytes": len(raw)}

def api_drive_create(params):
    token, _ = resolve_access_token(params.get("token"))
    local_path = Path(params["local_path"])
    name = str(params.get("name") or local_path.name)
    if not name.endswith(".ipynb"): name = f"{name}.ipynb"
    raw, meta = local_path.read_bytes(), {"name": name, "mimeType": "application/vnd.google.colaboratory"}
    if params.get("folder_id"): meta["parents"] = [str(params["folder_id"])]
    b = f"turbobook_{secrets.token_hex(12)}"
    body = b"".join([f"--{b}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n".encode(), json.dumps(meta).encode(), f"\r\n--{b}\r\nContent-Type: application/json\r\n\r\n".encode(), raw, f"\r\n--{b}--\r\n".encode()])
    qs = _up.urlencode({"uploadType": "multipart", "fields": _DRIVE_FIELDS})
    created = _http_json("POST", f"{_drive_api_base()}/upload/drive/v3/files?{qs}", headers={**_google_headers(token, _drive_api_base()), "Content-Type": f"multipart/related; boundary={b}"}, raw_bytes=body, timeout=60.0, secrets_to_scrub=[token])
    return {"file": _with_drive_link(created), "sha256": hashlib.sha256(raw).hexdigest(), "bytes": len(raw)}

def run_api_mode():
    try:
        req = json.loads(sys.stdin.read())
        action, params = req.get("action"), req.get("params") or {}
        dispatch = {"auth_status": api_auth_status, "auth_oauth_login": lambda _: _run_pkce_oauth_login(), "auth_logout": _api_auth_logout, "list_specs": api_list_specs, "list_runtimes": api_list_runtimes, "create_runtime": api_create_runtime, "get_runtime": api_get_runtime, "delete_runtime": api_delete_runtime, "upload_file": api_upload_file, "download_file": api_download_file, "drive_list": api_drive_list, "drive_get_meta": api_drive_get_meta, "drive_download": api_drive_download, "drive_upload_update": api_drive_upload_update, "drive_create": api_drive_create}
        if (handler := dispatch.get(action)) is None: raise ValueError(f"Unknown Colab API action: {action!r}")
        sys.stdout.write(json.dumps(_clean_json({"ok": True, "data": handler(params)}), ensure_ascii=False) + "\n")
    except Exception as err:
        sys.stdout.write(json.dumps(_clean_json({"ok": False, "error": _scrub_text(str(err))}), ensure_ascii=False) + "\n")
    sys.stdout.flush()
    return 0

def _api_auth_logout(_):
    deleted, token_file = _delete_keyring_secret(KEYRING_TB_SERVICE, KEYRING_TB_USER), _config_dir() / "google-oauth-token.json"
    if token_file.exists(): token_file.unlink()
    if not deleted: raise RuntimeError("Could not remove saved Google OAuth credentials from the system keyring.")
    return {"logged_out": True}


def _clean_json(v):
    if isinstance(v, str): return v.encode("utf-8", "replace").decode("utf-8")
    if isinstance(v, (list, tuple)): return [_clean_json(x) for x in v]
    if isinstance(v, dict): return {_clean_json(k) if isinstance(k, str) else k: _clean_json(x) for k, x in v.items()}
    return v

def _remote_isolated(code, with_ns=False):
    ns = ",'_ns':__import__('builtins').globals()" if with_ns else ""
    return f"__import__('builtins').exec({code!r},{{'__builtins__':__import__('builtins'){ns}}})"

_REMOTE_INFO_CODE = _remote_isolated(
    'import json as _j,os as _o,resource as _r,sys as _s\n'
    '_m=_r.getrusage(_r.RUSAGE_SELF).ru_maxrss*(1024 if _s.platform.startswith("linux") else 1)\n'
    'print("__TB_INFO__"+_j.dumps({"pid":_o.getpid(),"python_version":f"{_s.version_info.major}.{_s.version_info.minor}.{_s.version_info.micro}","rss_bytes":int(_m)}))'
)

_REMOTE_VARS_CODE = _remote_isolated(r"""import json as _j,reprlib as _rl,types as _t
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
 _sh,_cs=None,[]
 try:
  if hasattr(_v,"shape") and isinstance(_v.shape,tuple): _sh=_u(f"({', '.join(str(x) for x in _v.shape)})")
  elif isinstance(_v,(list,tuple,dict,set)): _sh=f"({len(_v)},)"
 except Exception: pass
 try:
  if hasattr(_v,"schema") and hasattr(_v.schema,"items"): _cs=[[_u(c),_u(d)] for c,d in list(_v.schema.items())[:32]]
  elif hasattr(_v,"dtypes") and hasattr(_v,"columns"): _cs=[[_u(c),_u(d)] for c,d in zip(list(_v.columns)[:32],list(_v.dtypes)[:32])]
 except Exception: pass
 try: _pv=_u(" ".join(_rp.repr(_v).splitlines())[:160])
 except Exception: _pv=f"<{_ty}>"
 _e={"name":_u(_k),"type_name":_ty,"module":_mod,"shape":_sh,"preview":_pv,"columns":_cs}
 try: _j.dumps(_e,allow_nan=False); _out.append(_e)
 except Exception: _out.append({"name":_u(_k),"type_name":_ty,"module":None,"shape":None,"preview":f"<{_ty}>","columns":[]})
 if len(_out)>=200: break
print("\n__TB_VARS__"+_j.dumps(_out,allow_nan=False),flush=True)""", with_ns=True)

def _reject_json_const(tok): raise ValueError(f"Non-finite JSON constant: {tok}")

def _valid_var_entry(e):
    if not isinstance(e, dict): return None
    nm, ty, mod, sh, pv, sz, cs = e.get("name"), e.get("type_name"), e.get("module"), e.get("shape"), e.get("preview", ""), e.get("size_bytes"), e.get("columns", [])
    if not (isinstance(nm, str) and nm and isinstance(ty, str) and isinstance(pv, str)): return None
    if (mod is not None and not isinstance(mod, str)) or (sh is not None and not isinstance(sh, str)): return None
    if sz is not None and (isinstance(sz, bool) or not isinstance(sz, int) or sz < 0 or sz >= 1 << 64): return None
    cs = [] if cs is None else cs
    if not isinstance(cs, list) or any(not isinstance(c, list) or len(c) != 2 or not isinstance(c[0], str) or not isinstance(c[1], str) for c in cs): return None
    out = _clean_json({"name": nm, "type_name": ty, "module": mod, "shape": sh, "preview": pv, "columns": cs})
    if sz is not None: out["size_bytes"] = sz
    return out

_REMOTE_SQL_HELPERS = r"""import contextlib as _cl,datetime as _dt,decimal as _dec,json as _j,math as _m,numbers as _num,os as _os,sqlite3 as _sq,sys as _sys,urllib.parse as _up
def _sql_st(s):
 i,n=0,len(s)
 while i<n:
  c=s[i]
  if c.isspace(): i+=1
  elif c=="-" and i+1<n and s[i+1]=="-":
   j=s.find("\n",i+2)
   if j<0: return 1
   i=j+1
  elif c=="/" and i+1<n and s[i+1]=="*":
   j=s.find("*/",i+2)
   if j<0: return 3
   i=j+2
  else: return 2
 return 0
def _split_sq(s):
 out,n,i,st,tok,trig,dep,dot,bs=[],len(s),0,0,False,0,0,False,False
 while i<n:
  c=s[i]
  if c.isspace(): i+=1
  elif c=="-" and i+1<n and s[i+1]=="-": j=s.find("\n",i+2); i=n if j<0 else j+1
  elif c=="/" and i+1<n and s[i+1]=="*":
   j=s.find("*/",i+2)
   if j<0: tok,i=True,n
   else: i=j+2
  elif c in ("'",'"',"`"):
   tok,dot,bs=True,False,False
   if trig in (0,1,2,5,6): trig=-1
   i+=1
   while i<n:
    j=s.find(c,i)
    if j<0: i=n; break
    i=j+2 if j+1<n and s[j+1]==c else j+1
    if i==j+1: break
  elif c=="[":
   tok,dot,bs=True,False,False
   if trig in (0,1,2,5,6): trig=-1
   j=s.find("]",i+1); i=n if j<0 else j+1
  elif c==";":
   dot=False
   if tok:
    if dep==0:
     if _sq.complete_statement(s[st:i+1]): out.append(s[st:i].strip()); st,tok,trig,dep,bs=i+1,False,0,0,False
     elif trig==4: dep,bs=1,True
    elif trig==4: dep,bs=1,True
   else: st,trig,dep,bs=i+1,0,0,False
   i+=1
  elif c.isalpha() or c=="_":
   j=i+1
   while j<n and (s[j].isalnum() or s[j] in "_$"): j+=1
   w,tok=s[i:j].upper(),True
   if not dot:
    if trig==0: trig=1 if w=="CREATE" else (5 if w=="EXPLAIN" else -1)
    elif trig==5: trig=6 if w=="QUERY" else (1 if w=="CREATE" else -1)
    elif trig==6: trig=0 if w=="PLAN" else -1
    elif trig==1: trig=3 if w=="TRIGGER" else (2 if w in ("TEMP","TEMPORARY") else -1)
    elif trig==2: trig=3 if w=="TRIGGER" else -1
    elif trig==3 and w=="BEGIN": trig,dep,bs=4,1,True
    elif trig==4:
     if w=="CASE": dep+=1
     elif w=="END":
      if dep>1: dep-=1
      elif dep==1 and bs: dep=0
     bs=False
   else: bs=False
   dot,i=False,j
  elif c.isdigit():
   tok,dot,bs=True,False,False
   if trig in (0,1,2,5,6): trig=-1
   j=i+1
   while j<n and (s[j].isalnum() or s[j]=="_"): j+=1
   i=j
  else:
   tok,dot,bs=True,c==".",False
   if trig in (0,1,2,5,6): trig=-1
   i+=1
 if tok and st<n: out.append(s[st:].strip())
 return out
def _infer_t(cols,rows):
 out,smp=[],rows[:100]
 for i in range(len(cols)):
  s=set()
  for r in smp:
   v=r[i] if i<len(r) else None
   if v is None: continue
   s.add("boolean" if isinstance(v,bool) else "integer" if isinstance(v,int) else "real" if isinstance(v,float) else "blob" if isinstance(v,(bytes,bytearray,memoryview)) else "timestamp" if isinstance(v,(_dt.date,_dt.datetime)) else "text")
  out.append("null" if not s else next(iter(s)) if len(s)==1 else "real" if s=={"integer","real"} else "text")
 return out
def _clip_s(t,lim):
 e=t[:lim].encode("utf-8",errors="replace")
 if len(t)>lim or len(e)>lim: return e[:max(lim-3,0)].decode("utf-8",errors="ignore")+"…",True
 return e.decode("utf-8"),False
def _enc_s(v): return _j.dumps(v,ensure_ascii=False,separators=(",",":"),allow_nan=False).encode("utf-8",errors="replace")
def _scalar_s(v):
 pd=_sys.modules.get("pandas")
 if v is None or v is getattr(pd,"NA",None) or v is getattr(pd,"NaT",None): return None,False
 np=_sys.modules.get("numpy")
 if isinstance(v,bool) or isinstance(v,getattr(np,"bool_",())): return bool(v),False
 if isinstance(v,_num.Integral):
  iv=int(v)
  if -(2**53-1)<=iv<=2**53-1: return iv,False
  return _clip_s(str(iv),1024) if iv.bit_length()<=4096 else (("-…" if iv<0 else "…"),True)
 if isinstance(v,_num.Real): fv=float(v); return (fv if _m.isfinite(fv) else None),False
 if isinstance(v,_dec.Decimal): return _clip_s(str(v),1024)
 if isinstance(v,(_dt.date,_dt.time)): return _clip_s(v.isoformat(),1024)
 if isinstance(v,(bytes,bytearray,memoryview)): raw=bytes(v); c=raw[:256]; t,tr=_clip_s(repr(c),1024); return t,tr or len(raw)>len(c)
 return _clip_s(v if isinstance(v,str) else repr(v),1024)
def _table_s(tot,ncols,names,types,rows,exact=True):
 cols=[{"name":_clip_s(str(n),256)[0],"dtype":_clip_s(str(t),128)[0]} for n,t in zip(names[:32],types[:32])]
 vals=[]
 p={"total_rows":tot,"total_columns":ncols,"columns":cols,"rows":vals,"omitted_rows":tot,"omitted_columns":max(0,ncols-len(cols)),"truncated_values":0,"row_count_exact":exact,"has_more":not exact}
 av=256*1024-len(_enc_s(p))-32
 for r in rows[:100]:
  sc=[_scalar_s(v) for v in r[:32]]; cv=[v for v,_ in sc]; av-=len(_enc_s(cv))+1
  if av<0: break
  vals.append(cv); p["truncated_values"]+=sum(tr for _,tr in sc)
 p["omitted_rows"]=max(0,tot-len(vals))
 rl=f"{tot:,}" if exact else f"{len(vals):,}+"
 tr=[f"{rl} rows × {ncols:,} columns"," | ".join(_clip_s(c["name"],24)[0] for c in cols[:8])]
 tr.extend(" | ".join(_clip_s("null" if v is None else str(v),24)[0] for v in r[:8]) for r in vals[:8])
 if not exact or tot>8 or ncols>8 or p["truncated_values"]: tr.append("… (preview)")
 return "\n".join(tr),_enc_s(p).decode("utf-8")
def _ns_dfs(ns):
 ts=tuple(t for t in (getattr(_sys.modules.get(l),c,None) for l,c in (("pandas","DataFrame"),("polars","DataFrame"),("pyarrow","Table"))) if t is not None)
 return {k:v for k,v in list(ns.items()) if k.isidentifier() and not k.startswith("_") and isinstance(v,ts)}
def _ddb_tx(c):
 if not (callable(getattr(c,"extract_statements",None)) and callable(getattr(c,"rollback",None))): return False
 try: r1,r2=c.execute("SELECT txid_current()").fetchall(),c.execute("SELECT txid_current()").fetchall(); return len(r1)==1 and len(r2)==1 and r1[0][0]==r2[0][0]
 except Exception as e: m=str(e).lower(); return "transaction" in m or "aborted" in m
def _ddb_views(c):
 if not (callable(getattr(c,"extract_statements",None)) and callable(getattr(c,"rollback",None))): return None
 try: return {str(r[0]) for r in c.execute("SELECT view_name FROM duckdb_views() WHERE database_name='temp' AND schema_name='main'").fetchall()}
 except Exception: return None
def _reconcile_ddb(c,ns,clear_all=False):
 rm=ns.setdefault("__turbobook_duckdb_reg__",{})
 if not (reg:=rm.get(id(c))): return
 in_tx,keep=_ddb_tx(c),set() if clear_all or ns is None else set(_ns_dfs(ns))
 rem,unreg=set(reg),set()
 for k in list(rem):
  if k in keep: continue
  with _cl.suppress(Exception): c.unregister(k); unreg.add(k)
 if unreg and not in_tx:
  vs=_ddb_views(c)
  for k in unreg:
   if vs is None or k not in vs: rem.discard(k)
 if rem: rm[id(c)]=rem
 else: rm.pop(id(c),None)
def _sync_ddb(conn,ns,track):
 rm,cur=ns.setdefault("__turbobook_duckdb_reg__",{}),_ns_dfs(ns)
 if not track:
  for k,v in cur.items():
   with _cl.suppress(Exception): conn.register(k,v)
  return
 reg,in_tx=set(rm.get(id(conn),())),_ddb_tx(conn)
 unreg,uerr,rerr=set(),{},{}
 for k in list(reg):
  try: conn.unregister(k); unreg.add(k)
  except Exception as e: uerr[k]=e
 if unreg and not in_tx:
  vs=_ddb_views(conn)
  for k in unreg:
   if vs is None or k not in vs: reg.discard(k)
   else: uerr[k]=RuntimeError("view remained registered in DuckDB catalog")
 for k,v in cur.items():
  try: conn.register(k,v); reg.add(k); uerr.pop(k,None)
  except Exception as e: rerr[k]=e
 if reg: rm[id(conn)]=reg
 else: rm.pop(id(conn),None)
 if uerr: bad=next(iter(uerr)); det=rerr.get(bad) or uerr[bad]; raise RuntimeError(f"Failed to synchronize DuckDB DataFrame view {bad!r}: {det}") from det
_SQL_KW=frozenset("add all alter analyse analyze and anti any array as asc asof asymmetric at authorization autoincrement between binary both by case cast check collate collation column commit concurrently constraint create cross default deferrable delete desc describe distinct do drop else end escape except exists false fetch for foreign freeze from full glob group having ilike in index initially inner insert intersect into is isnull join lambda lateral leading left like limit natural not nothing notnull null offset on only or order outer overlaps pivot pivot_longer pivot_wider placing positional primary qualify references returning right select semi set show similar some summarize symmetric table tablesample then to trailing transaction true union unique unpack unpivot update using values variadic verbose when where window with".split())
def _plain_id(s): return bool(s) and s[0].isascii() and (s[0].isalpha() or s[0]=="_") and all(c.isascii() and (c.isalnum() or c=="_") for c in s) and s.lower() not in _SQL_KW
def _q_id(s): return '"'+s.replace('"','""')+'"'
def _fmt_tbl(parts): return ".".join(p if _plain_id(p) else _q_id(p) for p in parts)
def _open_sql(kind,path,ns,*,cid=":memory:",create=True,readonly=False):
 conns=ns.setdefault("__turbobook_sql_conns__",{})
 if path==":memory:":
  key=(kind,cid); c=conns.get(key)
  if c is None and create:
   if kind=="sqlite": c=_sq.connect(":memory:")
   else: import duckdb as _d; c=_d.connect(":memory:")
   conns[key]=c
  return c,False
 if readonly and not _os.path.exists(path): return None,False
 if kind=="sqlite": return (_sq.connect("file:"+_up.quote(path,safe="/")+"?mode=ro",uri=True) if readonly else _sq.connect(path)),True
 import duckdb as _d
 return (_d.connect(path,read_only=True) if readonly else _d.connect(path)),True""".strip()


_JSON_MIMES = frozenset(("application/json", "application/vnd.turbobook.table+json", "application/vnd.turbobook.chart+json"))

def _jupyter_output_to_turbobook(msg_type, content, secrets_to_scrub):
    if msg_type == "stream":
        name = content.get("name", "stdout")
        name = name if name in ("stdout", "stderr") else "stdout"
        return {"type": name, "name": name, "text": _clip(_scrub_text(str(content.get("text", "")), secrets_to_scrub))}
    if msg_type in ("execute_result", "display_data"):
        data, notes = {}, []
        for mime, val in (content.get("data") or {}).items():
            if isinstance(val, list) and all(isinstance(x, str) for x in val): val = "".join(val)
            if mime == "image/png":
                if not isinstance(val, str): continue
                pl = val.replace("\r", "").replace("\n", "")
                pad = 2 if pl.endswith("==") else (1 if pl.endswith("=") else 0)
                dlen = (len(pl) // 4) * 3 - pad if len(pl) % 4 == 0 else (len(pl.rstrip("=")) * 3) // 4
                if len(pl.encode("ascii", errors="ignore")) > MAX_PNG_B64_BYTES or dlen > MAX_PNG_BYTES: notes.append("[PNG omitted: exceeds 2 MiB limit]"); continue
                data[mime] = pl; continue
            if mime in _JSON_MIMES:
                try: pl = val if isinstance(val, str) else json.dumps(val, ensure_ascii=False, separators=(",", ":"), allow_nan=False)
                except (TypeError, ValueError): continue
                sc = _scrub_text(pl, secrets_to_scrub)
                if len(sc.encode("utf-8", errors="replace")) > MAX_TEXT_BYTES: notes.append(f"[{mime} omitted: exceeds size limit]"); continue
                data[mime] = sc; continue
            data[mime] = _clip(_scrub_text(val if isinstance(val, str) else json.dumps(val, ensure_ascii=False, default=str), secrets_to_scrub))
        if notes: data["text/plain"] = _clip((data.get("text/plain", "") + "\n" + "\n".join(notes)).lstrip("\n"))
        res = {"type": msg_type, "text": data.get("text/plain"), "data": data}
        while len(json.dumps(res, separators=(",", ":")).encode("utf-8", errors="replace")) > MAX_FRAME_BYTES - 4096:
            if not (drop := [k for k in data if k != "text/plain"]):
                data["text/plain"] = res["text"] = _clip(data.get("text/plain", ""), MAX_EVALUE_BYTES); break
            big = max(drop, key=lambda k: len(data[k])); del data[big]
            data["text/plain"] = res["text"] = _clip((data.get("text/plain", "") + f"\n[{big} omitted: frame exceeds 8 MiB limit]").lstrip("\n"))
        return res
    if msg_type == "error":
        en = _clip(_scrub_text(str(content.get("ename", "Error")), secrets_to_scrub), 256)
        ev = _clip(_scrub_text(str(content.get("evalue", "")), secrets_to_scrub), MAX_EVALUE_BYTES)
        tb = [_clip(_scrub_text(str(ln), secrets_to_scrub), MAX_TB_LINE_BYTES) for ln in list(content.get("traceback") or [])[-MAX_TB_LINES:]]
        return {"type": "error", "ename": en, "evalue": ev, "text": f"{en}: {ev}" if ev else en, "traceback": tb}
    return None


class _ProxyConnection(NamedTuple):
    url: str; token: str; expire_ts: float | None

def _colab_connection(spec):
    if spec is None: return {"type": "duckdb", "path": ":memory:", "id": ":memory:"}
    if type(spec) is not dict or spec.keys() - {"type", "path", "name"} or spec.get("type") not in ("duckdb", "sqlite"): raise ValueError(_SQL_ERROR)
    path, name = spec.get("path", ":memory:"), spec.get("name")
    if type(path) is not str or not path or (path != ":memory:" and re.search(r"[:?#@\x00]", path)) or (name is not None and type(name) is not str): raise ValueError(_SQL_ERROR)
    return {"type": spec["type"], "path": path, "id": hashlib.sha256(name.encode("utf-8")).hexdigest()[:24] if name else ":memory:"}

def _preview_sql_for_table(entry, limit = 50):
    q = lambda s: '"' + s.replace('"', '""') + '"'
    if isinstance(tbl := entry.get("table"), str) and tbl:
        return f"SELECT * FROM {'.'.join(q(p) for p in (entry.get('catalog'), entry.get('schema'), tbl) if isinstance(p, str) and p)} LIMIT {limit}"
    return f"SELECT * FROM {q(str(entry.get('name') or ''))} LIMIT {limit}"


class _ColabKernelBridge:
    def __init__(self, connection, snapshot_codec = "", *, exploration = False, chart_formatter = ""):
        self.connection, self.events, self.session_id, self.ws = connection, queue.Queue(), uuid.uuid4().hex, None
        self.access_token = self.runtime_name = self.kernel_id = ""
        self._conn_lock, self._conn_state, self.stop_event = threading.Lock(), [_ProxyConnection("", "", None)], threading.Event()
        self._lock, self._kernel_op_lock, self._cleanup_lock = threading.Lock(), threading.Lock(), threading.Lock()
        self._interrupt_cv, self._inflight_interrupts = threading.Condition(self._lock), 0
        self._drain_interrupt = self._interrupt_unconfirmed = self._active_sent = self._active_idle = self._active_saw_error = False
        self._active_run = self._active_msg_id = self._stdin_waiting_run = self._active_reply = self._last_rss = self.active_exploration = None
        self._pending_interrupts, self._active_done, self._active_outcome, self._pending_rpc = set(), threading.Event(), "succeeded", {}
        self.snapshot_codec, self.chart_formatter, self.exploration = snapshot_codec, chart_formatter, exploration
        self.personal = self.branch = self._unconfirmed_exploration_creation = False
        self._kernel_creation_done, self._exploration_kernels, self.explorations = threading.Event(), set(), {}
        self.exploration_enabled = bool(snapshot_codec) and os.environ.get("TURBOBOOK_COLAB_EXPLORE") == "1"

    def _proxy_conn(self):
        with self._conn_lock: return self._conn_state[0]
    def _set_proxy_conn(self, url, token, expire_ts):
        with self._conn_lock: self._conn_state[0] = _ProxyConnection(url, token, expire_ts)
    @property
    def proxy_url(self): return self._proxy_conn().url
    @proxy_url.setter
    def proxy_url(self, v):
        with self._conn_lock: c = self._conn_state[0]; self._conn_state[0] = _ProxyConnection(v, c.token, c.expire_ts)
    @property
    def proxy_token(self): return self._proxy_conn().token
    @proxy_token.setter
    def proxy_token(self, v):
        with self._conn_lock: c = self._conn_state[0]; self._conn_state[0] = _ProxyConnection(c.url, v, c.expire_ts)
    @property
    def proxy_expire_ts(self): return self._proxy_conn().expire_ts
    @proxy_expire_ts.setter
    def proxy_expire_ts(self, v):
        with self._conn_lock: c = self._conn_state[0]; self._conn_state[0] = _ProxyConnection(c.url, c.token, v)

    def _secrets(self, proxy_token = None):
        return [s for s in (self.access_token, self._proxy_conn().token if proxy_token is None else proxy_token) if s]

    def _encode_event_frame(self, item):
        enc = lambda o: json.dumps(_clean_json(o), ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode("utf-8") + b"\n"
        try:
            if len(frame := enc(item)) <= MAX_FRAME_BYTES: return frame
            reason = f"Event exceeded the {MAX_FRAME_BYTES // (1024 * 1024)} MiB frame limit."
        except (TypeError, ValueError) as err: reason = f"Event serialization failed: {err}"
        ev = item.get("event")
        if ev == "stdin_request" and "run" in item:
            return enc({"event": ev, "run": item["run"], "prompt": _clip(str(item.get("prompt", "")), 256), "password": bool(item.get("password", False))})
        if ev == "output" and "run" in item:
            return enc({"event": ev, "run": item["run"], "output": {"type": "error", "text": _clip(_scrub_text(reason, self._secrets()), 1024)}})
        if ev == "variables" and "request_id" in item:
            return enc({"event": ev, "request_id": item["request_id"], "variables": []})
        logging.getLogger(__name__).warning("Dropped unserializable Colab event: %s", reason)
        return None

    def _writer_loop(self):
        try:
            while (item := self.events.get()) is not None:
                if (frame := self._encode_event_frame(item)) is not None: self.connection.sendall(frame)
        except OSError: return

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
        conn = self._proxy_conn()
        resp = _http_json("POST", f"{conn.url}/api/kernels", headers=_proxy_headers(conn.token), body={"name": "python3"}, timeout=KERNEL_CREATE_TIMEOUT, secrets_to_scrub=self._secrets(conn.token))
        kid = resp.get("id") if isinstance(resp, dict) else None
        if not isinstance(kid, str) or not kid: raise _HttpRequestError("Colab Jupyter proxy did not return a kernel ID")
        self.kernel_id = kid

    def _open_kernel_and_ws(self, *, restart=False):
        if self.kernel_id and restart:
            conn = self._proxy_conn()
            try: _http_json("POST", f"{conn.url}/api/kernels/{_up.quote(self.kernel_id, safe='')}/restart", headers=_proxy_headers(conn.token), timeout=20.0, secrets_to_scrub=self._secrets(conn.token))
            except Exception: self.kernel_id = ""
        if not self.kernel_id: self._create_kernel()
        def _dial_ws():
            conn = self._proxy_conn()
            parsed = _up.urlsplit(conn.url)
            ws_scheme = "wss" if parsed.scheme == "https" else "ws"
            qs = _up.urlencode({"session_id": self.session_id, "colab-runtime-proxy-token": conn.token, "colab-client-agent": "turbobook"})
            return _WebSocketClient(f"{ws_scheme}://{parsed.netloc}{parsed.path.rstrip('/')}/api/kernels/{_up.quote(self.kernel_id, safe='')}/channels?{qs}", headers=_proxy_headers(conn.token), timeout=KERNEL_CHANNEL_TIMEOUT)
        try: self.ws = _dial_ws()
        except Exception as err:
            if (isinstance(err, TimeoutError) and _deadline_epoch_s() is not None) or restart or self.exploration or self.branch: raise
            self._create_kernel(); self.ws = _dial_ws()

    def _send_jupyter(self, channel, msg_type, content, *, parent_header=None, msg_id=None):
        if channel == "shell":
            with self._lock:
                if self._interrupt_unconfirmed: raise self._tainted_error()
        mid = msg_id or uuid.uuid4().hex
        msg = {"channel": channel, "header": {"msg_id": mid, "username": "turbobook", "session": self.session_id, "msg_type": msg_type, "version": "5.3", "date": datetime.datetime.now(datetime.timezone.utc).isoformat()}, "parent_header": parent_header or {}, "metadata": {}, "content": content}
        assert self.ws is not None
        self.ws.send_text(json.dumps(msg))
        return mid

    def _ws_reader_loop(self):
        reason = None
        try:
            while not self.stop_event.is_set() and self.ws is not None:
                if (raw := self.ws.recv_text()) is None:
                    if not self.stop_event.is_set(): reason = "WebSocket closed by remote kernel"
                    break
                try: msg = json.loads(raw)
                except json.JSONDecodeError: continue
                self._dispatch_jupyter_msg(msg)
        except Exception as err:
            if not self.stop_event.is_set(): reason = str(err)
        finally:
            if reason is not None and not self.stop_event.is_set():
                if self._active_run is not None: self._active_outcome = "failed"
                if not self.exploration: self.events.put({"event": "startup_error", "message": _scrub_text(f"Colab kernel disconnected: {reason}", self._secrets())})
            self._active_done.set()
            with self._lock:
                for e in self._pending_rpc.values(): e["done"].set()

    def _dispatch_jupyter_msg(self, msg):
        hdr, par, cnt = msg.get("header") or {}, msg.get("parent_header") or {}, msg.get("content") or {}
        mt, pid = hdr.get("msg_type", ""), par.get("msg_id", "")
        with self._lock:
            rpc, active_run = self._pending_rpc.get(pid), self._active_run if pid == self._active_msg_id else None
        if rpc is not None:
            if mt == "stream" and cnt.get("name", "stdout") == "stdout":
                text = str(cnt.get("text", ""))
                rpc["stream_size"] = rpc.get("stream_size", 0) + len(text.encode("utf-8", errors="replace"))
                if rpc["stream_size"] <= MAX_TEXT_BYTES: rpc.setdefault("stdout", []).append(text)
                else: rpc["truncated"] = True
            elif mt == "complete_reply": rpc["reply"] = cnt; rpc["done"].set()
            elif mt == "execute_reply": rpc["reply"] = cnt
            elif mt == "status" and cnt.get("execution_state") == "idle": rpc["idle"] = True
            if rpc.get("idle") and rpc["reply"] is not None: rpc["done"].set()
            return
        if active_run is None: return
        if mt == "input_request":
            with self._lock: self._stdin_waiting_run = active_run
            self.events.put({"event": "stdin_request", "run": active_run, "prompt": _clip(_scrub_text(str(cnt.get("prompt", "")), self._secrets()), MAX_STDIN_PROMPT_BYTES), "password": bool(cnt.get("password", False))})
            return
        if mt in ("execute_reply", "status"):
            if mt == "execute_reply": self._active_reply = cnt
            elif cnt.get("execution_state") == "idle": self._active_idle = True
            if self._active_reply is None or not self._active_idle: return
            st = (reply := self._active_reply).get("status")
            if st == "ok": self._active_outcome = "succeeded"
            elif st in ("abort", "aborted") or reply.get("ename") == "KeyboardInterrupt": self._active_outcome = "interrupted"
            else:
                self._active_outcome = "failed"
                if not self._active_saw_error and reply.get("ename") and (me := _jupyter_output_to_turbobook("error", reply, self._secrets())) is not None:
                    self.events.put({"event": "output", "run": active_run, "output": me})
            self._active_done.set(); return
        if mt == "error":
            self._active_saw_error = True
            if cnt.get("ename") == "KeyboardInterrupt": self._active_outcome = "interrupted"
        if (mapped := _jupyter_output_to_turbobook(mt, cnt, self._secrets())) is not None:
            self.events.put({"event": "output", "run": active_run, "output": mapped})

    def _refresh_loop(self):
        while not self.stop_event.wait(30.0):
            if self.runtime_name and (exp := self._proxy_conn().expire_ts) is not None and (exp - time.time()) <= PROXY_REFRESH_MARGIN_SECS:
                with _sup(Exception): self._refresh_runtime_connection()

    def _silent_exec(self, code, timeout=10.0, *, checked=False):
        done, msg_id = threading.Event(), uuid.uuid4().hex
        slot = {"done": done, "stdout": [], "reply": None}
        with self._lock: self._pending_rpc[msg_id] = slot
        try:
            self._send_jupyter("shell", "execute_request", {"code": code, "silent": not checked, "store_history": False, "user_expressions": {}, "allow_stdin": False, "stop_on_error": True}, msg_id=msg_id)
            ok = done.wait(timeout=timeout)
            if checked and (not ok or not slot.get("idle") or slot["reply"] is None or slot["reply"].get("status") != "ok"): raise RuntimeError("Colab could not complete the runtime operation.")
            if checked and slot.get("truncated"): raise RuntimeError("Colab runtime response exceeded the 1 MiB output limit.")
            return "".join(slot["stdout"])
        finally:
            with self._lock: self._pending_rpc.pop(msg_id, None)

    def _chart_setup(self):
        return f"if 'get_ipython' in globals(): exec({(self.chart_formatter + chr(10) + 'register_chart_formatter(shell)')!r}, {{'shell': get_ipython()}})" if self.chart_formatter else ""

    def connect(self, cfg):
        self.access_token, self.runtime_name, self.kernel_id, restart = str(cfg.get("access_token") or ""), str(cfg.get("runtime_name") or ""), str(cfg.get("kernel_id") or ""), bool(cfg.get("restart", False))
        self._set_proxy_conn(str(cfg.get("proxy_url") or "").rstrip("/"), str(cfg.get("proxy_token") or ""), _parse_iso_timestamp(cfg.get("expire_time")))
        if not (conn := self._proxy_conn()).url or not conn.token:
            if not self.runtime_name: raise RuntimeError("Colab connect requires runtime_name or proxy_url/proxy_token")
            self._refresh_runtime_connection()
        if cfg.get("branch") is True:
            if not self.personal: raise RuntimeError("Branches require an attached personal Colab runtime.")
            self.kernel_id, self.branch = "", True
        self._open_kernel_and_ws(restart=restart)
        threading.Thread(target=self._ws_reader_loop, daemon=True).start()
        threading.Thread(target=self._refresh_loop, daemon=True).start()
        try:
            info = {}
            try:
                for line in self._silent_exec(_REMOTE_INFO_CODE + "\n" + self._chart_setup(), timeout=_remaining_timeout(8.0)).splitlines():
                    if line.startswith("__TB_INFO__"): info = json.loads(line[11:]); break
            except TimeoutError:
                if _deadline_epoch_s() is not None: raise
            except Exception: pass
            self._last_rss = info.get("rss_bytes")
            self.events.put({"event": "ready", "version": 2, "pid": info.get("pid"), "python_version": info.get("python_version"), "rss_bytes": self._last_rss, "kernel_id": self.kernel_id})
        finally: os.environ.pop("TB_DEADLINE_EPOCH_MS", None)

    def _consume_pending_interrupt(self, run):
        with self._lock:
            if run in self._pending_interrupts: self._pending_interrupts.discard(run); return True
            return False

    def _await_and_drain_interrupts(self):
        deadline = time.monotonic() + INTERRUPT_DRAIN_TIMEOUT
        with self._lock:
            while self._inflight_interrupts > 0 and not self.stop_event.is_set():
                if (rem := deadline - time.monotonic()) <= 0: self._interrupt_unconfirmed = True; break
                self._interrupt_cv.wait(timeout=rem)
            if self._inflight_interrupts > 0: self._interrupt_unconfirmed = True
            if need_drain := (self._drain_interrupt and not self._interrupt_unconfirmed):
                self._drain_interrupt = False; self._inflight_interrupts += 1
        if need_drain:
            try:
                if not self.stop_event.is_set():
                    if self.ws is None:
                        with self._lock: self._interrupt_unconfirmed = True
                    else: self._silent_exec("pass", timeout=min(3.0, INTERRUPT_DRAIN_TIMEOUT), checked=True)
            except Exception:
                with self._lock: self._interrupt_unconfirmed = True
            finally:
                with self._lock: self._inflight_interrupts = max(0, self._inflight_interrupts - 1); self._interrupt_cv.notify_all()

    def _tainted_error(self):
        return RuntimeError("Exploration kernel has an unconfirmed interrupt and cannot be reused." if self.exploration else "Colab kernel has an unconfirmed interrupt; restart or reconnect the kernel before running more cells.")

    def _check_kernel_usable(self):
        if self.stop_event.is_set(): raise RuntimeError("The Colab connection closed.")
        self._await_and_drain_interrupts()
        with self._lock:
            if self._interrupt_unconfirmed: raise self._tainted_error()

    def _send_tracked_interrupt(self):
        with self._lock: self._inflight_interrupts += 1; self._drain_interrupt = True
        try: self._handle_interrupt()
        finally:
            with self._lock: self._inflight_interrupts = max(0, self._inflight_interrupts - 1); self._interrupt_cv.notify_all()

    def _handle_execute(self, run, source):
        with self._kernel_op_lock:
            self._active_done.clear(); msg_id = uuid.uuid4().hex
            self._active_reply, self._active_idle, self._active_outcome, self._active_saw_error = None, False, "succeeded", False
            try:
                self._check_kernel_usable()
                with self._lock:
                    if run in self._pending_interrupts: self._pending_interrupts.discard(run); self._active_outcome = "interrupted"; return
                    if self._interrupt_unconfirmed: raise self._tainted_error()
                    self._active_run, self._active_msg_id, self._active_sent, self._stdin_waiting_run = run, msg_id, False, None
                self._send_jupyter("shell", "execute_request", {"code": source, "silent": False, "store_history": not self.exploration, "user_expressions": {}, "allow_stdin": not self.exploration, "stop_on_error": True}, msg_id=msg_id)
                should_int = False
                with self._lock:
                    self._active_sent = True
                    if run in self._pending_interrupts: self._pending_interrupts.discard(run); should_int = True
                if should_int: self._send_tracked_interrupt()
                if not self._active_done.wait(EXPERIMENT_TIMEOUT if self.exploration else None):
                    self._send_tracked_interrupt(); raise TimeoutError("The Colab experiment timed out.")
            except Exception as err:
                self._active_outcome = "failed"
                self.events.put({"event": "output", "run": run, "output": {"type": "error", "ename": type(err).__name__, "evalue": _scrub_text(str(err), self._secrets()), "text": _scrub_text(f"{type(err).__name__}: {err}", self._secrets()), "traceback": []}})
            finally:
                with self._lock:
                    self._active_run = self._active_msg_id = self._stdin_waiting_run = None; self._active_sent = False; self._pending_interrupts.discard(run)
                self.events.put({"event": "finished", "run": run, "outcome": self._active_outcome, "rss_bytes": None if self.exploration else self._last_rss})

    def _explore_eval(self, body, *, timeout = 10.0):
        with self._kernel_op_lock:
            self._check_kernel_usable()
            stdout = self._silent_exec(f"exec({body!r}, {{'notebook_ns': globals()}})", timeout=timeout, checked=True)
        for line in reversed(stdout.splitlines()):
            if line.startswith("__TB_EXPLORE__"): return json.loads(line[len("__TB_EXPLORE__") :])
        raise RuntimeError("The Colab runtime did not return its exploration result.")

    def _new_exploration(self):
        if self._unconfirmed_exploration_creation: raise RuntimeError("Colab did not confirm the previous Explore kernel. Check the runtime before reconnecting and starting another.")
        self._release_stopped_explorations()
        child = _ColabKernelBridge(self.connection, self.snapshot_codec, exploration=True, chart_formatter=self.chart_formatter)
        child.events, child.access_token, child._conn_lock, child._conn_state = self.events, self.access_token, self._conn_lock, self._conn_state
        with self._lock:
            if self.stop_event.is_set(): raise RuntimeError("The Colab connection closed.")
            if len(self._exploration_kernels) >= MAX_EXPLORATIONS: raise ValueError("Close an exploration before starting another.")
            self._exploration_kernels.add(child)
        try:
            try:
                child._create_kernel()
                if child.kernel_id == self.kernel_id: child.kernel_id = ""; raise RuntimeError("Colab did not create a separate Explore kernel.")
            except _HttpRequestError as error:
                if error.status is None or error.status >= 500 or error.status == 408:
                    self._unconfirmed_exploration_creation = True; raise RuntimeError(f"Colab did not confirm Explore kernel startup: {error}") from None
                raise RuntimeError(f"Colab rejected the Explore kernel request: {error}") from None
            finally: child._kernel_creation_done.set()
            if self.stop_event.is_set(): raise RuntimeError("The Colab connection closed.")
            try: child._open_kernel_and_ws()
            except (OSError, RuntimeError, ValueError) as error: raise RuntimeError(f"Colab could not connect to the Explore kernel: {_scrub_text(str(error), child._secrets())}") from None
            if self.stop_event.is_set(): raise RuntimeError("The Colab connection closed.")
            threading.Thread(target=child._ws_reader_loop, daemon=True).start()
            if setup := child._chart_setup(): child._silent_exec(setup, timeout=5.0)
        except Exception: self._cleanup_exploration(child); raise
        return child

    def _delete_exploration_kernel(self, kernel_id):
        conn = self._proxy_conn()
        url, headers, secrets = f"{conn.url}/api/kernels", _proxy_headers(conn.token), self._secrets(conn.token)
        try: _http_json("DELETE", f"{url}/{_up.quote(kernel_id, safe='')}", headers=headers, timeout=KERNEL_CHECK_TIMEOUT if self.stop_event.is_set() else KERNEL_DELETE_TIMEOUT, secrets_to_scrub=secrets)
        except RuntimeError:
            kernels = _http_json("GET", url, headers=headers, timeout=KERNEL_CHECK_TIMEOUT, secrets_to_scrub=secrets)
            if not isinstance(kernels, list): raise
            ids = set()
            for k in kernels:
                if not isinstance(k, dict) or not isinstance(k.get("id"), str) or not k["id"]: raise
                ids.add(k["id"])
            if kernel_id in ids or (not self.branch and self.kernel_id not in ids): raise

    def _remove_exploration(self, child):
        child.stop_event.set()
        with child._lock: child._interrupt_cv.notify_all()
        child._kernel_creation_done.wait()
        with child._cleanup_lock:
            try:
                with self._lock: tracked = child in self._exploration_kernels
                if not tracked: return
                if child.kernel_id: self._delete_exploration_kernel(child.kernel_id)
                with self._lock: self._exploration_kernels.remove(child)
            finally:
                if child.ws is not None: child.ws.close()

    def _cleanup_exploration(self, child):
        try: self._remove_exploration(child)
        except (OSError, RuntimeError, ValueError) as error:
            logging.getLogger(__name__).warning("Could not delete a Colab exploration kernel: %s", _scrub_text(str(error), [*self._secrets(), *child._secrets()]))

    def _release_stopped_explorations(self):
        with self._lock: stopped = {c for c in self._exploration_kernels if c.stop_event.is_set()}
        if not stopped: return
        try:
            with ThreadPoolExecutor(max_workers=len(stopped)) as pool:
                for rem in [pool.submit(self._remove_exploration, c) for c in stopped]: rem.result()
        except (OSError, RuntimeError, ValueError) as error: raise RuntimeError(f"Colab could not release the previous Explore kernel: {error}") from None
        finally:
            with self._lock: released = stopped.difference(self._exploration_kernels)
            self.explorations = {k: c for k, c in self.explorations.items() if c not in released}

    def _import_exploration(self, child, names):
        path = f"/tmp/.turbobook-input-{uuid.uuid4().hex}"
        try:
            selected = self._explore_eval(self.snapshot_codec + f'\nimport os\nselected, skipped = make_snapshot(notebook_ns, {names!r})\nfd = os.open({path!r}, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)\nwith os.fdopen(fd, "wb") as output:\n    output.write(_json_bytes(selected))\nprint("__TB_EXPLORE__" + json.dumps({{"skipped": skipped}}))')
            received = child._explore_eval(self.snapshot_codec + f'\nimport os\nwith open({path!r}, "rb") as snapshot:\n    values = json.loads(snapshot.read(MAX_SNAPSHOT_BYTES + 1))\nos.unlink({path!r})\nprint("__TB_EXPLORE__" + json.dumps(install_snapshot(notebook_ns, values)))')
        except (OSError, RuntimeError, ValueError):
            with _sup(OSError, RuntimeError, ValueError): self._explore_eval(f'from pathlib import Path\nPath({path!r}).unlink(missing_ok=True)\nprint("__TB_EXPLORE__{{}}")')
            raise
        received["skipped"].extend(selected["skipped"]); return received

    def _ensure_clean_exploration(self, identifier):
        if (child := self.explorations.get(identifier)) is None: raise ValueError("This exploration is not open.")
        with child._kernel_op_lock:
            child._await_and_drain_interrupts()
            with child._lock: tainted = child._interrupt_unconfirmed
        if tainted:
            self.explorations.pop(identifier, None); self._remove_exploration(child)
            child = self._new_exploration(); self.explorations[identifier] = child
        return child

    def _exploration_action(self, action):
        if not self.snapshot_codec: raise RuntimeError("This worker does not support runtime inspection.")
        op = action.get("op")
        if op == "inspect_runtime": return self._explore_eval(self.snapshot_codec + '\nprint("__TB_EXPLORE__" + json.dumps(inspect_runtime(notebook_ns)))')
        if op == "inspect_variable":
            if type(name := action["name"]) is not str or not 0 < len(name) <= 128: raise ValueError("Specify a valid variable name.")
            return self._explore_eval(self.snapshot_codec + f'\nprint("__TB_EXPLORE__" + json.dumps(inspect_variable(notebook_ns, {name!r})))')
        if not self.exploration_enabled: raise RuntimeError("Colab Explore is disabled pending verification on your runtime.")
        if type(identifier := action["id"]) is not str or not 0 < len(identifier) <= 128: raise ValueError("An exploration ID must contain 1 to 128 characters.")
        if op == "create_exploration":
            if action.get("sandbox", False): raise ValueError("Colab Explore shares the attached runtime's files and network.")
            if identifier in self.explorations: raise ValueError("This exploration already exists.")
            self.explorations[identifier] = self._new_exploration(); return {"id": identifier, "isolation": "colab_kernel"}
        if op == "close_exploration":
            if (child := self.explorations.get(identifier)) is not None: self._remove_exploration(child); del self.explorations[identifier]
            return {"id": identifier}
        if op == "import_variables":
            child, names = self._ensure_clean_exploration(identifier), action["names"]
            if type(names) is not list or not 0 < len(names) <= 32 or any(type(n) is not str or len(n) > 128 for n in names): raise ValueError("Select 1 to 32 variable names.")
            return {"id": identifier, **self._import_exploration(child, names)}
        raise ValueError("Unknown exploration operation.")

    def _handle_exploration(self, request_id, action):
        ev = {"event": "exploration", "request_id": request_id, "result": None}
        try: ev["result"] = self._exploration_action(action)
        except (OSError, ValueError, RuntimeError) as error: ev["error"] = _scrub_text(str(error), self._secrets())[:1024]
        except (KeyError, TypeError): ev["error"] = "Invalid exploration request."
        self.events.put(ev)

    def _handle_experiment(self, run, identifier, source, names):
        child = None
        try:
            if not self.exploration_enabled: raise RuntimeError("Colab Explore is disabled pending verification on your runtime.")
            if self._consume_pending_interrupt(run): self.events.put({"event": "finished", "run": run, "outcome": "interrupted"}); return
            child = self._new_exploration() if identifier == "" else self._ensure_clean_exploration(identifier)
            if self._consume_pending_interrupt(run): self.events.put({"event": "finished", "run": run, "outcome": "interrupted"}); return
            if names:
                if identifier: raise ValueError("Import variables before running a named exploration.")
                if self._import_exploration(child, names)["skipped"]: raise ValueError("Cannot import all selected variables.")
            with self._lock:
                if run in self._pending_interrupts: self._pending_interrupts.discard(run); self.events.put({"event": "finished", "run": run, "outcome": "interrupted"}); return
                self.active_exploration = (run, child)
            child._handle_execute(run, source)
        except (OSError, ValueError, RuntimeError) as error:
            self.events.put({"event": "output", "run": run, "output": {"type": "error", "text": _scrub_text(str(error), self._secrets())}})
            self.events.put({"event": "finished", "run": run, "outcome": "failed"})
        finally:
            with self._lock: self.active_exploration = None; self._pending_interrupts.discard(run)
            if not identifier and child is not None: self._cleanup_exploration(child)

    def _prepare_interrupt(self, run):
        with self._lock:
            self._pending_interrupts.add(run)
            if (active := self.active_exploration) is not None and run == active[0]:
                child = active[1]
                with child._lock:
                    child._pending_interrupts.add(run)
                    if child._active_run == run and child._active_sent: child._pending_interrupts.discard(run); child._inflight_interrupts += 1; return child
            elif run == self._active_run and self._active_sent:
                self._pending_interrupts.discard(run); self._inflight_interrupts += 1; return self
        return None

    def _finish_scheduled_interrupt(self, expected_run):
        try:
            with self._lock:
                if self._active_run != expected_run: return
                self._drain_interrupt = True
            self._handle_interrupt()
        finally:
            with self._lock: self._inflight_interrupts = max(0, self._inflight_interrupts - 1); self._interrupt_cv.notify_all()

    def _interrupt_run(self, run):
        if (target := self._prepare_interrupt(run)) is not None: target._finish_scheduled_interrupt(run)

    def _handle_interrupt(self):
        conn = self._proxy_conn()
        if not conn.url or not self.kernel_id: return
        try: _http_json("POST", f"{conn.url}/api/kernels/{_up.quote(self.kernel_id, safe='')}/interrupt", headers=_proxy_headers(conn.token), timeout=INTERRUPT_TIMEOUT, secrets_to_scrub=self._secrets(conn.token))
        except Exception:
            with self._lock: self._interrupt_unconfirmed = True

    def _handle_stdin_reply(self, text, run=None):
        if self.ws is None: return
        with self._lock:
            expected = self._stdin_waiting_run or self._active_run
            if run and expected is not None and run != expected: return
            self._stdin_waiting_run = None
        with _sup(Exception): self._send_jupyter("stdin", "input_reply", {"value": "" if text is None else text})

    def _handle_inspect_vars(self, request_id):
        variables = []
        with _sup(Exception), self._kernel_op_lock:
            self._check_kernel_usable()
            lines = [ln for ln in self._silent_exec(_REMOTE_VARS_CODE, timeout=6.0, checked=True).splitlines() if ln]
            if lines and lines[-1].startswith("__TB_VARS__") and isinstance(parsed := json.loads(lines[-1][11:], parse_constant=_reject_json_const), list):
                variables = [v for e in parsed if (v := _valid_var_entry(e)) is not None]
        self.events.put({"event": "variables", "request_id": request_id, "variables": variables})

    def _handle_complete(self, request_id, code, line, col):
        lines = code.splitlines(keepends=True)
        cursor_pos = min(sum(len(lines[i]) for i in range(min(line, len(lines)))) + col, len(code))
        done, msg_id, items = threading.Event(), uuid.uuid4().hex, []
        slot = {"done": done, "reply": None}
        try:
            with self._kernel_op_lock:
                self._check_kernel_usable()
                with self._lock: self._pending_rpc[msg_id] = slot
                self._send_jupyter("shell", "complete_request", {"code": code, "cursor_pos": cursor_pos}, msg_id=msg_id)
                done.wait(timeout=3.0)
            reply = slot.get("reply") or {}
            mt = {e.get("text"): e.get("type", "") for e in (reply.get("metadata") or {}).get("_jupyter_types_experimental", []) if isinstance(e, dict)}
            items = [{"label": lb, "kind": mt.get(lb, "variable"), "source": "runtime"} for lb in (reply.get("matches") or [])[:80] if isinstance(lb, str)]
        except Exception: items = []
        finally:
            with self._lock: self._pending_rpc.pop(msg_id, None)
        self.events.put({"event": "completions", "request_id": request_id, "items": items})

    def _handle_checkpoint(self, request):
        if not self.personal or not self.snapshot_codec:
            self.events.put({"event": "checkpoint", "request_id": request["request_id"], "result": None, "error": "Checkpoints require an attached personal Colab runtime."})
            return
        codec = {"__name__": "_turbobook_checkpoints"}
        exec(compile(self.snapshot_codec, "<checkpoints>", "exec"), codec)

        def rpc(message):
            return self._explore_eval(
                self.snapshot_codec + f'\nrequest = {message!r}\nreply = checkpoint_event(request, lambda: checkpoint_command(notebook_ns, request, "colab"))\nsys.stdout.write("__TB_EXPLORE__" + json.dumps(reply) + "\\n")',
                timeout=EXPERIMENT_TIMEOUT,
            )

        self.events.put(codec["checkpoint_event"](request, lambda: codec["relay_checkpoint"](request, rpc, sandbox=False)))

    def _handle_execute_sql(self, run, sql, connection, into):
        try:
            connection = _colab_connection(connection)
        except ValueError:
            self.events.put({"event": "output", "run": run, "output": {"type": "error", "text": _SQL_ERROR}})
            self.events.put({"event": "finished", "run": run, "outcome": "failed"})
            return
        payload = json.dumps({"sql": sql, "connection": connection, "into": into})
        body = _REMOTE_SQL_HELPERS + "\n" + r"""from IPython.display import display as _disp
req=_j.loads(_req_json); spec=req["connection"]
kind,path,cid,into=spec["type"],spec["path"],spec["id"],req.get("into")
bind=bool(into and into.isidentifier())
cols,types,rows,tot,exact,rc=[],[],[],0,True,-1
stmts=_split_sq(req["sql"]) if kind=="sqlite" else None
if kind=="duckdb" or stmts:
 c,close=_open_sql(kind,path,notebook_ns,cid=cid)
 try:
  if kind=="sqlite":
   cur=c.cursor()
   try:
    for s in stmts:
     cur.execute(s)
     if cur.description:
      cols=[str(d[0]) for d in cur.description]
      f=[tuple(r) for r in (cur.fetchall() if bind else cur.fetchmany(101))]
      exact=bind or len(f)<=100; rows=f if bind else f[:100]; tot=len(f) if exact else len(rows); types=_infer_t(cols,rows)
     else: rc=cur.rowcount
   finally: cur.close()
   c.commit()
  else:
   _sync_ddb(c,notebook_ns,track=not close); in_tx=(not close) and _ddb_tx(c)
   stmts=([(st.query,getattr(getattr(st,"type",None),"name","")) for st in c.extract_statements(req["sql"])] if hasattr(c,"extract_statements") else ([(req["sql"],"")] if _sql_st(req["sql"])>=2 else []))
   for s,st_t in stmts:
    rel=c.execute(s)
    if rel is not None and getattr(rel,"description",None):
     cols=[str(d[0]) for d in rel.description]
     types=[str(d[1]) if len(d)>1 and d[1] is not None else "ANY" for d in rel.description]
     f=[tuple(r) for r in (rel.fetchall() if bind else rel.fetchmany(101))]
     exact=bind or len(f)<=100
     if not exact and callable(getattr(rel,"abort",None)):
      with _cl.suppress(Exception): rel.abort()
     rows=f if bind else f[:100]; tot=len(f) if exact else len(rows)
    elif rel is not None: rc=getattr(rel,"rowcount",-1)
    if not close and (in_tx or st_t=="TRANSACTION"):
     now_tx=_ddb_tx(c)
     if not now_tx: _reconcile_ddb(c,notebook_ns,clear_all=True); _sync_ddb(c,notebook_ns,track=True)
     in_tx=now_tx
 except BaseException:
  rb=False
  if kind!="sqlite" or getattr(c,"in_transaction",False):
   try: c.rollback(); rb=True
   except Exception: pass
  if kind=="duckdb" and not close: _reconcile_ddb(c,notebook_ns,clear_all=rb)
  raise
 finally:
  if close: c.close()
 if cols:
  txt,tbl=_table_s(tot,len(cols),cols,types,rows,exact=exact)
  _disp({"application/vnd.turbobook.table+json":tbl,"text/plain":txt},raw=True)
  if bind:
   try: import pandas as _pd; notebook_ns[into]=_pd.DataFrame(rows,columns=cols)
   except ImportError: notebook_ns[into]=[dict(zip(cols,r)) for r in rows]
 elif stmts:
  print(f"OK ({rc} rows affected)" if rc>=0 else "OK")
  if bind: notebook_ns[into]=[]""".strip()
        self._handle_execute(run, f"exec({body!r}, {{'notebook_ns': globals(), '_req_json': {payload!r}}})")

    def _handle_introspect_schema(self, request_id, connection):
        try: spec = _colab_connection(connection)
        except Exception as err:
            self.events.put({"event": "schema", "request_id": request_id, "tables": [], "error": _clip(_scrub_text(str(err), self._secrets()), 1024)})
            return
        payload = json.dumps(spec)
        body = _REMOTE_SQL_HELPERS + "\n" + r"""spec=_j.loads(_spec_json)
kind,path,cid,tables=spec["type"],spec["path"],spec["id"],[]
c,close=_open_sql(kind,path,notebook_ns,cid=cid,create=False,readonly=True)
if kind=="sqlite":
 if c is not None:
  try:
   cur=c.cursor(); srcs=(("main","sqlite_master"),) if close else (("main","sqlite_master"),("temp","sqlite_temp_master")); raw=[]
   for src,mst in srcs:
    cur.execute(f"SELECT name FROM {mst} WHERE type IN ('table','view') AND name NOT LIKE 'sqlite_%' ORDER BY name")
    for (n,) in cur.fetchall():
     sn=str(n); esc=sn.replace('"','""'); cur.execute(f'PRAGMA {src}.table_info("{esc}")')
     raw.append((src,sn,[{"name":str(r[1]),"dtype":str(r[2] or "ANY")} for r in cur.fetchall()]))
   cur.close()
   ms={t.lower() for s,t,_ in raw if s=="main"}; ts={t.lower() for s,t,_ in raw if s=="temp"}
   for src,sn,cs in raw:
    amb=(src=="main" and sn.lower() in ts) or (src=="temp" and sn.lower() in ms)
    tables.append({"name":_fmt_tbl((src,sn) if amb else (sn,)),"catalog":None,"schema":src,"table":sn,"columns":cs})
  finally:
   if close: c.close()
else:
 grouped,cur_cat,cur_sch,all_cats,def_sch,tmp_sch={},"memory","main",set(),set(),set()
 if c is not None:
  try:
   _sync_ddb(c,notebook_ns,track=not close)
   cur=c.execute("SELECT table_catalog, table_schema, table_name, column_name, data_type, current_catalog(), current_schema() FROM information_schema.columns WHERE table_schema NOT IN ('information_schema', 'pg_catalog') ORDER BY table_catalog, table_schema, table_name, ordinal_position")
   for cat,sch,t,col,dt,dcat,dsch in cur.fetchall():
    if dcat is not None: cur_cat=str(dcat)
    if dsch is not None: cur_sch=str(dsch)
    grouped.setdefault((str(cat),str(sch),str(t)),[]).append({"name":str(col),"dtype":str(dt)})
   all_cats={k[0].lower() for k in grouped}|{cur_cat.lower(),"temp"}
   def_sch={k[1].lower() for k in grouped if k[0]==cur_cat}; tmp_sch={k[1].lower() for k in grouped if k[0]=="temp"}
   with _cl.suppress(Exception):
    for sc,ss in c.execute("SELECT catalog_name, schema_name FROM information_schema.schemata").fetchall():
     scl,ssl=str(sc).lower(),str(ss).lower(); all_cats.add(scl)
     if scl==cur_cat.lower(): def_sch.add(ssl)
     elif scl=="temp": tmp_sch.add(ssl)
  finally:
   if close: c.close()
 cur_m={t.lower() for cat,sch,t in grouped if cat==cur_cat and (sch or "main")==cur_sch}
 main_m={t.lower() for cat,sch,t in grouped if cat==cur_cat and (sch or "main")=="main"}
 tmp_m={t.lower() for cat,sch,t in grouped if cat=="temp" and (sch or "main")=="main"}
 tmp_p={((sch or "main").lower(),t.lower()) for cat,sch,t in grouped if cat=="temp"}; seen_tmp=set()
 for (cat,sch,t),cs in grouped.items():
  sn=sch or "main"
  if cat==cur_cat:
   if sn==cur_sch:
    if t.lower() in tmp_m: parts=(cat,sn,t)
    elif cur_sch!="main" and t.lower() in main_m: parts=(cat,sn,t) if (sn.lower() in all_cats or (sn.lower(),t.lower()) in tmp_p) else (sn,t)
    else: parts=(t,)
   else: parts=(cat,sn,t) if (sn.lower() in all_cats or (sn.lower(),t.lower()) in tmp_p) else (sn,t)
  elif cat=="temp":
   if sn=="main": seen_tmp.add(t.lower()); parts=("temp",sn,t) if "temp" in def_sch else (("temp",t) if t.lower() in (cur_m|main_m) else (t,))
   else: parts=("temp",sn,t)
  else: parts=((cat,sn,t) if cat.lower() in (def_sch|tmp_sch) else (cat,t)) if sn=="main" else (cat,sn,t)
  tables.append({"name":_fmt_tbl(parts),"catalog":cat,"schema":sn,"table":t,"columns":cs})
 seen={tb["name"].lower() for tb in tables}|seen_tmp
 if path==":memory:":
  for k,v in sorted(notebook_ns.items()):
   if k.lower() in seen or not k.isidentifier() or k.startswith("_"): continue
   parts=("temp","main",k) if "temp" in def_sch else (("temp",k) if k.lower() in (cur_m|main_m) else (k,))
   if hasattr(v,"schema") and hasattr(v.schema,"items"): tables.append({"name":_fmt_tbl(parts),"catalog":"temp","schema":"main","table":k,"columns":[{"name":str(n),"dtype":str(d)} for n,d in list(v.schema.items())[:200]]})
   elif hasattr(v,"dtypes") and hasattr(v,"columns"): tables.append({"name":_fmt_tbl(parts),"catalog":"temp","schema":"main","table":k,"columns":[{"name":str(n),"dtype":str(d)} for n,d in zip(list(v.columns)[:200],list(v.dtypes)[:200])]})
print("__TB_SCHEMA__"+_j.dumps(tables))""".strip()
        try:
            with self._kernel_op_lock:
                self._check_kernel_usable()
                out = self._silent_exec(f"exec({body!r}, {{'notebook_ns': globals(), '_spec_json': {payload!r}}})", timeout=6.0, checked=True)
            tables = None
            for line in reversed(out.splitlines()):
                if line.startswith("__TB_SCHEMA__"):
                    if not isinstance(parsed := json.loads(line[13:], parse_constant=_reject_json_const), list): raise RuntimeError("Colab returned an invalid schema response.")
                    tables = parsed; break
            if tables is None: raise RuntimeError("Colab schema response was incomplete or missing its result marker.")
            self.events.put({"event": "schema", "request_id": request_id, "tables": tables})
        except Exception as err:
            self.events.put({"event": "schema", "request_id": request_id, "tables": [], "error": _clip(_scrub_text(str(err), self._secrets()), 1024)})

    def serve(self):
        writer, exec_queue, reader = threading.Thread(target=self._writer_loop, daemon=True), queue.Queue(), self.connection.makefile("rb")
        writer.start()
        try:
            if not (first_line := reader.readline()): return
            first_msg = json.loads(first_line.decode("utf-8"))
            if first_msg.get("command") != "connect":
                self.events.put({"event": "startup_error", "message": "Expected initial connect command for Colab worker"}); return
            try: self.connect(first_msg)
            except Exception as err: self.events.put({"event": "startup_error", "message": _scrub_text(str(err), self._secrets())}); return
            def _exec_loop():
                while (cmd := exec_queue.get()) is not None and not self.stop_event.is_set():
                    k = cmd.get("command")
                    if k == "execute": self._handle_execute(str(cmd["run"]), str(cmd.get("source", "")))
                    elif k == "execute_sql": self._handle_execute_sql(str(cmd["run"]), str(cmd.get("sql", "")), cmd.get("connection"), cmd.get("into"))
                    elif k.startswith("checkpoint_"): self._handle_checkpoint(cmd)
                    elif k == "exploration_request": self._handle_exploration(cmd["request_id"], cmd["action"])
                    elif k == "execute_experiment": self._handle_experiment(cmd["run"], cmd["exploration"], cmd["source"], cmd["names"])
            threading.Thread(target=_exec_loop, daemon=True).start()
            while line := reader.readline():
                cmd = json.loads(line.decode("utf-8")); k = cmd.get("command")
                if k in ("execute", "execute_sql", "exploration_request", "execute_experiment", "checkpoint_capture", "checkpoint_restore", "checkpoint_delete", "checkpoint_download"): exec_queue.put(cmd)
                elif k == "interrupt":
                    if (t := self._prepare_interrupt(cmd["run"])) is not None: threading.Thread(target=t._finish_scheduled_interrupt, args=(cmd["run"],), daemon=True).start()
                elif k == "stdin_reply": self._handle_stdin_reply(cmd.get("text"), cmd.get("run"))
                elif k == "inspect_vars": threading.Thread(target=self._handle_inspect_vars, args=(str(cmd["request_id"]),), daemon=True).start()
                elif k == "complete": threading.Thread(target=self._handle_complete, args=(str(cmd["request_id"]), str(cmd.get("code", "")), int(cmd.get("line", 0)), int(cmd.get("col", 0))), daemon=True).start()
                elif k == "introspect_schema": threading.Thread(target=self._handle_introspect_schema, args=(str(cmd["request_id"]), cmd.get("connection")), daemon=True).start()
        finally:
            reader.close(); self.stop_event.set()
            with self._lock: self._interrupt_cv.notify_all()
            exec_queue.put(None)
            with self._lock: children = tuple(self._exploration_kernels)
            in_fl = KERNEL_CREATE_TIMEOUT if any(not c._kernel_creation_done.is_set() for c in children) else KERNEL_DELETE_TIMEOUT + KERNEL_CHECK_TIMEOUT
            deadline = time.monotonic() + in_fl + 2 * KERNEL_CHECK_TIMEOUT + 0.5
            cleaners = [threading.Thread(target=self._cleanup_exploration, args=(c,), daemon=True) for c in children]
            for cl in cleaners: cl.start()
            for cl in cleaners: cl.join(timeout=max(0.0, deadline - time.monotonic()))
            if any(cl.is_alive() for cl in cleaners): logging.getLogger(__name__).warning("Colab exploration kernel cleanup timed out.")
            if self.ws is not None: self.ws.close()
            if self.branch and self.kernel_id:
                try: self._delete_exploration_kernel(self.kernel_id)
                except (RuntimeError, OSError, ValueError): logging.getLogger(__name__).warning("Colab branch kernel cleanup failed.")
            self.events.put(None); writer.join(timeout=min(2.0, max(0.0, deadline - time.monotonic())))

def main():
    if len(sys.argv) >= 2 and sys.argv[1] == "--api": raise SystemExit(run_api_mode())
    if len(sys.argv) < 2: raise SystemExit("Usage: colab_worker.py [--api | <socket_fd>]")
    with socket.socket(fileno=int(sys.argv[1])) as conn:
        _ColabKernelBridge(conn, sys.argv[2] if len(sys.argv) >= 3 else "", chart_formatter=sys.argv[3] if len(sys.argv) >= 4 else "").serve()
    raise SystemExit(0)

if __name__ == "__main__": main()
