"""Self-contained Google Colab & Drive bridge worker for Turbobook.

Uses only Python 3.12+ stdlib so Turbobook stays zero-dependency on local machines
and cross-compiles cleanly without extra native crates.

Two execution modes:
1. `--api`: Reads a single JSON request from stdin, performs an authenticated
   Colaboratory or Google Drive REST call, and prints a single JSON reply to stdout.
2. `<socket_fd>`: Runs as a Turbobook worker over a private AF_UNIX socketpair,
   speaking the exact same NDJSON protocol as `worker.py` while proxying execution,
   streaming outputs, stdin, interrupts, variables, completions, and SQL to a remote
   Google Colab Jupyter kernel over RFC 6455 WebSockets.
"""

from __future__ import annotations

import base64
import datetime
import hashlib
import http.server
import json
import os
from pathlib import Path
import queue
import re
import secrets
import shutil
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
import webbrowser
from typing import Any, NoReturn

COLAB_SCOPE = "https://www.googleapis.com/auth/colaboratory"
DRIVE_SCOPE = "https://www.googleapis.com/auth/drive"
EMAIL_SCOPE = "https://www.googleapis.com/auth/userinfo.email"
DEFAULT_COLAB_API_BASE = "https://colaboratory.googleapis.com"
DEFAULT_DRIVE_API_BASE = "https://www.googleapis.com"
DEFAULT_OAUTH_TOKEN_URL = "https://oauth2.googleapis.com/token"
KEYRING_COLAB_CLI_SERVICE = "google-colab-cli"
KEYRING_COLAB_CLI_USER = "oauth_token"
KEYRING_TB_SERVICE = "turbobook-google-oauth"
KEYRING_TB_USER = "oauth_token"
WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
MAX_TEXT_BYTES = 1024 * 1024
MAX_FRAME_BYTES = 8 * 1024 * 1024
PROXY_REFRESH_MARGIN_SECS = 300

_URL_CRED_RE = re.compile(r"([A-Za-z][A-Za-z0-9+.-]*://[^/\s:@?#]+:)[^/\s@?#]+(@)")
_BEARER_RE = re.compile(r"(Bearer\s+)[A-Za-z0-9._\-+/=]+", re.IGNORECASE)
_QUERY_TOKEN_RE = re.compile(
    r"((?:colab-runtime-proxy-token|access_token|token)=)[^&\s\"']+", re.IGNORECASE
)


def _colab_api_base() -> str:
    return os.environ.get("TURBOBOOK_COLAB_API_BASE", DEFAULT_COLAB_API_BASE).rstrip("/")


def _drive_api_base() -> str:
    return os.environ.get("TURBOBOOK_DRIVE_API_BASE", DEFAULT_DRIVE_API_BASE).rstrip("/")


def _oauth_token_url() -> str:
    return os.environ.get("TURBOBOOK_OAUTH_TOKEN_URL", DEFAULT_OAUTH_TOKEN_URL)


def _scrub_text(text: str, extra_secrets: list[str] | None = None) -> str:
    cleaned = _URL_CRED_RE.sub(r"\1[REDACTED]\2", text)
    cleaned = _BEARER_RE.sub(r"\1[REDACTED]", cleaned)
    cleaned = _QUERY_TOKEN_RE.sub(r"\1[REDACTED]", cleaned)
    if extra_secrets:
        for secret in sorted((s for s in extra_secrets if s and len(s) >= 4), key=len, reverse=True):
            cleaned = cleaned.replace(secret, "[REDACTED]")
    return cleaned


def _clip(text: str, limit: int = MAX_TEXT_BYTES) -> str:
    raw = text.encode("utf-8", errors="replace")
    if len(raw) <= limit:
        return text
    return raw[:limit].decode("utf-8", errors="ignore") + "\n… [truncated]"


def _parse_iso_timestamp(value: str | None) -> float | None:
    if not value or not isinstance(value, str):
        return None
    try:
        normalized = value.replace("Z", "+00:00")
        dt = datetime.datetime.fromisoformat(normalized)
        if dt.tzinfo is None:
            dt = dt.replace(tzinfo=datetime.timezone.utc)
        return dt.timestamp()
    except ValueError:
        return None


# ---------------------------------------------------------------------------
# Hybrid Google Auth Discovery
# ---------------------------------------------------------------------------


def _read_keyring_secret(service: str, account: str) -> str | None:
    if sys.platform == "darwin":
        try:
            proc = subprocess.run(
                ["security", "find-generic-password", "-s", service, "-a", account, "-w"],
                capture_output=True,
                text=True,
                timeout=3,
                check=False,
            )
            if proc.returncode == 0 and proc.stdout.strip():
                return proc.stdout.strip()
        except Exception:
            return None
    elif sys.platform.startswith("linux") and shutil.which("secret-tool"):
        try:
            proc = subprocess.run(
                ["secret-tool", "lookup", "service", service, "username", account],
                capture_output=True,
                text=True,
                timeout=3,
                check=False,
            )
            if proc.returncode == 0 and proc.stdout.strip():
                return proc.stdout.strip()
        except Exception:
            return None
    return None


def _write_keyring_secret(service: str, account: str, secret: str) -> bool:
    if sys.platform == "darwin":
        try:
            proc = subprocess.run(
                [
                    "security",
                    "add-generic-password",
                    "-U",
                    "-s",
                    service,
                    "-a",
                    account,
                    "-w",
                    secret,
                ],
                capture_output=True,
                text=True,
                timeout=5,
                check=False,
            )
            return proc.returncode == 0
        except Exception:
            return False
    return False


def _delete_keyring_secret(service: str, account: str) -> None:
    if sys.platform == "darwin":
        try:
            subprocess.run(
                ["security", "delete-generic-password", "-s", service, "-a", account],
                capture_output=True,
                text=True,
                timeout=3,
                check=False,
            )
        except Exception:
            pass


def _config_dir() -> Path:
    override = os.environ.get("TURBOBOOK_CONFIG_DIR")
    if override:
        return Path(override)
    return Path.home() / ".config" / "turbobook"


def _refresh_oauth_token(
    client_id: str,
    refresh_token: str,
    client_secret: str | None = None,
) -> dict[str, Any]:
    form: dict[str, str] = {
        "client_id": client_id,
        "refresh_token": refresh_token,
        "grant_type": "refresh_token",
    }
    if client_secret:
        form["client_secret"] = client_secret
    data = urllib.parse.urlencode(form).encode("utf-8")
    req = urllib.request.Request(
        _oauth_token_url(),
        data=data,
        headers={"Content-Type": "application/x-www-form-urlencoded"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=15) as resp:
        payload = json.loads(resp.read().decode("utf-8"))
    if "access_token" not in payload:
        raise RuntimeError("OAuth token refresh did not return access_token")
    expires_in = int(payload.get("expires_in", 3600))
    payload["expiry"] = time.time() + expires_in
    return payload


def _extract_token_from_json(
    raw_obj: dict[str, Any],
    source_name: str,
    *,
    allow_refresh: bool = True,
    save_fn: Any = None,
) -> tuple[str, dict[str, Any]] | None:
    token = raw_obj.get("access_token") or raw_obj.get("token")
    expiry_ts: float | None = None
    if isinstance(raw_obj.get("expiry"), (int, float)):
        expiry_ts = float(raw_obj["expiry"])
    elif isinstance(raw_obj.get("expiry"), str):
        expiry_ts = _parse_iso_timestamp(raw_obj["expiry"])
    elif isinstance(raw_obj.get("expires_at"), (int, float)):
        expiry_ts = float(raw_obj["expires_at"])

    expired = expiry_ts is not None and time.time() >= (expiry_ts - 60)
    if token and not expired:
        return str(token), {
            "source": source_name,
            "scopes": raw_obj.get("scopes") or raw_obj.get("scope") or [],
            "account": raw_obj.get("account") or raw_obj.get("email"),
        }

    refresh_token = raw_obj.get("refresh_token")
    client_id = raw_obj.get("client_id")
    client_secret = raw_obj.get("client_secret")
    if allow_refresh and refresh_token and client_id:
        refreshed = _refresh_oauth_token(str(client_id), str(refresh_token), client_secret)
        updated = dict(raw_obj)
        updated["access_token"] = refreshed["access_token"]
        updated["token"] = refreshed["access_token"]
        updated["expiry"] = refreshed["expiry"]
        if refreshed.get("scope"):
            updated["scopes"] = str(refreshed["scope"]).split()
        if save_fn is not None:
            try:
                save_fn(updated)
            except Exception:
                pass
        return str(refreshed["access_token"]), {
            "source": source_name,
            "scopes": updated.get("scopes") or [],
            "account": updated.get("account") or updated.get("email"),
        }
    return None


def _resolve_colab_cli_token() -> tuple[str, dict[str, Any]] | None:
    raw = _read_keyring_secret(KEYRING_COLAB_CLI_SERVICE, KEYRING_COLAB_CLI_USER)
    if raw:
        try:
            parsed = json.loads(raw)
            if isinstance(parsed, dict):
                return _extract_token_from_json(
                    parsed,
                    "google-colab-cli (keyring)",
                    save_fn=lambda d: _write_keyring_secret(
                        KEYRING_COLAB_CLI_SERVICE, KEYRING_COLAB_CLI_USER, json.dumps(d)
                    ),
                )
        except Exception:
            if not raw.startswith("{") and len(raw) > 20:
                return raw, {"source": "google-colab-cli (keyring)", "scopes": [], "account": None}

    legacy = Path(
        os.environ.get(
            "TURBOBOOK_COLAB_CLI_TOKEN_FILE",
            str(Path.home() / ".config" / "colab-cli" / "token.json"),
        )
    )
    if legacy.is_file():
        try:
            parsed = json.loads(legacy.read_text(encoding="utf-8"))
            if isinstance(parsed, dict):
                return _extract_token_from_json(parsed, "google-colab-cli (file)")
        except Exception:
            pass
    return None


def _resolve_custom_oauth_token() -> tuple[str, dict[str, Any]] | None:
    raw = _read_keyring_secret(KEYRING_TB_SERVICE, KEYRING_TB_USER)
    token_file = _config_dir() / "google-oauth-token.json"
    if not raw and token_file.is_file():
        try:
            raw = token_file.read_text(encoding="utf-8")
        except OSError:
            raw = None
    if not raw:
        return None
    try:
        parsed = json.loads(raw)
        if not isinstance(parsed, dict):
            return None

        def _save(updated: dict[str, Any]) -> None:
            encoded = json.dumps(updated)
            if not _write_keyring_secret(KEYRING_TB_SERVICE, KEYRING_TB_USER, encoded):
                token_file.parent.mkdir(parents=True, exist_ok=True)
                token_file.write_text(encoded, encoding="utf-8")
                os.chmod(token_file, 0o600)

        return _extract_token_from_json(parsed, "turbobook-oauth", save_fn=_save)
    except Exception:
        return None


def _resolve_adc_token() -> tuple[str, dict[str, Any]] | None:
    adc_env = os.environ.get("GOOGLE_APPLICATION_CREDENTIALS")
    candidates = [
        Path(adc_env) if adc_env else None,
        Path.home() / ".config" / "gcloud" / "application_default_credentials.json",
    ]
    for path in candidates:
        if path and path.is_file():
            try:
                parsed = json.loads(path.read_text(encoding="utf-8"))
                if (
                    isinstance(parsed, dict)
                    and parsed.get("type") == "authorized_user"
                    and parsed.get("refresh_token")
                    and parsed.get("client_id")
                ):
                    res = _extract_token_from_json(parsed, "gcloud ADC")
                    if res is not None:
                        return res
            except Exception:
                pass

    if shutil.which("gcloud"):
        for args in (
            ["gcloud", "auth", "application-default", "print-access-token"],
            ["gcloud", "auth", "print-access-token"],
        ):
            try:
                proc = subprocess.run(
                    args, capture_output=True, text=True, timeout=6, check=False
                )
                tok = proc.stdout.strip()
                if proc.returncode == 0 and tok and "\n" not in tok:
                    src = "gcloud ADC" if "application-default" in args else "gcloud CLI"
                    return tok, {"source": src, "scopes": [], "account": None}
            except Exception:
                pass
    return None


def resolve_access_token(explicit_token: str | None = None) -> tuple[str, dict[str, Any]]:
    if explicit_token:
        return explicit_token, {"source": "explicit", "scopes": [], "account": None}
    env_token = os.environ.get("TURBOBOOK_COLAB_TOKEN", "").strip()
    if env_token:
        return env_token, {"source": "TURBOBOOK_COLAB_TOKEN", "scopes": [], "account": None}

    for resolver in (
        _resolve_custom_oauth_token,
        _resolve_colab_cli_token,
        _resolve_adc_token,
    ):
        found = resolver()
        if found is not None:
            return found

    raise RuntimeError(
        "No Google Colab credentials found. Sign in with `colab` (`uv tool install google-colab-cli && colab status`), "
        "`gcloud auth application-default login --scopes=openid,https://www.googleapis.com/auth/userinfo.email,"
        "https://www.googleapis.com/auth/colaboratory,https://www.googleapis.com/auth/drive`, "
        "or set TURBOBOOK_COLAB_TOKEN."
    )


def _load_custom_oauth_client() -> tuple[str, str | None] | None:
    cfg = _config_dir() / "google-oauth.json"
    if not cfg.is_file():
        return None
    data = json.loads(cfg.read_text(encoding="utf-8"))
    section = data.get("installed") or data.get("web") or data
    client_id = section.get("client_id")
    if not client_id:
        return None
    return str(client_id), section.get("client_secret")


def _run_pkce_oauth_login() -> dict[str, Any]:
    client = _load_custom_oauth_client()
    if client is None:
        raise RuntimeError(
            f"Missing custom OAuth client JSON at {_config_dir() / 'google-oauth.json'}."
        )
    client_id, client_secret = client
    verifier = base64.urlsafe_b64encode(secrets.token_bytes(32)).rstrip(b"=").decode("ascii")
    challenge = (
        base64.urlsafe_b64encode(hashlib.sha256(verifier.encode("ascii")).digest())
        .rstrip(b"=")
        .decode("ascii")
    )
    state = secrets.token_urlsafe(16)
    result_box: dict[str, str | None] = {"code": None, "error": None}
    done = threading.Event()

    class _Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:  # noqa: N802
            parsed = urllib.parse.urlsplit(self.path)
            params = urllib.parse.parse_qs(parsed.query)
            if params.get("state", [None])[0] != state:
                result_box["error"] = "OAuth state mismatch"
            elif "error" in params:
                result_box["error"] = params["error"][0]
            else:
                result_box["code"] = params.get("code", [None])[0]
            body = b"<html><body><h3>Turbobook Google sign-in complete.</h3><p>You can close this tab.</p></body></html>"
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            done.set()

        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return

    server = http.server.HTTPServer(("127.0.0.1", 0), _Handler)
    port = server.server_address[1]
    redirect_uri = f"http://127.0.0.1:{port}/callback"
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        auth_url = "https://accounts.google.com/o/oauth2/v2/auth?" + urllib.parse.urlencode(
            {
                "client_id": client_id,
                "redirect_uri": redirect_uri,
                "response_type": "code",
                "scope": f"openid {EMAIL_SCOPE} {COLAB_SCOPE} {DRIVE_SCOPE}",
                "access_type": "offline",
                "prompt": "consent",
                "state": state,
                "code_challenge": challenge,
                "code_challenge_method": "S256",
            }
        )
        webbrowser.open(auth_url)
        if not done.wait(timeout=180):
            raise RuntimeError("Timed out waiting for Google OAuth sign-in in browser.")
    finally:
        server.shutdown()
        server.server_close()

    if result_box["error"] or not result_box["code"]:
        raise RuntimeError(f"Google OAuth sign-in failed: {result_box['error'] or 'missing code'}")

    form: dict[str, str] = {
        "client_id": client_id,
        "code": result_box["code"],
        "code_verifier": verifier,
        "grant_type": "authorization_code",
        "redirect_uri": redirect_uri,
    }
    if client_secret:
        form["client_secret"] = client_secret
    req = urllib.request.Request(
        _oauth_token_url(),
        data=urllib.parse.urlencode(form).encode("utf-8"),
        headers={"Content-Type": "application/x-www-form-urlencoded"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=15) as resp:
        tok = json.loads(resp.read().decode("utf-8"))
    tok["client_id"] = client_id
    if client_secret:
        tok["client_secret"] = client_secret
    tok["expiry"] = time.time() + int(tok.get("expires_in", 3600))
    tok["scopes"] = str(tok.get("scope", "")).split()
    encoded = json.dumps(tok)
    if not _write_keyring_secret(KEYRING_TB_SERVICE, KEYRING_TB_USER, encoded):
        token_file = _config_dir() / "google-oauth-token.json"
        token_file.parent.mkdir(parents=True, exist_ok=True)
        token_file.write_text(encoded, encoding="utf-8")
        os.chmod(token_file, 0o600)
    return {"authenticated": True, "source": "turbobook-oauth"}


# ---------------------------------------------------------------------------
# HTTP Helper for Colaboratory & Google Drive APIs
# ---------------------------------------------------------------------------


def _http_json(
    method: str,
    url: str,
    *,
    headers: dict[str, str] | None = None,
    body: Any = None,
    raw_bytes: bytes | None = None,
    timeout: float = 30.0,
    secrets_to_scrub: list[str] | None = None,
) -> Any:
    req_headers = dict(headers or {})
    data: bytes | None = raw_bytes
    if body is not None:
        data = json.dumps(body).encode("utf-8")
        req_headers.setdefault("Content-Type", "application/json")
    req = urllib.request.Request(url, data=data, headers=req_headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            payload = resp.read()
            if not payload:
                return {}
            ctype = resp.headers.get("Content-Type", "")
            if "json" in ctype or payload.lstrip().startswith((b"{", b"[")):
                return json.loads(payload.decode("utf-8"))
            return payload
    except urllib.error.HTTPError as err:
        detail = ""
        try:
            detail = err.read().decode("utf-8", errors="replace")[:512]
        except Exception:
            pass
        msg = f"HTTP {err.code} {err.reason}: {detail}".strip()
        raise RuntimeError(_scrub_text(msg, secrets_to_scrub)) from None
    except Exception as err:
        raise RuntimeError(_scrub_text(str(err), secrets_to_scrub)) from None


def _http_bytes(
    method: str,
    url: str,
    *,
    headers: dict[str, str] | None = None,
    timeout: float = 60.0,
    secrets_to_scrub: list[str] | None = None,
) -> bytes:
    req = urllib.request.Request(url, headers=dict(headers or {}), method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.read()
    except urllib.error.HTTPError as err:
        detail = ""
        try:
            detail = err.read().decode("utf-8", errors="replace")[:512]
        except Exception:
            pass
        raise RuntimeError(
            _scrub_text(f"HTTP {err.code} {err.reason}: {detail}".strip(), secrets_to_scrub)
        ) from None
    except Exception as err:
        raise RuntimeError(_scrub_text(str(err), secrets_to_scrub)) from None


# ---------------------------------------------------------------------------
# Pure-Stdlib RFC 6455 WebSocket Client (ws:// and wss://)
# ---------------------------------------------------------------------------


class _WebSocketClient:
    """Minimal, thread-safe RFC 6455 WebSocket client over Python stdlib sockets."""

    def __init__(
        self,
        url: str,
        headers: dict[str, str] | None = None,
        timeout: float = 15.0,
    ) -> None:
        parsed = urllib.parse.urlsplit(url)
        if parsed.scheme not in {"ws", "wss"}:
            raise ValueError(f"Unsupported WebSocket scheme: {parsed.scheme!r}")
        host = parsed.hostname
        if not host:
            raise ValueError("WebSocket URL missing host")
        port = parsed.port or (443 if parsed.scheme == "wss" else 80)
        path = parsed.path or "/"
        if parsed.query:
            path = f"{path}?{parsed.query}"

        raw_sock = socket.create_connection((host, port), timeout=timeout)
        if parsed.scheme == "wss":
            ctx = ssl.create_default_context()
            sock: socket.socket = ctx.wrap_socket(raw_sock, server_hostname=host)
        else:
            sock = raw_sock
        sock.settimeout(timeout)

        ws_key = base64.b64encode(secrets.token_bytes(16)).decode("ascii")
        host_header = host if (parsed.port is None) else f"{host}:{port}"
        req_lines = [
            f"GET {path} HTTP/1.1",
            f"Host: {host_header}",
            "Upgrade: websocket",
            "Connection: Upgrade",
            f"Sec-WebSocket-Key: {ws_key}",
            "Sec-WebSocket-Version: 13",
        ]
        for k, v in (headers or {}).items():
            req_lines.append(f"{k}: {v}")
        req_lines.append("\r\n")
        sock.sendall("\r\n".join(req_lines).encode("utf-8"))

        response_buf = bytearray()
        while b"\r\n\r\n" not in response_buf:
            chunk = sock.recv(4096)
            if not chunk:
                sock.close()
                raise RuntimeError("WebSocket handshake closed by server")
            response_buf.extend(chunk)
            if len(response_buf) > 65536:
                sock.close()
                raise RuntimeError("WebSocket handshake header too large")

        header_end = response_buf.index(b"\r\n\r\n")
        header_text = bytes(response_buf[:header_end]).decode("latin-1")
        self._leftover = bytes(response_buf[header_end + 4 :])
        status_line = header_text.splitlines()[0]
        if " 101 " not in status_line:
            sock.close()
            raise RuntimeError(f"WebSocket upgrade failed: {status_line}")

        expected_accept = base64.b64encode(
            hashlib.sha1((ws_key + WS_GUID).encode("ascii")).digest()
        ).decode("ascii")
        resp_headers: dict[str, str] = {}
        for line in header_text.splitlines()[1:]:
            if ":" in line:
                k, v = line.split(":", 1)
                resp_headers[k.strip().lower()] = v.strip()
        if resp_headers.get("sec-websocket-accept") != expected_accept:
            sock.close()
            raise RuntimeError("Invalid Sec-WebSocket-Accept from server")

        sock.settimeout(None)
        self._sock = sock
        self._send_lock = threading.Lock()
        self._closed = False

    def _recv_exact(self, n: int) -> bytes:
        out = bytearray()
        if self._leftover:
            take = min(n, len(self._leftover))
            out.extend(self._leftover[:take])
            self._leftover = self._leftover[take:]
        while len(out) < n:
            chunk = self._sock.recv(n - len(out))
            if not chunk:
                raise EOFError("WebSocket connection closed")
            out.extend(chunk)
        return bytes(out)

    def _send_frame(self, opcode: int, payload: bytes) -> None:
        mask_key = secrets.token_bytes(4)
        length = len(payload)
        header = bytearray([0x80 | (opcode & 0x0F)])
        if length < 126:
            header.append(0x80 | length)
        elif length < 65536:
            header.append(0x80 | 126)
            header.extend(struct.pack("!H", length))
        else:
            header.append(0x80 | 127)
            header.extend(struct.pack("!Q", length))
        header.extend(mask_key)
        masked = bytes(b ^ mask_key[i & 3] for i, b in enumerate(payload))
        with self._send_lock:
            if self._closed:
                raise RuntimeError("WebSocket is closed")
            self._sock.sendall(bytes(header) + masked)

    def send_text(self, text: str) -> None:
        self._send_frame(0x1, text.encode("utf-8"))

    def recv_text(self) -> str | None:
        fragments: list[bytes] = []
        message_opcode: int | None = None
        while True:
            head = self._recv_exact(2)
            fin = (head[0] & 0x80) != 0
            opcode = head[0] & 0x0F
            masked = (head[1] & 0x80) != 0
            length = head[1] & 0x7F
            if length == 126:
                length = struct.unpack("!H", self._recv_exact(2))[0]
            elif length == 127:
                length = struct.unpack("!Q", self._recv_exact(8))[0]
            if length > MAX_FRAME_BYTES:
                raise RuntimeError(f"WebSocket frame too large ({length} bytes)")
            mask_key = self._recv_exact(4) if masked else b""
            payload = self._recv_exact(length) if length else b""
            if masked:
                payload = bytes(b ^ mask_key[i & 3] for i, b in enumerate(payload))

            if opcode == 0x8:  # Close
                try:
                    self._send_frame(0x8, payload[:2])
                except Exception:
                    pass
                self.close()
                return None
            if opcode == 0x9:  # Ping
                try:
                    self._send_frame(0xA, payload)
                except Exception:
                    pass
                continue
            if opcode == 0xA:  # Pong
                continue
            if opcode in (0x1, 0x2):
                message_opcode = opcode
                fragments = [payload]
            elif opcode == 0x0:
                fragments.append(payload)
            else:
                continue

            if fin:
                full = b"".join(fragments)
                if message_opcode == 0x2:
                    return full.decode("utf-8", errors="replace")
                return full.decode("utf-8", errors="replace")

    def close(self) -> None:
        with self._send_lock:
            if self._closed:
                return
            self._closed = True
        try:
            self._sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        try:
            self._sock.close()
        except OSError:
            pass


# ---------------------------------------------------------------------------
# Colaboratory & Drive REST Operations
# ---------------------------------------------------------------------------


def _colab_headers(access_token: str) -> dict[str, str]:
    return {
        "Authorization": f"Bearer {access_token}",
        "Accept": "application/json",
        "X-Colab-Client-Agent": "turbobook",
    }


def _proxy_headers(proxy_token: str) -> dict[str, str]:
    return {
        "X-Colab-Runtime-Proxy-Token": proxy_token,
        "X-Colab-Client-Agent": "turbobook",
        "Accept": "application/json",
    }


def api_auth_status(params: dict[str, Any]) -> dict[str, Any]:
    colab_cli = shutil.which("colab") is not None
    gcloud = shutil.which("gcloud") is not None
    custom_oauth = _load_custom_oauth_client() is not None
    try:
        token, meta = resolve_access_token(params.get("token"))
        return {
            "authenticated": True,
            "source": meta.get("source"),
            "account": meta.get("account"),
            "scopes": meta.get("scopes") or [],
            "colab_cli_available": colab_cli,
            "gcloud_available": gcloud,
            "custom_oauth_configured": custom_oauth,
            "token_present": bool(token),
        }
    except Exception as err:
        return {
            "authenticated": False,
            "source": None,
            "account": None,
            "scopes": [],
            "colab_cli_available": colab_cli,
            "gcloud_available": gcloud,
            "custom_oauth_configured": custom_oauth,
            "error": str(err),
        }


def api_list_specs(params: dict[str, Any]) -> dict[str, Any]:
    token, _ = resolve_access_token(params.get("token"))
    url = f"{_colab_api_base()}/v1beta/runtimeSpecs"
    data = _http_json("GET", url, headers=_colab_headers(token), secrets_to_scrub=[token])
    specs = data.get("runtimeSpecs") or data.get("specs") or []
    return {"specs": specs}


def api_list_runtimes(params: dict[str, Any]) -> dict[str, Any]:
    token, _ = resolve_access_token(params.get("token"))
    url = f"{_colab_api_base()}/v1beta/runtimes"
    data = _http_json("GET", url, headers=_colab_headers(token), secrets_to_scrub=[token])
    runtimes = data.get("runtimes") or []
    sanitized = [_sanitize_runtime(rt) for rt in runtimes]
    return {"runtimes": sanitized}


def _sanitize_runtime(rt: dict[str, Any]) -> dict[str, Any]:
    out = {
        "name": rt.get("name", ""),
        "runtimeSpec": rt.get("runtimeSpec") or {},
        "version": rt.get("version"),
    }
    conn = rt.get("connectionInfo")
    if isinstance(conn, dict):
        out["connectionInfo"] = {
            "url": conn.get("url", ""),
            "expireTime": conn.get("expireTime"),
            "hasToken": bool(conn.get("token")),
        }
    return out


def api_create_runtime(params: dict[str, Any]) -> dict[str, Any]:
    token, _ = resolve_access_token(params.get("token"))
    variant = params.get("variant") or "VARIANT_CPU"
    accelerator = params.get("accelerator") or "NONE"
    shape = params.get("shape") or "SHAPE_STANDARD"
    body: dict[str, Any] = {
        "runtimeSpec": {
            "variant": variant,
            "accelerator": accelerator,
            "shape": shape,
        }
    }
    if params.get("version"):
        body["version"] = params["version"]
    url = f"{_colab_api_base()}/v1beta/runtimes"
    data = _http_json(
        "POST",
        url,
        headers=_colab_headers(token),
        body=body,
        timeout=60.0,
        secrets_to_scrub=[token],
    )
    return {"runtime": _sanitize_runtime(data)}


def api_get_runtime(params: dict[str, Any], *, include_token: bool = False) -> dict[str, Any]:
    token, _ = resolve_access_token(params.get("token"))
    runtime_name = str(params["runtime_name"]).lstrip("/")
    if not runtime_name.startswith("runtimes/"):
        runtime_name = f"runtimes/{runtime_name}"
    url = f"{_colab_api_base()}/v1beta/{runtime_name}"
    data = _http_json("GET", url, headers=_colab_headers(token), secrets_to_scrub=[token])
    return {"runtime": data if include_token else _sanitize_runtime(data)}


def api_delete_runtime(params: dict[str, Any]) -> dict[str, Any]:
    token, _ = resolve_access_token(params.get("token"))
    runtime_name = str(params["runtime_name"]).lstrip("/")
    if not runtime_name.startswith("runtimes/"):
        runtime_name = f"runtimes/{runtime_name}"
    url = f"{_colab_api_base()}/v1beta/{runtime_name}"
    _http_json("DELETE", url, headers=_colab_headers(token), secrets_to_scrub=[token])
    return {"deleted": runtime_name}


def api_upload_file(params: dict[str, Any]) -> dict[str, Any]:
    rt = api_get_runtime(params, include_token=True)["runtime"]
    conn = rt.get("connectionInfo") or {}
    base_url = str(conn.get("url") or "").rstrip("/")
    proxy_token = str(conn.get("token") or "")
    if not base_url or not proxy_token:
        raise RuntimeError("Colab runtime did not return connectionInfo")
    local_path = Path(params["local_path"])
    remote_path = str(params["remote_path"]).lstrip("/")
    raw = local_path.read_bytes()
    encoded = base64.b64encode(raw).decode("ascii")
    quoted = urllib.parse.quote(remote_path, safe="/")
    url = f"{base_url}/api/contents/{quoted}"
    _http_json(
        "PUT",
        url,
        headers=_proxy_headers(proxy_token),
        body={"type": "file", "format": "base64", "content": encoded},
        timeout=120.0,
        secrets_to_scrub=[proxy_token],
    )
    return {"remote_path": remote_path, "bytes": len(raw)}


def api_download_file(params: dict[str, Any]) -> dict[str, Any]:
    rt = api_get_runtime(params, include_token=True)["runtime"]
    conn = rt.get("connectionInfo") or {}
    base_url = str(conn.get("url") or "").rstrip("/")
    proxy_token = str(conn.get("token") or "")
    if not base_url or not proxy_token:
        raise RuntimeError("Colab runtime did not return connectionInfo")
    remote_path = str(params["remote_path"]).lstrip("/")
    local_path = Path(params["local_path"])
    quoted = urllib.parse.quote(remote_path, safe="/")
    url = f"{base_url}/files/{quoted}"
    raw = _http_bytes(
        "GET",
        url,
        headers=_proxy_headers(proxy_token),
        timeout=120.0,
        secrets_to_scrub=[proxy_token],
    )
    local_path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=local_path.parent, delete=False) as tmp:
        tmp.write(raw)
        tmp.flush()
        os.fsync(tmp.fileno())
        tmp_name = tmp.name
    os.replace(tmp_name, local_path)
    return {"local_path": str(local_path), "bytes": len(raw)}


def api_drive_list(params: dict[str, Any]) -> dict[str, Any]:
    token, _ = resolve_access_token(params.get("token"))
    query_text = str(params.get("query") or "").strip()
    limit = int(params.get("limit") or 30)
    q = (
        "(mimeType = 'application/vnd.google.colaboratory' or name contains '.ipynb') "
        "and trashed = false"
    )
    if query_text:
        safe_q = query_text.replace("\\", "\\\\").replace("'", "\\'")
        q = f"({q}) and name contains '{safe_q}'"
    qs = urllib.parse.urlencode(
        {
            "q": q,
            "orderBy": "modifiedTime desc",
            "pageSize": str(max(1, min(limit, 100))),
            "fields": "files(id,name,modifiedTime,headRevisionId,webViewLink,mimeType,size)",
        }
    )
    url = f"{_drive_api_base()}/drive/v3/files?{qs}"
    data = _http_json(
        "GET",
        url,
        headers={"Authorization": f"Bearer {token}", "Accept": "application/json"},
        secrets_to_scrub=[token],
    )
    files = data.get("files") or []
    for f in files:
        if not f.get("webViewLink") and f.get("id"):
            f["webViewLink"] = f"https://colab.research.google.com/drive/{f['id']}"
    return {"files": files}


def api_drive_get_meta(params: dict[str, Any]) -> dict[str, Any]:
    token, _ = resolve_access_token(params.get("token"))
    file_id = urllib.parse.quote(str(params["file_id"]), safe="")
    qs = urllib.parse.urlencode(
        {"fields": "id,name,modifiedTime,headRevisionId,webViewLink,mimeType,size"}
    )
    url = f"{_drive_api_base()}/drive/v3/files/{file_id}?{qs}"
    meta = _http_json(
        "GET",
        url,
        headers={"Authorization": f"Bearer {token}", "Accept": "application/json"},
        secrets_to_scrub=[token],
    )
    if not meta.get("webViewLink") and meta.get("id"):
        meta["webViewLink"] = f"https://colab.research.google.com/drive/{meta['id']}"
    return {"file": meta}


def api_drive_download(params: dict[str, Any]) -> dict[str, Any]:
    token, _ = resolve_access_token(params.get("token"))
    file_id = str(params["file_id"])
    meta = api_drive_get_meta({"file_id": file_id, "token": token})["file"]
    quoted_id = urllib.parse.quote(file_id, safe="")
    url = f"{_drive_api_base()}/drive/v3/files/{quoted_id}?alt=media"
    raw = _http_bytes(
        "GET",
        url,
        headers={"Authorization": f"Bearer {token}"},
        timeout=60.0,
        secrets_to_scrub=[token],
    )
    dest = Path(params["local_path"])
    dest.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=dest.parent, delete=False) as tmp:
        tmp.write(raw)
        tmp.flush()
        os.fsync(tmp.fileno())
        tmp_name = tmp.name
    os.replace(tmp_name, dest)
    digest = hashlib.sha256(raw).hexdigest()
    return {"file": meta, "local_path": str(dest), "sha256": digest, "bytes": len(raw)}


def api_drive_upload_update(params: dict[str, Any]) -> dict[str, Any]:
    token, _ = resolve_access_token(params.get("token"))
    file_id = str(params["file_id"])
    force = bool(params.get("force", False))
    expected_rev = params.get("expected_revision_id")
    expected_mod = params.get("expected_modified_time")

    if not force and (expected_rev or expected_mod):
        remote = api_drive_get_meta({"file_id": file_id, "token": token})["file"]
        rev_changed = expected_rev and remote.get("headRevisionId") and (
            remote.get("headRevisionId") != expected_rev
        )
        mod_changed = (
            not expected_rev
            and expected_mod
            and remote.get("modifiedTime")
            and remote.get("modifiedTime") != expected_mod
        )
        if rev_changed or mod_changed:
            return {"conflict": True, "remote": remote}

    local_path = Path(params["local_path"])
    raw = local_path.read_bytes()
    quoted_id = urllib.parse.quote(file_id, safe="")
    qs = urllib.parse.urlencode(
        {
            "uploadType": "media",
            "fields": "id,name,modifiedTime,headRevisionId,webViewLink,mimeType,size",
        }
    )
    url = f"{_drive_api_base()}/upload/drive/v3/files/{quoted_id}?{qs}"
    updated = _http_json(
        "PATCH",
        url,
        headers={
            "Authorization": f"Bearer {token}",
            "Content-Type": "application/json",
            "Accept": "application/json",
        },
        raw_bytes=raw,
        timeout=60.0,
        secrets_to_scrub=[token],
    )
    if not updated.get("webViewLink") and updated.get("id"):
        updated["webViewLink"] = f"https://colab.research.google.com/drive/{updated['id']}"
    return {
        "conflict": False,
        "file": updated,
        "sha256": hashlib.sha256(raw).hexdigest(),
        "bytes": len(raw),
    }


def api_drive_create(params: dict[str, Any]) -> dict[str, Any]:
    token, _ = resolve_access_token(params.get("token"))
    local_path = Path(params["local_path"])
    name = str(params.get("name") or local_path.name)
    if not name.endswith(".ipynb"):
        name = f"{name}.ipynb"
    raw = local_path.read_bytes()

    metadata: dict[str, Any] = {
        "name": name,
        "mimeType": "application/vnd.google.colaboratory",
    }
    folder_id = params.get("folder_id")
    if folder_id:
        metadata["parents"] = [str(folder_id)]

    boundary = f"turbobook_{secrets.token_hex(12)}"
    body_parts = [
        f"--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n".encode("utf-8"),
        json.dumps(metadata).encode("utf-8"),
        f"\r\n--{boundary}\r\nContent-Type: application/json\r\n\r\n".encode("utf-8"),
        raw,
        f"\r\n--{boundary}--\r\n".encode("utf-8"),
    ]
    body = b"".join(body_parts)
    qs = urllib.parse.urlencode(
        {
            "uploadType": "multipart",
            "fields": "id,name,modifiedTime,headRevisionId,webViewLink,mimeType,size",
        }
    )
    url = f"{_drive_api_base()}/upload/drive/v3/files?{qs}"
    created = _http_json(
        "POST",
        url,
        headers={
            "Authorization": f"Bearer {token}",
            "Content-Type": f"multipart/related; boundary={boundary}",
            "Accept": "application/json",
        },
        raw_bytes=body,
        timeout=60.0,
        secrets_to_scrub=[token],
    )
    if not created.get("webViewLink") and created.get("id"):
        created["webViewLink"] = f"https://colab.research.google.com/drive/{created['id']}"
    return {
        "file": created,
        "sha256": hashlib.sha256(raw).hexdigest(),
        "bytes": len(raw),
    }


def run_api_mode() -> int:
    raw = sys.stdin.read()
    try:
        req = json.loads(raw)
        action = req.get("action")
        params = req.get("params") or {}
        dispatch = {
            "auth_status": api_auth_status,
            "auth_oauth_login": lambda _: _run_pkce_oauth_login(),
            "auth_logout": _api_auth_logout,
            "list_specs": api_list_specs,
            "list_runtimes": api_list_runtimes,
            "create_runtime": api_create_runtime,
            "get_runtime": api_get_runtime,
            "delete_runtime": api_delete_runtime,
            "upload_file": api_upload_file,
            "download_file": api_download_file,
            "drive_list": api_drive_list,
            "drive_get_meta": api_drive_get_meta,
            "drive_download": api_drive_download,
            "drive_upload_update": api_drive_upload_update,
            "drive_create": api_drive_create,
        }
        handler = dispatch.get(action)
        if handler is None:
            raise ValueError(f"Unknown Colab API action: {action!r}")
        result = handler(params)
        sys.stdout.write(json.dumps({"ok": True, "data": result}) + "\n")
        sys.stdout.flush()
        return 0
    except Exception as err:
        sys.stdout.write(json.dumps({"ok": False, "error": _scrub_text(str(err))}) + "\n")
        sys.stdout.flush()
        return 0


def _api_auth_logout(_: dict[str, Any]) -> dict[str, Any]:
    _delete_keyring_secret(KEYRING_TB_SERVICE, KEYRING_TB_USER)
    token_file = _config_dir() / "google-oauth-token.json"
    if token_file.exists():
        token_file.unlink()
    return {"logged_out": True}


# ---------------------------------------------------------------------------
# Remote Colab Jupyter Kernel Worker (Turbobook Socketpair Protocol)
# ---------------------------------------------------------------------------

_REMOTE_INFO_CODE = """
import json as _tb_j, os as _tb_o, resource as _tb_r, sys as _tb_s
_tb_rss = _tb_r.getrusage(_tb_r.RUSAGE_SELF).ru_maxrss
if _tb_s.platform.startswith("linux"):
    _tb_rss *= 1024
print("__TB_INFO__" + _tb_j.dumps({
    "pid": _tb_o.getpid(),
    "python_version": f"{_tb_s.version_info.major}.{_tb_s.version_info.minor}.{_tb_s.version_info.micro}",
    "rss_bytes": int(_tb_rss),
}))
""".strip()

_REMOTE_VARS_CODE = """
import json as _tb_j, types as _tb_t
_tb_skip = {"In", "Out", "get_ipython", "exit", "quit", "open", "display"}
_tb_out = []
for _tb_k, _tb_v in list(globals().items()):
    if _tb_k.startswith("_") or _tb_k in _tb_skip or isinstance(_tb_v, _tb_t.ModuleType):
        continue
    _tb_ty = type(_tb_v).__name__
    _tb_mod = getattr(type(_tb_v), "__module__", None)
    _tb_shape = None
    _tb_cols = []
    try:
        if hasattr(_tb_v, "shape") and isinstance(_tb_v.shape, tuple):
            _tb_shape = f"({', '.join(str(x) for x in _tb_v.shape)})"
        elif isinstance(_tb_v, (list, tuple, dict, set)):
            _tb_shape = f"({len(_tb_v)},)"
    except Exception:
        pass
    try:
        if hasattr(_tb_v, "dtypes") and hasattr(_tb_v, "columns"):
            _tb_cols = [[str(c), str(_tb_v.dtypes[c])] for c in list(_tb_v.columns)[:32]]
        elif hasattr(_tb_v, "schema") and isinstance(_tb_v.schema, dict):
            _tb_cols = [[str(c), str(dt)] for c, dt in list(_tb_v.schema.items())[:32]]
    except Exception:
        pass
    try:
        _tb_prev = repr(_tb_v)[:160]
    except Exception:
        _tb_prev = f"<{_tb_ty}>"
    _tb_out.append({
        "name": _tb_k,
        "type_name": _tb_ty,
        "module": _tb_mod if _tb_mod != "builtins" else None,
        "shape": _tb_shape,
        "preview": _tb_prev,
        "columns": _tb_cols,
    })
    if len(_tb_out) >= 200:
        break
print("__TB_VARS__" + _tb_j.dumps(_tb_out))
""".strip()


def _jupyter_output_to_turbobook(
    msg_type: str, content: dict[str, Any], secrets_to_scrub: list[str]
) -> dict[str, Any] | None:
    if msg_type == "stream":
        name = content.get("name", "stdout")
        if name not in ("stdout", "stderr"):
            name = "stdout"
        text = _clip(_scrub_text(str(content.get("text", "")), secrets_to_scrub))
        return {"type": name, "name": name, "text": text}

    if msg_type in ("execute_result", "display_data"):
        raw_data = content.get("data") or {}
        data: dict[str, str] = {}
        for mime, val in raw_data.items():
            if isinstance(val, str):
                data[mime] = _clip(_scrub_text(val, secrets_to_scrub))
            elif isinstance(val, list) and all(isinstance(x, str) for x in val):
                data[mime] = _clip(_scrub_text("".join(val), secrets_to_scrub))
            else:
                data[mime] = _clip(_scrub_text(json.dumps(val), secrets_to_scrub))
        text = data.get("text/plain")
        return {
            "type": msg_type,
            "text": text,
            "data": data,
        }

    if msg_type == "error":
        ename = _scrub_text(str(content.get("ename", "Error")), secrets_to_scrub)
        evalue = _scrub_text(str(content.get("evalue", "")), secrets_to_scrub)
        tb = [
            _scrub_text(str(line), secrets_to_scrub) for line in (content.get("traceback") or [])
        ]
        summary = f"{ename}: {evalue}" if evalue else ename
        return {
            "type": "error",
            "ename": ename,
            "evalue": evalue,
            "text": summary,
            "traceback": tb,
        }
    return None


class _ColabKernelBridge:
    def __init__(self, connection: socket.socket) -> None:
        self.connection = connection
        self.events: queue.Queue[dict[str, Any] | None] = queue.Queue()
        self.access_token = ""
        self.runtime_name = ""
        self.proxy_url = ""
        self.proxy_token = ""
        self.proxy_expire_ts: float | None = None
        self.kernel_id = ""
        self.session_id = uuid.uuid4().hex
        self.ws: _WebSocketClient | None = None
        self.stop_event = threading.Event()
        self._lock = threading.Lock()
        self._active_run: str | None = None
        self._active_msg_id: str | None = None
        self._active_done = threading.Event()
        self._active_outcome = "succeeded"
        self._active_saw_error = False
        self._pending_rpc: dict[str, dict[str, Any]] = {}
        self._last_rss: int | None = None

    def _secrets(self) -> list[str]:
        return [s for s in (self.access_token, self.proxy_token) if s]

    def _writer_loop(self) -> None:
        try:
            while True:
                item = self.events.get()
                if item is None:
                    return
                frame = json.dumps(item, separators=(",", ":")).encode("utf-8") + b"\n"
                self.connection.sendall(frame)
        except OSError:
            return

    def _refresh_runtime_connection(self) -> None:
        token, _ = resolve_access_token(self.access_token or None)
        self.access_token = token
        rt = api_get_runtime(
            {"runtime_name": self.runtime_name, "token": token}, include_token=True
        )["runtime"]
        conn = rt.get("connectionInfo") or {}
        url = str(conn.get("url") or "").rstrip("/")
        ptok = str(conn.get("token") or "")
        if not url or not ptok:
            raise RuntimeError("Colab runtime connectionInfo missing url or token")
        self.proxy_url = url
        self.proxy_token = ptok
        self.proxy_expire_ts = _parse_iso_timestamp(conn.get("expireTime"))

    def _open_kernel_and_ws(self, *, restart: bool = False) -> None:
        if self.kernel_id and restart:
            try:
                _http_json(
                    "POST",
                    f"{self.proxy_url}/api/kernels/{self.kernel_id}/restart",
                    headers=_proxy_headers(self.proxy_token),
                    timeout=20.0,
                    secrets_to_scrub=self._secrets(),
                )
            except Exception:
                self.kernel_id = ""

        if not self.kernel_id:
            resp = _http_json(
                "POST",
                f"{self.proxy_url}/api/kernels",
                headers=_proxy_headers(self.proxy_token),
                body={"name": "python3"},
                timeout=30.0,
                secrets_to_scrub=self._secrets(),
            )
            kid = resp.get("id")
            if not kid:
                raise RuntimeError("Colab Jupyter proxy did not return a kernel id")
            self.kernel_id = str(kid)

        parsed = urllib.parse.urlsplit(self.proxy_url)
        ws_scheme = "wss" if parsed.scheme == "https" else "ws"
        base_path = parsed.path.rstrip("/")
        qs = urllib.parse.urlencode(
            {
                "session_id": self.session_id,
                "colab-runtime-proxy-token": self.proxy_token,
                "colab-client-agent": "turbobook",
            }
        )
        ws_url = f"{ws_scheme}://{parsed.netloc}{base_path}/api/kernels/{self.kernel_id}/channels?{qs}"
        try:
            self.ws = _WebSocketClient(
                ws_url, headers=_proxy_headers(self.proxy_token), timeout=20.0
            )
        except Exception:
            if not restart:
                # Existing kernel_id may have expired on the remote VM; allocate a fresh one.
                resp = _http_json(
                    "POST",
                    f"{self.proxy_url}/api/kernels",
                    headers=_proxy_headers(self.proxy_token),
                    body={"name": "python3"},
                    timeout=30.0,
                    secrets_to_scrub=self._secrets(),
                )
                kid = resp.get("id")
                if not kid:
                    raise
                self.kernel_id = str(kid)
                ws_url = f"{ws_scheme}://{parsed.netloc}{base_path}/api/kernels/{self.kernel_id}/channels?{qs}"
                self.ws = _WebSocketClient(
                    ws_url, headers=_proxy_headers(self.proxy_token), timeout=20.0
                )
            else:
                raise

    def _send_jupyter(
        self,
        channel: str,
        msg_type: str,
        content: dict[str, Any],
        *,
        parent_header: dict[str, Any] | None = None,
    ) -> str:
        msg_id = uuid.uuid4().hex
        msg = {
            "channel": channel,
            "header": {
                "msg_id": msg_id,
                "username": "turbobook",
                "session": self.session_id,
                "msg_type": msg_type,
                "version": "5.3",
                "date": datetime.datetime.now(datetime.timezone.utc).isoformat(),
            },
            "parent_header": parent_header or {},
            "metadata": {},
            "content": content,
        }
        assert self.ws is not None
        self.ws.send_text(json.dumps(msg))
        return msg_id

    def _ws_reader_loop(self) -> None:
        try:
            while not self.stop_event.is_set() and self.ws is not None:
                raw = self.ws.recv_text()
                if raw is None:
                    if not self.stop_event.is_set() and self._active_run is not None:
                        self._active_outcome = "failed"
                    break
                try:
                    msg = json.loads(raw)
                except json.JSONDecodeError:
                    continue
                self._dispatch_jupyter_msg(msg)
        except Exception as err:
            if not self.stop_event.is_set():
                if self._active_run is not None:
                    self._active_outcome = "failed"
                self.events.put(
                    {
                        "event": "startup_error",
                        "message": _scrub_text(f"Colab kernel disconnected: {err}", self._secrets()),
                    }
                )
        finally:
            self._active_done.set()
            with self._lock:
                for entry in self._pending_rpc.values():
                    entry["done"].set()

    def _dispatch_jupyter_msg(self, msg: dict[str, Any]) -> None:
        header = msg.get("header") or {}
        parent = msg.get("parent_header") or {}
        msg_type = header.get("msg_type", "")
        parent_id = parent.get("msg_id", "")
        content = msg.get("content") or {}

        with self._lock:
            rpc = self._pending_rpc.get(parent_id)
            active_run = self._active_run if parent_id == self._active_msg_id else None

        if rpc is not None:
            if msg_type == "stream":
                rpc.setdefault("stdout", []).append(str(content.get("text", "")))
            elif msg_type == "complete_reply":
                rpc["reply"] = content
                rpc["done"].set()
            elif msg_type == "execute_reply":
                rpc["reply"] = content
                rpc["done"].set()
            return

        if active_run is None:
            return

        if msg_type == "input_request":
            self.events.put(
                {
                    "event": "stdin_request",
                    "run": active_run,
                    "prompt": str(content.get("prompt", "")),
                    "password": bool(content.get("password", False)),
                }
            )
            return

        if msg_type == "execute_reply":
            status = content.get("status", "ok")
            if status == "ok":
                self._active_outcome = "succeeded"
            elif status == "abort" or content.get("ename") == "KeyboardInterrupt":
                self._active_outcome = "interrupted"
            else:
                self._active_outcome = "failed"
                if not self._active_saw_error and content.get("ename"):
                    mapped_err = _jupyter_output_to_turbobook("error", content, self._secrets())
                    if mapped_err is not None:
                        self.events.put({"event": "output", "run": active_run, "output": mapped_err})
            self._active_done.set()
            return

        if msg_type == "error":
            self._active_saw_error = True
            if content.get("ename") == "KeyboardInterrupt":
                self._active_outcome = "interrupted"

        mapped = _jupyter_output_to_turbobook(msg_type, content, self._secrets())
        if mapped is not None:
            self.events.put({"event": "output", "run": active_run, "output": mapped})

    def _refresh_loop(self) -> None:
        while not self.stop_event.wait(30.0):
            if (
                self.runtime_name
                and self.proxy_expire_ts is not None
                and (self.proxy_expire_ts - time.time()) <= PROXY_REFRESH_MARGIN_SECS
            ):
                try:
                    self._refresh_runtime_connection()
                except Exception:
                    pass

    def _silent_exec(self, code: str, timeout: float = 10.0) -> str:
        done = threading.Event()
        slot: dict[str, Any] = {"done": done, "stdout": [], "reply": None}
        msg_id = uuid.uuid4().hex
        with self._lock:
            self._pending_rpc[msg_id] = slot
        try:
            msg = {
                "channel": "shell",
                "header": {
                    "msg_id": msg_id,
                    "username": "turbobook",
                    "session": self.session_id,
                    "msg_type": "execute_request",
                    "version": "5.3",
                    "date": datetime.datetime.now(datetime.timezone.utc).isoformat(),
                },
                "parent_header": {},
                "metadata": {},
                "content": {
                    "code": code,
                    "silent": True,
                    "store_history": False,
                    "user_expressions": {},
                    "allow_stdin": False,
                    "stop_on_error": True,
                },
            }
            assert self.ws is not None
            self.ws.send_text(json.dumps(msg))
            done.wait(timeout=timeout)
            return "".join(slot["stdout"])
        finally:
            with self._lock:
                self._pending_rpc.pop(msg_id, None)

    def connect(self, cfg: dict[str, Any]) -> None:
        self.access_token = str(cfg.get("access_token") or "")
        self.runtime_name = str(cfg.get("runtime_name") or "")
        self.proxy_url = str(cfg.get("proxy_url") or "").rstrip("/")
        self.proxy_token = str(cfg.get("proxy_token") or "")
        self.kernel_id = str(cfg.get("kernel_id") or "")
        restart = bool(cfg.get("restart", False))
        self.proxy_expire_ts = _parse_iso_timestamp(cfg.get("expire_time"))

        if not self.proxy_url or not self.proxy_token:
            if not self.runtime_name:
                raise RuntimeError("Colab connect requires runtime_name or proxy_url/proxy_token")
            self._refresh_runtime_connection()

        self._open_kernel_and_ws(restart=restart)
        threading.Thread(target=self._ws_reader_loop, daemon=True).start()
        threading.Thread(target=self._refresh_loop, daemon=True).start()

        info: dict[str, Any] = {}
        try:
            out = self._silent_exec(_REMOTE_INFO_CODE, timeout=8.0)
            for line in out.splitlines():
                if line.startswith("__TB_INFO__"):
                    info = json.loads(line[len("__TB_INFO__") :])
                    break
        except Exception:
            pass

        self._last_rss = info.get("rss_bytes")
        self.events.put(
            {
                "event": "ready",
                "version": 2,
                "pid": info.get("pid") or os.getpid(),
                "python_version": info.get("python_version") or "3.12 (Colab)",
                "rss_bytes": self._last_rss,
                "kernel_id": self.kernel_id,
            }
        )

    def _handle_execute(self, run: str, source: str) -> None:
        self._active_done.clear()
        self._active_outcome = "succeeded"
        self._active_saw_error = False
        msg_id = uuid.uuid4().hex
        with self._lock:
            self._active_run = run
            self._active_msg_id = msg_id
        try:
            msg = {
                "channel": "shell",
                "header": {
                    "msg_id": msg_id,
                    "username": "turbobook",
                    "session": self.session_id,
                    "msg_type": "execute_request",
                    "version": "5.3",
                    "date": datetime.datetime.now(datetime.timezone.utc).isoformat(),
                },
                "parent_header": {},
                "metadata": {},
                "content": {
                    "code": source,
                    "silent": False,
                    "store_history": True,
                    "user_expressions": {},
                    "allow_stdin": True,
                    "stop_on_error": True,
                },
            }
            assert self.ws is not None
            self.ws.send_text(json.dumps(msg))
            self._active_done.wait()
        except Exception as err:
            self._active_outcome = "failed"
            self.events.put(
                {
                    "event": "output",
                    "run": run,
                    "output": {
                        "type": "error",
                        "ename": type(err).__name__,
                        "evalue": _scrub_text(str(err), self._secrets()),
                        "text": _scrub_text(f"{type(err).__name__}: {err}", self._secrets()),
                        "traceback": [],
                    },
                }
            )
        finally:
            with self._lock:
                self._active_run = None
                self._active_msg_id = None
            self.events.put(
                {
                    "event": "finished",
                    "run": run,
                    "outcome": self._active_outcome,
                    "rss_bytes": self._last_rss,
                }
            )

    def _handle_interrupt(self) -> None:
        if not self.proxy_url or not self.kernel_id:
            return
        try:
            _http_json(
                "POST",
                f"{self.proxy_url}/api/kernels/{self.kernel_id}/interrupt",
                headers=_proxy_headers(self.proxy_token),
                timeout=10.0,
                secrets_to_scrub=self._secrets(),
            )
        except Exception:
            pass

    def _handle_stdin_reply(self, text: str | None) -> None:
        if self.ws is None:
            return
        try:
            self._send_jupyter("stdin", "input_reply", {"value": "" if text is None else text})
        except Exception:
            pass

    def _handle_inspect_vars(self, request_id: str) -> None:
        variables: list[dict[str, Any]] = []
        try:
            out = self._silent_exec(_REMOTE_VARS_CODE, timeout=6.0)
            for line in out.splitlines():
                if line.startswith("__TB_VARS__"):
                    variables = json.loads(line[len("__TB_VARS__") :])
                    break
        except Exception:
            variables = []
        self.events.put({"event": "variables", "request_id": request_id, "variables": variables})

    def _handle_complete(self, request_id: str, code: str, line: int, col: int) -> None:
        lines = code.splitlines(keepends=True)
        cursor_pos = sum(len(lines[i]) for i in range(min(line, len(lines)))) + col
        cursor_pos = min(cursor_pos, len(code))
        done = threading.Event()
        slot: dict[str, Any] = {"done": done, "reply": None}
        msg_id = uuid.uuid4().hex
        with self._lock:
            self._pending_rpc[msg_id] = slot
        items: list[dict[str, Any]] = []
        try:
            msg = {
                "channel": "shell",
                "header": {
                    "msg_id": msg_id,
                    "username": "turbobook",
                    "session": self.session_id,
                    "msg_type": "complete_request",
                    "version": "5.3",
                    "date": datetime.datetime.now(datetime.timezone.utc).isoformat(),
                },
                "parent_header": {},
                "metadata": {},
                "content": {"code": code, "cursor_pos": cursor_pos},
            }
            assert self.ws is not None
            self.ws.send_text(json.dumps(msg))
            done.wait(timeout=3.0)
            reply = slot.get("reply") or {}
            matches = reply.get("matches") or []
            meta_types = {
                entry.get("text"): entry.get("type", "")
                for entry in (reply.get("metadata") or {}).get("_jupyter_types_experimental", [])
                if isinstance(entry, dict)
            }
            for label in matches[:80]:
                if isinstance(label, str):
                    items.append(
                        {
                            "label": label,
                            "kind": meta_types.get(label, "variable"),
                            "source": "runtime",
                        }
                    )
        except Exception:
            items = []
        finally:
            with self._lock:
                self._pending_rpc.pop(msg_id, None)
        self.events.put({"event": "completions", "request_id": request_id, "items": items})

    def _handle_execute_sql(
        self, run: str, sql: str, connection: dict[str, Any] | None, into: str | None
    ) -> None:
        # Execute SQL inside the remote Colab kernel via DuckDB / SQLite stdlib fallback
        # and display a standard Turbobook table payload.
        payload = json.dumps({"sql": sql, "connection": connection, "into": into})
        code = f"""
import json as _tb_j, sqlite3 as _tb_sq
_tb_req = _tb_j.loads({payload!r})
_tb_conn_spec = _tb_req.get("connection") or {{"type": "duckdb", "path": ":memory:"}}
_tb_kind = _tb_conn_spec.get("type", "duckdb")
if _tb_kind == "sqlite":
    _tb_c = _tb_sq.connect(_tb_conn_spec.get("path") or ":memory:")
    _tb_cur = _tb_c.execute(_tb_req["sql"])
    _tb_cols = [{{"name": d[0], "dtype": "text"}} for d in (_tb_cur.description or [])]
    _tb_rows = [list(r) for r in (_tb_cur.fetchall() if _tb_cur.description else [])]
    _tb_c.commit()
    _tb_c.close()
else:
    import duckdb as _tb_d
    _tb_c = _tb_d.connect(_tb_conn_spec.get("path") or ":memory:")
    _tb_rel = _tb_c.execute(_tb_req["sql"])
    _tb_cols = [{{"name": d[0], "dtype": str(d[1])}} for d in (_tb_rel.description or [])]
    _tb_rows = [list(r) for r in (_tb_rel.fetchall() if _tb_rel.description else [])]
_tb_into = _tb_req.get("into")
if _tb_into and _tb_into.isidentifier():
    try:
        import pandas as _tb_pd
        globals()[_tb_into] = _tb_pd.DataFrame(_tb_rows, columns=[c["name"] for c in _tb_cols])
    except Exception:
        globals()[_tb_into] = [dict(zip([c["name"] for c in _tb_cols], r)) for r in _tb_rows]
_tb_tbl = {{
    "columns": _tb_cols[:32],
    "rows": _tb_rows[:100],
    "total_rows": len(_tb_rows),
    "total_columns": len(_tb_cols),
    "omitted_rows": max(0, len(_tb_rows) - 100),
    "omitted_columns": max(0, len(_tb_cols) - 32),
    "truncated_values": 0,
}}
from IPython.display import display as _tb_disp
_tb_disp({{"application/vnd.turbobook.table+json": _tb_j.dumps(_tb_tbl), "text/plain": f"Table ({{len(_tb_rows)}} rows x {{len(_tb_cols)}} cols)"}}, raw=True)
""".strip()
        self._handle_execute(run, code)

    def serve(self) -> None:
        writer = threading.Thread(target=self._writer_loop, daemon=True)
        writer.start()
        reader = self.connection.makefile("rb")
        try:
            first_line = reader.readline()
            if not first_line:
                return
            first_msg = json.loads(first_line.decode("utf-8"))
            if first_msg.get("command") != "connect":
                self.events.put(
                    {
                        "event": "startup_error",
                        "message": "Expected initial connect command for Colab worker",
                    }
                )
                return
            try:
                self.connect(first_msg)
            except Exception as err:
                self.events.put(
                    {
                        "event": "startup_error",
                        "message": _scrub_text(str(err), self._secrets()),
                    }
                )
                return

            exec_queue: queue.Queue[dict[str, Any] | None] = queue.Queue()

            def _exec_loop() -> None:
                while True:
                    cmd = exec_queue.get()
                    if cmd is None:
                        return
                    kind = cmd.get("command")
                    if kind == "execute":
                        self._handle_execute(str(cmd["run"]), str(cmd.get("source", "")))
                    elif kind == "execute_sql":
                        self._handle_execute_sql(
                            str(cmd["run"]),
                            str(cmd.get("sql", "")),
                            cmd.get("connection"),
                            cmd.get("into"),
                        )

            exec_thread = threading.Thread(target=_exec_loop, daemon=True)
            exec_thread.start()

            while True:
                line = reader.readline()
                if not line:
                    break
                cmd = json.loads(line.decode("utf-8"))
                kind = cmd.get("command")
                if kind in ("execute", "execute_sql"):
                    exec_queue.put(cmd)
                elif kind == "interrupt":
                    threading.Thread(target=self._handle_interrupt, daemon=True).start()
                elif kind == "stdin_reply":
                    self._handle_stdin_reply(cmd.get("text"))
                elif kind == "inspect_vars":
                    threading.Thread(
                        target=self._handle_inspect_vars,
                        args=(str(cmd["request_id"]),),
                        daemon=True,
                    ).start()
                elif kind == "complete":
                    threading.Thread(
                        target=self._handle_complete,
                        args=(
                            str(cmd["request_id"]),
                            str(cmd.get("code", "")),
                            int(cmd.get("line", 0)),
                            int(cmd.get("col", 0)),
                        ),
                        daemon=True,
                    ).start()
                elif kind == "introspect_schema":
                    self.events.put(
                        {
                            "event": "schema",
                            "request_id": str(cmd["request_id"]),
                            "tables": [],
                        }
                    )
                elif kind == "widget_update":
                    pass
            exec_queue.put(None)
        finally:
            self.stop_event.set()
            if self.ws is not None:
                self.ws.close()
            self.events.put(None)
            writer.join(timeout=2)


def main() -> NoReturn:
    if len(sys.argv) >= 2 and sys.argv[1] == "--api":
        raise SystemExit(run_api_mode())
    if len(sys.argv) < 2:
        raise SystemExit("Usage: colab_worker.py [--api | <socket_fd>]")
    with socket.socket(fileno=int(sys.argv[1])) as connection:
        _ColabKernelBridge(connection).serve()
    raise SystemExit(0)


if __name__ == "__main__":
    main()
