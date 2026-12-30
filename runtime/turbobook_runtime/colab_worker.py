"""Self-contained Google Colab & Drive bridge worker for Turbobook.

The public REST client uses the Python standard library. Personal Colab sessions
can also use the Google CLI from its own isolated Python environment.

Two execution modes:
1. `--api`: Reads a single JSON request from stdin, performs an authenticated
   Colaboratory or Google Drive REST call, and prints a single JSON reply to stdout.
2. `<socket_fd>`: Runs as a Turbobook worker over a private AF_UNIX socketpair,
   speaking the exact same NDJSON protocol as `worker.py` while proxying execution,
   streaming outputs, stdin, interrupts, variables, completions, and SQL to a remote
   Google Colab Jupyter kernel over RFC 6455 WebSockets.
"""

import base64
import contextlib
import datetime
import hashlib
import http.server
import importlib.util
import json
import logging
import os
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
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from http import HTTPStatus
from pathlib import Path
from typing import Any, NamedTuple, NoReturn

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
MAX_TEXT_BYTES = 1024 * 1024
MAX_FRAME_BYTES = 8 * 1024 * 1024
MAX_PNG_BYTES = 2 * 1024 * 1024
MAX_PNG_B64_BYTES = 4 * ((MAX_PNG_BYTES + 2) // 3)
MAX_EVALUE_BYTES = 4096
MAX_TB_LINE_BYTES = 2048
MAX_TB_LINES = 20
MAX_STDIN_PROMPT_BYTES = 4096
MAX_WS_FRAGMENTS = 1024
PROXY_REFRESH_MARGIN_SECS = 300
MAX_EXPLORATIONS = 4
EXPERIMENT_TIMEOUT = 120.0
_SQL_ERROR = "Colab supports DuckDB and SQLite with a runtime file path or :memory: only."
KERNEL_CREATE_TIMEOUT = 30.0
KERNEL_CHANNEL_TIMEOUT = 20.0
KERNEL_DELETE_TIMEOUT = 8.0
KERNEL_CHECK_TIMEOUT = 3.0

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


def _macos_keychain() -> tuple[Any, Any] | None:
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


def _secret_tool(*args: str, input_text: str | None = None, timeout: int = 3) -> subprocess.CompletedProcess[str] | None:
    if not (sys.platform.startswith("linux") and shutil.which("secret-tool")):
        return None
    try:
        return subprocess.run(
            ["secret-tool", *args], input=input_text, capture_output=True, text=True, timeout=timeout, check=False,
        )
    except Exception:
        return None


def _read_keyring_secret(service: str, account: str) -> str | None:
    if sys.platform == "darwin":
        kc = _macos_keychain()
        if kc is None:
            return None
        try:
            import ctypes as ct

            sec, _cf = kc
            svc, acct = service.encode("utf-8"), account.encode("utf-8")
            plen, pdata = ct.c_uint32(), ct.c_void_p()
            if sec.SecKeychainFindGenericPassword(
                None, len(svc), svc, len(acct), acct, ct.byref(plen), ct.byref(pdata), None
            ) == 0:
                try:
                    if pdata.value and plen.value:
                        return ct.string_at(pdata.value, plen.value).decode("utf-8", errors="replace").strip() or None
                finally:
                    if pdata.value:
                        sec.SecKeychainItemFreeContent(None, pdata)
        except Exception:
            return None
        return None
    proc = _secret_tool("lookup", "service", service, "username", account)
    return proc.stdout.strip() if proc is not None and proc.returncode == 0 and proc.stdout.strip() else None


_KEYRING_LABEL_RE = re.compile(r"^[A-Za-z0-9._-]+$")


def _write_atomic_file(path: Path, data: bytes, *, mode: int = 0o600) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path: Path | None = None
    try:
        for _ in range(16):
            candidate = path.parent / f".{path.name}.{secrets.token_hex(8)}.tmp"
            try:
                fd = os.open(candidate, os.O_WRONLY | os.O_CREAT | os.O_EXCL, mode)
            except FileExistsError:
                continue
            tmp_path = candidate
            with os.fdopen(fd, "wb") as handle:
                handle.write(data)
                handle.flush()
                os.fsync(handle.fileno())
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
        kc = _macos_keychain()
        if kc is None:
            return False
        try:
            import ctypes as ct

            sec, cf = kc
            svc, acct, raw = service.encode("utf-8"), account.encode("utf-8"), secret.encode("utf-8")
            st = sec.SecKeychainAddGenericPassword(None, len(svc), svc, len(acct), acct, len(raw), raw, None)
            if st == 0:
                return True
            if st == -25299:  # errSecDuplicateItem
                item = ct.c_void_p()
                if sec.SecKeychainFindGenericPassword(
                    None, len(svc), svc, len(acct), acct, None, None, ct.byref(item)
                ) == 0 and item.value:
                    try:
                        return sec.SecKeychainItemModifyAttributesAndData(item, None, len(raw), raw) == 0
                    finally:
                        cf.CFRelease(item)
        except Exception:
            return False
        return False
    proc = _secret_tool(
        "store", "--label=Turbobook Google OAuth", "service", service, "username", account,
        input_text=secret, timeout=5,
    )
    return proc is not None and proc.returncode == 0


def _delete_keyring_secret(service: str, account: str) -> bool:
    if sys.platform == "darwin":
        kc = _macos_keychain()
        if kc is None:
            return False
        try:
            import ctypes as ct

            sec, cf = kc
            svc, acct = service.encode("utf-8"), account.encode("utf-8")
            item = ct.c_void_p()
            st = sec.SecKeychainFindGenericPassword(
                None, len(svc), svc, len(acct), acct, None, None, ct.byref(item)
            )
            if st == -25300:  # errSecItemNotFound
                return True
            if st == 0 and item.value:
                try:
                    return sec.SecKeychainItemDelete(item) == 0
                finally:
                    cf.CFRelease(item)
        except Exception:
            return False
        return False
    if sys.platform.startswith("linux") and shutil.which("secret-tool"):
        proc = _secret_tool("clear", "service", service, "username", account)
        if proc is None:
            return False
        if proc.returncode == 0:
            return True
        if proc.returncode == 1 and not (proc.stderr or "").strip():
            probe = _secret_tool("lookup", "service", service, "username", account)
            return (
                probe is not None and probe.returncode == 1
                and not (probe.stderr or "").strip() and not (probe.stdout or "").strip()
            )
        return False
    return True


def _save_custom_oauth_token(obj: dict[str, Any]) -> None:
    encoded = json.dumps(obj)
    token_file = _config_dir() / "google-oauth-token.json"
    if _write_keyring_secret(KEYRING_TB_SERVICE, KEYRING_TB_USER, encoded):
        with contextlib.suppress(OSError):
            token_file.unlink(missing_ok=True)
        return
    _write_atomic_file(token_file, encoded.encode("utf-8"), mode=0o600)
    # Remove any stale keychain entry so the newer fallback file wins on read.
    _delete_keyring_secret(KEYRING_TB_SERVICE, KEYRING_TB_USER)


def _config_dir() -> Path:
    override = os.environ.get("TURBOBOOK_CONFIG_DIR")
    if override:
        return Path(override)
    return Path.home() / ".config" / "turbobook"


def _read_oauth_file(path: Path, source: str, *, required: bool = False) -> str | None:
    try:
        return path.read_text(encoding="utf-8")
    except FileNotFoundError:
        if not required:
            return None
        raise RuntimeError(f"The configured {source} credential file is missing.") from None
    except (OSError, UnicodeError):
        raise RuntimeError(f"Cannot read the {source} credential file.") from None


def _parse_saved_oauth(raw: str, source: str, *, allow_plaintext: bool = False) -> dict[str, Any]:
    try:
        parsed = json.loads(raw)
    except json.JSONDecodeError:
        if (
            allow_plaintext
            and len(raw) > 20
            and not raw.startswith(("{", "[", "\""))
            and not any(character.isspace() for character in raw)
        ):
            return {"token": raw}
        raise RuntimeError(f"The saved {source} credential is invalid.") from None
    if not isinstance(parsed, dict):
        raise RuntimeError(f"The saved {source} credential is invalid.")
    return parsed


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
    if not isinstance(payload, dict) or not isinstance(payload.get("access_token"), str) or not payload["access_token"]:
        raise RuntimeError("OAuth token refresh did not return access_token")
    expires_in = int(payload.get("expires_in", 3600))
    payload["expiry"] = time.time() + expires_in
    return payload


def _extract_token_from_json(
    raw_obj: dict[str, Any],
    source_name: str,
    *,
    save_fn: Callable[[dict[str, Any]], object] | None = None,
) -> tuple[str, dict[str, Any]]:
    token = raw_obj.get("access_token") or raw_obj.get("token")
    expiry_ts: float | None = None
    if isinstance(raw_obj.get("expiry"), (int, float)):
        expiry_ts = float(raw_obj["expiry"])
    elif isinstance(raw_obj.get("expiry"), str):
        expiry_ts = _parse_iso_timestamp(raw_obj["expiry"])
    elif isinstance(raw_obj.get("expires_at"), (int, float)):
        expiry_ts = float(raw_obj["expires_at"])

    expired = expiry_ts is not None and time.time() >= (expiry_ts - 60)
    if isinstance(token, str) and token and not expired:
        return token, {
            "source": source_name,
            "scopes": raw_obj.get("scopes") or raw_obj.get("scope") or [],
            "account": raw_obj.get("account") or raw_obj.get("email"),
        }

    refresh_token = raw_obj.get("refresh_token")
    client_id = raw_obj.get("client_id")
    client_secret = raw_obj.get("client_secret")
    if refresh_token and client_id:
        try:
            refreshed = _refresh_oauth_token(str(client_id), str(refresh_token), client_secret)
        except (OSError, RuntimeError, ValueError):
            raise RuntimeError(f"Cannot refresh the saved {source_name} credential. Sign in again.") from None
        updated = dict(raw_obj)
        updated["access_token"] = refreshed["access_token"]
        updated["token"] = refreshed["access_token"]
        updated["expiry"] = refreshed["expiry"]
        if refreshed.get("scope"):
            updated["scopes"] = str(refreshed["scope"]).split()
        if save_fn is not None:
            try:
                save_fn(updated)
            except OSError:
                pass
        return str(refreshed["access_token"]), {
            "source": source_name,
            "scopes": updated.get("scopes") or [],
            "account": updated.get("account") or updated.get("email"),
        }
    raise RuntimeError(f"The saved {source_name} credential has no usable access token. Sign in again.")


def _resolve_colab_cli_token() -> tuple[str, dict[str, Any]] | None:
    if google_colab is not None:
        try:
            raw = keyring.get_password(KEYRING_COLAB_CLI_SERVICE, KEYRING_COLAB_CLI_USER)
        except NoKeyringError:
            raw = None
        if raw is not None:
            parsed = _parse_saved_oauth(raw, COLAB_CLI_SOURCE)
            try:
                login = Credentials.from_authorized_user_info(parsed)
            except (TypeError, ValueError):
                raise RuntimeError("The saved Colab CLI credential is invalid. Sign in with `colab sessions`.") from None
            if not login.valid:
                try:
                    login.refresh(GoogleRequest())
                except GoogleAuthError:
                    raise RuntimeError("Cannot refresh the saved Colab CLI credential. Sign in with `colab sessions`.") from None
                keyring.set_password(KEYRING_COLAB_CLI_SERVICE, KEYRING_COLAB_CLI_USER, login.to_json())
            return login.token, {
                "source": COLAB_CLI_SOURCE, "scopes": login.scopes or [], "account": login.account,
            }
    else:
        raw = _read_keyring_secret(KEYRING_COLAB_CLI_SERVICE, KEYRING_COLAB_CLI_USER)
        if raw is not None:
            return _extract_token_from_json(
                _parse_saved_oauth(raw, COLAB_CLI_SOURCE, allow_plaintext=True),
                COLAB_CLI_SOURCE,
                save_fn=lambda updated: _write_keyring_secret(
                    KEYRING_COLAB_CLI_SERVICE, KEYRING_COLAB_CLI_USER, json.dumps(updated)
                ),
            )

    legacy_file = os.environ.get("TURBOBOOK_COLAB_CLI_TOKEN_FILE")
    legacy = Path(legacy_file) if legacy_file else Path.home() / ".config" / "colab-cli" / "token.json"
    source = "google-colab-cli (file)"
    raw = _read_oauth_file(legacy, source, required=bool(legacy_file))
    if raw is None:
        return None
    return _extract_token_from_json(_parse_saved_oauth(raw, source), source)


def _resolve_custom_oauth_token() -> tuple[str, dict[str, Any]] | None:
    source = "turbobook-oauth"
    raw = _read_keyring_secret(KEYRING_TB_SERVICE, KEYRING_TB_USER)
    token_file = _config_dir() / "google-oauth-token.json"
    if raw is None:
        raw = _read_oauth_file(token_file, source)
    if raw is None:
        return None
    return _extract_token_from_json(_parse_saved_oauth(raw, source), source, save_fn=_save_custom_oauth_token)


def _resolve_adc_token() -> tuple[str, dict[str, Any]] | None:
    adc_env = os.environ.get("GOOGLE_APPLICATION_CREDENTIALS")
    cloud_config = os.environ.get("CLOUDSDK_CONFIG")
    cloud_config_dir = Path(cloud_config) if cloud_config else Path.home() / ".config" / "gcloud"
    path = Path(adc_env) if adc_env else cloud_config_dir / "application_default_credentials.json"
    source = "gcloud ADC"
    raw = _read_oauth_file(path, source, required=bool(adc_env))
    if raw is not None:
        parsed = _parse_saved_oauth(raw, source)
        if parsed.get("type") == "authorized_user":
            return _extract_token_from_json(parsed, source)

    gcloud = shutil.which("gcloud")
    if gcloud:
        commands = [(source, [gcloud, "auth", "application-default", "print-access-token"])]
        if raw is None:
            commands.append(("gcloud CLI", [gcloud, "auth", "print-access-token"]))
        for source_name, args in commands:
            try:
                proc = subprocess.run(
                    args, capture_output=True, text=True, timeout=6, check=False
                )
            except (OSError, subprocess.TimeoutExpired):
                continue
            token = proc.stdout.strip()
            if proc.returncode == 0 and token and "\n" not in token:
                return token, {"source": source_name, "scopes": [], "account": None}

    if raw is not None:
        raise RuntimeError("Cannot get an access token from the configured gcloud ADC credential.")
    return None


def resolve_access_token(explicit_token: str | None = None) -> tuple[str, dict[str, Any]]:
    if explicit_token is not None:
        if not isinstance(explicit_token, str) or not explicit_token.strip():
            raise ValueError("An explicit Colab access token must be a nonempty string.")
        return explicit_token.strip(), {"source": "explicit", "scopes": [], "account": None}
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
            if parsed.path != "/callback":
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            if not done.is_set():
                params = urllib.parse.parse_qs(parsed.query)
                if params.get("state", [None])[0] != state:
                    result_box["error"] = "OAuth state mismatch"
                elif "error" in params:
                    result_box["error"] = params["error"][0]
                else:
                    result_box["code"] = params.get("code", [None])[0]
                done.set()
            body = b"<html><body><h3>Turbobook Google sign-in complete.</h3><p>You can close this tab.</p></body></html>"
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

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
    _save_custom_oauth_token(tok)
    return {"authenticated": True, "source": "turbobook-oauth"}


# ---------------------------------------------------------------------------
# HTTP Helper for Colaboratory & Google Drive APIs
# ---------------------------------------------------------------------------


class _HttpRequestError(RuntimeError):
    def __init__(self, message: str, status: int | None = None) -> None:
        super().__init__(message)
        self.status = status


def _http_json(
    method: str,
    url: str,
    *,
    headers: dict[str, str] | None = None,
    body: Any = None,
    raw_bytes: bytes | None = None,
    timeout: float = 30.0,
    secrets_to_scrub: list[str] | None = None,
    include_http_status: bool = False,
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
            ctype = resp.headers.get("Content-Type", "")
            if not payload:
                data = {}
            elif "json" in ctype or payload.lstrip().startswith((b"{", b"[")):
                data = json.loads(payload.decode("utf-8"))
            else:
                data = payload
            return (resp.status, data) if include_http_status else data
    except urllib.error.HTTPError as err:
        detail = ""
        try:
            detail = err.read().decode("utf-8", errors="replace")[:512]
        except Exception:
            pass
        msg = f"HTTP {err.code} {err.reason}: {detail}".strip()
        raise _HttpRequestError(_scrub_text(msg, secrets_to_scrub), status=err.code) from None
    except Exception as err:
        raise _HttpRequestError(_scrub_text(str(err), secrets_to_scrub)) from None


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
            try:
                ctx = ssl.create_default_context()
                sock: socket.socket = ctx.wrap_socket(raw_sock, server_hostname=host)
            except BaseException:
                raw_sock.close()
                raise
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
        total_bytes = 0
        fragment_count = 0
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
                if message_opcode is not None:
                    raise RuntimeError("Interleaved WebSocket data frame")
                message_opcode = opcode
                fragments = [payload]
                total_bytes = len(payload)
                fragment_count = 1
            elif opcode == 0x0:
                if message_opcode is None:
                    raise RuntimeError("Unexpected WebSocket continuation frame")
                fragment_count += 1
                total_bytes += len(payload)
                if fragment_count > MAX_WS_FRAGMENTS:
                    raise RuntimeError(f"WebSocket message exceeded {MAX_WS_FRAGMENTS} fragments")
                if total_bytes > MAX_FRAME_BYTES:
                    raise RuntimeError(f"WebSocket message too large ({total_bytes} bytes)")
                fragments.append(payload)
            else:
                continue

            if fin:
                full = b"".join(fragments)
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
    return {
        "X-Colab-Runtime-Proxy-Token": proxy_token,
        "X-Colab-Client-Agent": "turbobook",
        "Accept": "application/json",
    }


def api_auth_status(params: dict[str, Any]) -> dict[str, Any]:
    colab_cli = google_colab is not None or shutil.which("colab") is not None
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
    """List personal CLI choices or eligible Cloud runtime specifications."""
    token, client = _runtime_access(params)
    if client is not None:
        # The personal service checks capacity and quota only when assigning a runtime.
        choices = (
            ("VARIANT_CPU", (google_colab.Accelerator.NONE,)),
            ("VARIANT_GPU", colab_session.GPU_ACCELERATORS.values()),
            ("VARIANT_TPU", colab_session.TPU_ACCELERATORS.values()),
        )
        return {"specs": [
            {"variant": variant, "accelerator": device.value, "shape": shape}
            for variant, devices in choices
            for device in devices
            for shape in _personal_shapes(device)
        ]}
    url = f"{_colab_api_base()}/v1beta/runtimespecs"
    data = _http_json("GET", url, headers=_colab_headers(token), secrets_to_scrub=[token])
    if not isinstance(data, dict):
        raise ValueError("Invalid Colab runtime specifications response")
    entries = data.get("runtimeSpecs", [])
    if not isinstance(entries, list):
        raise ValueError("Invalid list of Colab runtime specifications")

    specs: list[dict[str, str]] = []
    for entry in entries:
        if not isinstance(entry, dict):
            raise ValueError("Invalid Colab runtime specification")
        if entry.get("eligible") is not True:
            continue
        key = entry.get("key")
        if not isinstance(key, dict):
            raise ValueError("Eligible Colab runtime specification has no key")

        spec: dict[str, str] = {}
        for field in ("variant", "accelerator", "shape"):
            value = key.get(field)
            if not isinstance(value, str) or not value:
                raise ValueError(f"Eligible Colab runtime specification has an invalid {field}")
            spec[field] = value
        specs.append(spec)
    return {"specs": specs}


def _personal_shapes(device: Any) -> tuple[str, ...]:
    if google_colab.resolve_assign_shape(device, high_mem=True).name == "HIGH_RAM":
        return ("SHAPE_STANDARD", "SHAPE_HIGHMEM")
    return ("SHAPE_STANDARD",)


def _runtime_access(params: dict[str, Any]) -> tuple[str, Any]:
    token, meta = resolve_access_token(params.get("token"))
    if (google_colab is not None and meta["source"] == COLAB_CLI_SOURCE
            and _colab_api_base() == DEFAULT_COLAB_API_BASE):
        session = AuthorizedSession(Credentials(token=token))
        return token, google_colab.Client(google_colab.Prod(), session)
    return token, None


def _cli_runtime(assignment: Any, spec: dict[str, str] | None = None) -> dict[str, Any]:
    if spec is None:
        variant = assignment.variant.name
        spec = {
            "variant": "VARIANT_CPU" if variant == "DEFAULT" else f"VARIANT_{variant}",
            "accelerator": assignment.accelerator.value,
            "shape": "SHAPE_HIGHMEM" if assignment.machine_shape.name == "HIGH_RAM" else "SHAPE_STANDARD",
        }
    proxy = assignment.runtime_proxy_info
    return {
        "name": f"runtimes/{assignment.endpoint}",
        "runtimeSpec": spec,
        "connectionInfo": {
            "url": proxy.url, "token": proxy.token, "expireTime": proxy.expires_at().isoformat(),
        },
    }


def _cli_assignment(client: Any, name: str) -> Any:
    for assignment in client.list_assignments():
        if f"runtimes/{assignment.endpoint}" == name:
            return assignment
    raise ValueError("This runtime is no longer in the signed-in Colab account.")


def api_list_runtimes(params: dict[str, Any]) -> dict[str, Any]:
    token, client = _runtime_access(params)
    if client is not None:
        return {"runtimes": [_sanitize_runtime(_cli_runtime(a)) for a in client.list_assignments()]}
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
    token, client = _runtime_access(params)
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
    if client is not None:
        if "version" in body:
            raise ValueError("The Colab CLI cannot select a runtime version.")
        variants = {
            "VARIANT_CPU": google_colab.Variant.DEFAULT,
            "VARIANT_GPU": google_colab.Variant.GPU,
            "VARIANT_TPU": google_colab.Variant.TPU,
        }
        if variant not in variants or shape not in {"SHAPE_STANDARD", "SHAPE_HIGHMEM"}:
            raise ValueError("Invalid Colab runtime variant or shape.")
        if not isinstance(accelerator, str):
            raise ValueError("A Colab accelerator name must be a string.")
        try:
            accelerator_type = google_colab.Accelerator(accelerator.upper())
        except ValueError:
            supported = ", ".join(member.value for member in google_colab.Accelerator)
            raise ValueError(
                f"Accelerator {accelerator!r} is unavailable with the personal Colab CLI. "
                f"Supported accelerators are {supported}."
            ) from None
        assigned = client.assign(
            uuid.uuid4(), variants[variant], accelerator_type,
            google_colab.resolve_assign_shape(accelerator_type, high_mem=shape == "SHAPE_HIGHMEM"),
        )
        # The CLI looks up and retries assignments under this fresh notebook ID.
        return {"runtime": _sanitize_runtime(_cli_runtime(assigned, body["runtimeSpec"])), "created": True}
    url = f"{_colab_api_base()}/v1beta/runtimes"
    status, data = _http_json(
        "POST",
        url,
        headers=_colab_headers(token),
        body=body,
        timeout=60.0,
        secrets_to_scrub=[token],
        include_http_status=True,
    )
    runtime = _sanitize_runtime(data) if isinstance(data, dict) else {}
    return {"runtime": runtime, "created": status == HTTPStatus.CREATED}


_RT_RE = re.compile(r"runtimes/[A-Za-z0-9._~:-]+")


def _valid_runtime_name(raw: Any) -> str:
    if not isinstance(raw, str):
        raise ValueError("Invalid Colab runtime_name")
    name = raw[1:] if raw.startswith("/runtimes/") else raw
    if not name.startswith("runtimes/"):
        name = f"runtimes/{name}"
    if not _RT_RE.fullmatch(name) or name in ("runtimes/.", "runtimes/.."):
        raise ValueError(f"Invalid Colab runtime_name: {raw!r}")
    return name


def api_get_runtime(params: dict[str, Any], *, include_token: bool = False) -> dict[str, Any]:
    runtime_name = _valid_runtime_name(params.get("runtime_name"))
    token, client = _runtime_access(params)
    if client is not None:
        data = _cli_runtime(_cli_assignment(client, runtime_name))
    else:
        url = f"{_colab_api_base()}/v1beta/{runtime_name}"
        data = _http_json("GET", url, headers=_colab_headers(token), secrets_to_scrub=[token])
    if include_token:
        return {"runtime": data, "personal": client is not None}
    return {"runtime": _sanitize_runtime(data)}


def api_delete_runtime(params: dict[str, Any]) -> dict[str, Any]:
    runtime_name = _valid_runtime_name(params.get("runtime_name"))
    token, client = _runtime_access(params)
    if client is not None:
        client.unassign(_cli_assignment(client, runtime_name).endpoint)
    else:
        url = f"{_colab_api_base()}/v1beta/{runtime_name}"
        _http_json("DELETE", url, headers=_colab_headers(token), secrets_to_scrub=[token])
    return {"deleted": runtime_name}


_DRIVE_FIELDS = "id,name,modifiedTime,headRevisionId,webViewLink,mimeType,size"


def _with_drive_link(meta: dict[str, Any]) -> dict[str, Any]:
    if not meta.get("webViewLink") and meta.get("id"):
        meta["webViewLink"] = f"https://colab.research.google.com/drive/{meta['id']}"
    return meta


def _runtime_proxy_info(params: dict[str, Any]) -> tuple[str, str]:
    rt = api_get_runtime(params, include_token=True)["runtime"]
    conn = rt.get("connectionInfo") or {}
    base_url, proxy_token = str(conn.get("url") or "").rstrip("/"), str(conn.get("token") or "")
    if not base_url or not proxy_token:
        raise RuntimeError("Colab runtime did not return connectionInfo")
    return base_url, proxy_token


def api_upload_file(params: dict[str, Any]) -> dict[str, Any]:
    base_url, proxy_token = _runtime_proxy_info(params)
    local_path = Path(params["local_path"])
    remote_path = str(params["remote_path"]).lstrip("/")
    raw = local_path.read_bytes()
    quoted = urllib.parse.quote(remote_path, safe="/")
    _http_json(
        "PUT", f"{base_url}/api/contents/{quoted}", headers=_proxy_headers(proxy_token),
        body={"type": "file", "format": "base64", "content": base64.b64encode(raw).decode("ascii")},
        timeout=120.0, secrets_to_scrub=[proxy_token],
    )
    return {"remote_path": remote_path, "bytes": len(raw)}


def api_download_file(params: dict[str, Any]) -> dict[str, Any]:
    base_url, proxy_token = _runtime_proxy_info(params)
    remote_path = str(params["remote_path"]).lstrip("/")
    local_path = Path(params["local_path"])
    quoted = urllib.parse.quote(remote_path, safe="/")
    raw = _http_bytes(
        "GET", f"{base_url}/files/{quoted}", headers=_proxy_headers(proxy_token),
        timeout=120.0, secrets_to_scrub=[proxy_token],
    )
    _write_atomic_file(local_path, raw)
    return {"local_path": str(local_path), "bytes": len(raw)}


def api_drive_list(params: dict[str, Any]) -> dict[str, Any]:
    token, _ = resolve_access_token(params.get("token"))
    query_text = str(params.get("query") or "").strip()
    limit = int(params.get("limit") or 30)
    q = "(mimeType = 'application/vnd.google.colaboratory' or name contains '.ipynb') and trashed = false"
    if query_text:
        safe_q = query_text.replace("\\", "\\\\").replace("'", "\\'")
        q = f"({q}) and name contains '{safe_q}'"
    qs = urllib.parse.urlencode({
        "q": q, "orderBy": "modifiedTime desc",
        "pageSize": str(max(1, min(limit, 100))), "fields": f"files({_DRIVE_FIELDS})",
    })
    data = _http_json(
        "GET", f"{_drive_api_base()}/drive/v3/files?{qs}",
        headers=_google_headers(token, _drive_api_base()), secrets_to_scrub=[token],
    )
    return {"files": [_with_drive_link(f) for f in (data.get("files") or [])]}


def api_drive_get_meta(params: dict[str, Any]) -> dict[str, Any]:
    token, _ = resolve_access_token(params.get("token"))
    file_id = urllib.parse.quote(str(params["file_id"]), safe="")
    qs = urllib.parse.urlencode({"fields": _DRIVE_FIELDS})
    meta = _http_json(
        "GET", f"{_drive_api_base()}/drive/v3/files/{file_id}?{qs}",
        headers=_google_headers(token, _drive_api_base()), secrets_to_scrub=[token],
    )
    return {"file": _with_drive_link(meta)}


def api_drive_download(params: dict[str, Any]) -> dict[str, Any]:
    token, _ = resolve_access_token(params.get("token"))
    file_id = str(params["file_id"])
    meta = api_drive_get_meta({"file_id": file_id, "token": token})["file"]
    quoted_id = urllib.parse.quote(file_id, safe="")
    raw = _http_bytes(
        "GET", f"{_drive_api_base()}/drive/v3/files/{quoted_id}?alt=media",
        headers=_google_headers(token, _drive_api_base()), timeout=60.0, secrets_to_scrub=[token],
    )
    dest = Path(params["local_path"])
    _write_atomic_file(dest, raw)
    return {"file": meta, "local_path": str(dest), "sha256": hashlib.sha256(raw).hexdigest(), "bytes": len(raw)}


def api_drive_upload_update(params: dict[str, Any]) -> dict[str, Any]:
    token, _ = resolve_access_token(params.get("token"))
    file_id = str(params["file_id"])
    force = bool(params.get("force", False))
    expected_rev, expected_mod = params.get("expected_revision_id"), params.get("expected_modified_time")

    if not force and (expected_rev or expected_mod):
        remote = api_drive_get_meta({"file_id": file_id, "token": token})["file"]
        remote_rev, remote_mod = remote.get("headRevisionId"), remote.get("modifiedTime")
        if expected_rev and remote_rev:
            if remote_rev != expected_rev:
                return {"conflict": True, "remote": remote}
        elif expected_mod and remote_mod:
            if remote_mod != expected_mod:
                return {"conflict": True, "remote": remote}
        else:
            return {"conflict": True, "remote": remote}

    raw = Path(params["local_path"]).read_bytes()
    quoted_id = urllib.parse.quote(file_id, safe="")
    qs = urllib.parse.urlencode({"uploadType": "media", "fields": _DRIVE_FIELDS})
    updated = _http_json(
        "PATCH", f"{_drive_api_base()}/upload/drive/v3/files/{quoted_id}?{qs}",
        headers={**_google_headers(token, _drive_api_base()), "Content-Type": "application/json"},
        raw_bytes=raw, timeout=60.0, secrets_to_scrub=[token],
    )
    return {
        "conflict": False, "file": _with_drive_link(updated),
        "sha256": hashlib.sha256(raw).hexdigest(), "bytes": len(raw),
    }


def api_drive_create(params: dict[str, Any]) -> dict[str, Any]:
    token, _ = resolve_access_token(params.get("token"))
    local_path = Path(params["local_path"])
    name = str(params.get("name") or local_path.name)
    if not name.endswith(".ipynb"):
        name = f"{name}.ipynb"
    raw = local_path.read_bytes()
    metadata: dict[str, Any] = {"name": name, "mimeType": "application/vnd.google.colaboratory"}
    if params.get("folder_id"):
        metadata["parents"] = [str(params["folder_id"])]

    boundary = f"turbobook_{secrets.token_hex(12)}"
    body = b"".join([
        f"--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n".encode("utf-8"),
        json.dumps(metadata).encode("utf-8"),
        f"\r\n--{boundary}\r\nContent-Type: application/json\r\n\r\n".encode("utf-8"),
        raw,
        f"\r\n--{boundary}--\r\n".encode("utf-8"),
    ])
    qs = urllib.parse.urlencode({"uploadType": "multipart", "fields": _DRIVE_FIELDS})
    created = _http_json(
        "POST", f"{_drive_api_base()}/upload/drive/v3/files?{qs}",
        headers={
            **_google_headers(token, _drive_api_base()),
            "Content-Type": f"multipart/related; boundary={boundary}",
        },
        raw_bytes=body, timeout=60.0, secrets_to_scrub=[token],
    )
    return {"file": _with_drive_link(created), "sha256": hashlib.sha256(raw).hexdigest(), "bytes": len(raw)}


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
    deleted = _delete_keyring_secret(KEYRING_TB_SERVICE, KEYRING_TB_USER)
    token_file = _config_dir() / "google-oauth-token.json"
    if token_file.exists():
        token_file.unlink()
    if not deleted:
        raise RuntimeError("Could not remove saved Google OAuth credentials from the system keyring.")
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
import json as _tb_j, reprlib as _tb_rl, types as _tb_t
_tb_repr = _tb_rl.Repr()
_tb_repr.maxlevel = 3
_tb_repr.maxtuple = 6
_tb_repr.maxlist = 6
_tb_repr.maxarray = 6
_tb_repr.maxdict = 4
_tb_repr.maxset = 6
_tb_repr.maxfrozenset = 6
_tb_repr.maxdeque = 6
_tb_repr.maxstring = 96
_tb_repr.maxlong = 40
_tb_repr.maxother = 120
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
        if hasattr(_tb_v, "schema") and hasattr(_tb_v.schema, "items"):
            _tb_cols = [[str(c), str(dt)] for c, dt in list(_tb_v.schema.items())[:32]]
        elif hasattr(_tb_v, "dtypes") and hasattr(_tb_v, "columns"):
            _tb_cols = [[str(c), str(dt)] for c, dt in zip(list(_tb_v.columns)[:32], list(_tb_v.dtypes)[:32])]
    except Exception:
        pass
    try:
        _tb_prev = " ".join(_tb_repr.repr(_tb_v).splitlines())[:160]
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

_REMOTE_SQL_HELPERS = r"""
import contextlib as _cl, datetime as _dt, decimal as _dec, json as _j, math as _m
import numbers as _num, os as _os, sqlite3 as _sq, sys as _sys, urllib.parse as _up

def _sql_st(s):
    i, n = 0, len(s)
    while i < n:
        c = s[i]
        if c.isspace(): i += 1
        elif c == "-" and i + 1 < n and s[i + 1] == "-":
            j = s.find("\n", i + 2)
            if j < 0: return 1
            i = j + 1
        elif c == "/" and i + 1 < n and s[i + 1] == "*":
            j = s.find("*/", i + 2)
            if j < 0: return 3
            i = j + 2
        else: return 2
    return 0

def _split_sq(s):
    out, buf, parts = [], "", s.split(";")
    for idx, part in enumerate(parts):
        buf = part if not buf else buf + ";" + part
        if idx == len(parts) - 1: break
        if _sq.complete_statement(buf + ";"):
            if _sql_st(buf) >= 2: out.append(buf.strip())
            buf = ""
        elif _sql_st(buf) == 0:
            buf = ""
    if _sql_st(buf) >= 2: out.append(buf.strip())
    return out

def _infer_t(cols, rows):
    out, smp = [], rows[:100]
    for i in range(len(cols)):
        s = set()
        for r in smp:
            v = r[i] if i < len(r) else None
            if v is None: continue
            s.add("boolean" if isinstance(v, bool) else "integer" if isinstance(v, int)
                  else "real" if isinstance(v, float) else "blob" if isinstance(v, (bytes, bytearray, memoryview))
                  else "timestamp" if isinstance(v, (_dt.date, _dt.datetime)) else "text")
        out.append("null" if not s else next(iter(s)) if len(s) == 1 else "real" if s == {"integer", "real"} else "text")
    return out

def _clip_s(t, lim):
    e = t[:lim].encode("utf-8", errors="replace")
    if len(t) > lim or len(e) > lim:
        return e[:max(lim - 3, 0)].decode("utf-8", errors="ignore") + "…", True
    return e.decode("utf-8"), False

def _enc_s(v):
    return _j.dumps(v, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode("utf-8", errors="replace")

def _scalar_s(v):
    pd = _sys.modules.get("pandas")
    if v is None or v is getattr(pd, "NA", None) or v is getattr(pd, "NaT", None): return None, False
    np = _sys.modules.get("numpy")
    if isinstance(v, bool) or isinstance(v, getattr(np, "bool_", ())): return bool(v), False
    if isinstance(v, _num.Integral):
        iv = int(v)
        if -(2**53 - 1) <= iv <= 2**53 - 1: return iv, False
        return _clip_s(str(iv), 1024) if iv.bit_length() <= 4096 else (("-…" if iv < 0 else "…"), True)
    if isinstance(v, _num.Real):
        fv = float(v); return (fv if _m.isfinite(fv) else None), False
    if isinstance(v, _dec.Decimal): return _clip_s(str(v), 1024)
    if isinstance(v, (_dt.date, _dt.time)): return _clip_s(v.isoformat(), 1024)
    if isinstance(v, (bytes, bytearray, memoryview)):
        raw = bytes(v); c = raw[:256]; t, tr = _clip_s(repr(c), 1024)
        return t, tr or len(raw) > len(c)
    return _clip_s(v if isinstance(v, str) else repr(v), 1024)

def _table_s(tot, ncols, names, types, rows, exact=True):
    cols = [{"name": _clip_s(str(n), 256)[0], "dtype": _clip_s(str(t), 128)[0]} for n, t in zip(names[:32], types[:32])]
    vals = []
    p = {"total_rows": tot, "total_columns": ncols, "columns": cols, "rows": vals,
         "omitted_rows": tot, "omitted_columns": max(0, ncols - len(cols)), "truncated_values": 0,
         "row_count_exact": exact, "has_more": not exact}
    av = 256 * 1024 - len(_enc_s(p)) - 32
    for r in rows[:100]:
        sc = [_scalar_s(v) for v in r[:32]]
        cv = [v for v, _ in sc]
        av -= len(_enc_s(cv)) + 1
        if av < 0: break
        vals.append(cv); p["truncated_values"] += sum(tr for _, tr in sc)
    p["omitted_rows"] = max(0, tot - len(vals))
    rl = f"{tot:,}" if exact else f"{len(vals):,}+"
    tr = [f"{rl} rows × {ncols:,} columns", " | ".join(_clip_s(c["name"], 24)[0] for c in cols[:8])]
    tr.extend(" | ".join(_clip_s("null" if v is None else str(v), 24)[0] for v in r[:8]) for r in vals[:8])
    if not exact or tot > 8 or ncols > 8 or p["truncated_values"]: tr.append("… (preview)")
    return "\n".join(tr), _enc_s(p).decode("utf-8")

def _sync_ddb(conn, ns, track):
    rm = ns.setdefault("__turbobook_duckdb_reg__", {})
    ts = tuple(t for t in (getattr(_sys.modules.get(l), c, None)
               for l, c in (("pandas", "DataFrame"), ("polars", "DataFrame"), ("pyarrow", "Table"))) if t is not None)
    cur = {k: v for k, v in list(ns.items()) if k.isidentifier() and not k.startswith("_") and isinstance(v, ts)}
    if not track:
        for k, v in cur.items():
            with _cl.suppress(Exception): conn.register(k, v)
        return
    reg = set(rm.get(id(conn), ()))
    for k in list(reg):
        try: conn.unregister(k); reg.discard(k)
        except Exception: pass
    for k, v in cur.items():
        try: conn.register(k, v); reg.add(k)
        except Exception: pass
    rm[id(conn)] = reg

def _open_sql(kind, path, ns, *, cid=":memory:", create=True, readonly=False):
    conns = ns.setdefault("__turbobook_sql_conns__", {})
    if path == ":memory:":
        key = (kind, cid)
        c = conns.get(key)
        if c is None and create:
            if kind == "sqlite": c = _sq.connect(":memory:")
            else:
                import duckdb as _d
                c = _d.connect(":memory:")
            conns[key] = c
        return c, False
    if readonly and not _os.path.exists(path): return None, False
    if kind == "sqlite":
        if readonly: return _sq.connect("file:" + _up.quote(path, safe="/") + "?mode=ro", uri=True), True
        return _sq.connect(path), True
    import duckdb as _d
    return (_d.connect(path, read_only=True) if readonly else _d.connect(path)), True
""".strip()


_JSON_MIMES = frozenset((
    "application/json",
    "application/vnd.turbobook.table+json",
    "application/vnd.turbobook.chart+json",
))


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
        notes: list[str] = []
        for mime, val in raw_data.items():
            if isinstance(val, list) and all(isinstance(x, str) for x in val):
                val = "".join(val)
            if mime == "image/png":
                if not isinstance(val, str):
                    continue
                # Colab wraps base64 lines. Live previews and exports require a single line.
                payload = val.replace("\r", "").replace("\n", "")
                pad = 2 if payload.endswith("==") else (1 if payload.endswith("=") else 0)
                decoded_len = (
                    (len(payload) // 4) * 3 - pad
                    if len(payload) % 4 == 0
                    else (len(payload.rstrip("=")) * 3) // 4
                )
                if len(payload.encode("ascii", errors="ignore")) > MAX_PNG_B64_BYTES or decoded_len > MAX_PNG_BYTES:
                    notes.append("[PNG omitted: exceeds 2 MiB limit]")
                    continue
                data[mime] = payload
                continue
            if mime in _JSON_MIMES:
                try:
                    payload = (
                        val if isinstance(val, str)
                        else json.dumps(val, ensure_ascii=False, separators=(",", ":"), allow_nan=False)
                    )
                except (TypeError, ValueError):
                    continue
                scrubbed = _scrub_text(payload, secrets_to_scrub)
                if len(scrubbed.encode("utf-8", errors="replace")) > MAX_TEXT_BYTES:
                    notes.append(f"[{mime} omitted: exceeds size limit]")
                    continue
                data[mime] = scrubbed
                continue
            payload = val if isinstance(val, str) else json.dumps(val, ensure_ascii=False, default=str)
            data[mime] = _clip(_scrub_text(payload, secrets_to_scrub))
        if notes:
            base = data.get("text/plain", "")
            joined = "\n".join(notes)
            data["text/plain"] = _clip(f"{base}\n{joined}".lstrip("\n"))
        result: dict[str, Any] = {
            "type": msg_type,
            "text": data.get("text/plain"),
            "data": data,
        }
        while len(json.dumps(result, separators=(",", ":")).encode("utf-8", errors="replace")) > MAX_FRAME_BYTES - 4096:
            drop = [k for k in data if k != "text/plain"]
            if not drop:
                data["text/plain"] = _clip(data.get("text/plain", ""), MAX_EVALUE_BYTES)
                result["text"] = data["text/plain"]
                break
            largest = max(drop, key=lambda k: len(data[k]))
            del data[largest]
            base = data.get("text/plain", "")
            data["text/plain"] = _clip(f"{base}\n[{largest} omitted: frame exceeds 8 MiB limit]".lstrip("\n"))
            result["text"] = data["text/plain"]
        return result

    if msg_type == "error":
        ename = _clip(_scrub_text(str(content.get("ename", "Error")), secrets_to_scrub), 256)
        evalue = _clip(_scrub_text(str(content.get("evalue", "")), secrets_to_scrub), MAX_EVALUE_BYTES)
        raw_tb = list(content.get("traceback") or [])[-MAX_TB_LINES:]
        tb = [
            _clip(_scrub_text(str(line), secrets_to_scrub), MAX_TB_LINE_BYTES)
            for line in raw_tb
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


class _ProxyConnection(NamedTuple):
    url: str
    token: str
    expire_ts: float | None


def _colab_connection(spec: dict[str, Any] | None) -> dict[str, str]:
    if spec is None:
        return {"type": "duckdb", "path": ":memory:", "id": ":memory:"}
    if (
        type(spec) is not dict or spec.keys() - {"type", "path", "name"}
        or spec.get("type") not in ("duckdb", "sqlite")
    ):
        raise ValueError(_SQL_ERROR)
    path = spec.get("path", ":memory:")
    if type(path) is not str or not path or (path != ":memory:" and re.search(r"[:?#@\x00]", path)):
        raise ValueError(_SQL_ERROR)
    name = spec.get("name")
    if name is not None and type(name) is not str:
        raise ValueError(_SQL_ERROR)
    # Hash the local connection name so :memory: connections stay isolated without leaking names.
    cid = hashlib.sha256(name.encode("utf-8")).hexdigest()[:24] if name else ":memory:"
    return {"type": spec["type"], "path": path, "id": cid}


class _ColabKernelBridge:
    def __init__(
        self, connection: socket.socket, snapshot_codec: str = "", *, exploration: bool = False,
        chart_formatter: str = "",
    ) -> None:
        self.connection = connection
        self.events: queue.Queue[dict[str, Any] | None] = queue.Queue()
        self.access_token = ""
        self.runtime_name = ""
        self._conn_lock = threading.Lock()
        self._conn_state: list[_ProxyConnection] = [_ProxyConnection("", "", None)]
        self.kernel_id = ""
        self.session_id = uuid.uuid4().hex
        self.ws: _WebSocketClient | None = None
        self.stop_event = threading.Event()
        self._lock = threading.Lock()
        self._active_run: str | None = None
        self._active_msg_id: str | None = None
        self._active_sent = False
        self._stdin_waiting_run: str | None = None
        self._pending_interrupts: set[str] = set()
        self._active_done = threading.Event()
        self._active_reply: dict[str, Any] | None = None
        self._active_idle = False
        self._active_outcome = "succeeded"
        self._active_saw_error = False
        self._pending_rpc: dict[str, dict[str, Any]] = {}
        self._last_rss: int | None = None
        self.snapshot_codec = snapshot_codec
        self.chart_formatter = chart_formatter
        self.exploration = exploration
        self.personal = False
        self.branch = False
        self._kernel_creation_done = threading.Event()
        self._cleanup_lock = threading.Lock()
        self._exploration_kernels: set[_ColabKernelBridge] = set()
        self._unconfirmed_exploration_creation = False
        self.explorations: dict[str, _ColabKernelBridge] = {}
        self.active_exploration: tuple[str, _ColabKernelBridge] | None = None
        self.exploration_enabled = bool(snapshot_codec) and os.environ.get("TURBOBOOK_COLAB_EXPLORE") == "1"

    def _proxy_conn(self) -> _ProxyConnection:
        with self._conn_lock:
            return self._conn_state[0]

    def _set_proxy_conn(self, url: str, token: str, expire_ts: float | None) -> None:
        with self._conn_lock:
            self._conn_state[0] = _ProxyConnection(url, token, expire_ts)

    @property
    def proxy_url(self) -> str:
        return self._proxy_conn().url

    @proxy_url.setter
    def proxy_url(self, value: str) -> None:
        with self._conn_lock:
            cur = self._conn_state[0]
            self._conn_state[0] = _ProxyConnection(value, cur.token, cur.expire_ts)

    @property
    def proxy_token(self) -> str:
        return self._proxy_conn().token

    @proxy_token.setter
    def proxy_token(self, value: str) -> None:
        with self._conn_lock:
            cur = self._conn_state[0]
            self._conn_state[0] = _ProxyConnection(cur.url, value, cur.expire_ts)

    @property
    def proxy_expire_ts(self) -> float | None:
        return self._proxy_conn().expire_ts

    @proxy_expire_ts.setter
    def proxy_expire_ts(self, value: float | None) -> None:
        with self._conn_lock:
            cur = self._conn_state[0]
            self._conn_state[0] = _ProxyConnection(cur.url, cur.token, value)

    def _secrets(self, proxy_token: str | None = None) -> list[str]:
        tok = self._proxy_conn().token if proxy_token is None else proxy_token
        return [s for s in (self.access_token, tok) if s]

    def _encode_event_frame(self, item: dict[str, Any]) -> bytes | None:
        try:
            frame = json.dumps(item, separators=(",", ":"), allow_nan=False).encode("utf-8") + b"\n"
            if len(frame) <= MAX_FRAME_BYTES:
                return frame
            reason = f"Event exceeded the {MAX_FRAME_BYTES // (1024 * 1024)} MiB frame limit."
        except (TypeError, ValueError) as err:
            reason = f"Event serialization failed: {err}"
        if item.get("event") == "stdin_request" and "run" in item:
            clipped = {
                "event": "stdin_request",
                "run": item["run"],
                "prompt": _clip(str(item.get("prompt", "")), 256),
                "password": bool(item.get("password", False)),
            }
            return json.dumps(clipped, separators=(",", ":"), allow_nan=False).encode("utf-8") + b"\n"
        if item.get("event") == "output" and "run" in item:
            fallback = {
                "event": "output",
                "run": item["run"],
                "output": {"type": "error", "text": _clip(_scrub_text(reason, self._secrets()), 1024)},
            }
            return json.dumps(fallback, separators=(",", ":"), allow_nan=False).encode("utf-8") + b"\n"
        logging.getLogger(__name__).warning("Dropped unserializable Colab event: %s", reason)
        return None

    def _writer_loop(self) -> None:
        try:
            while True:
                item = self.events.get()
                if item is None:
                    return
                frame = self._encode_event_frame(item)
                if frame is not None:
                    self.connection.sendall(frame)
        except OSError:
            return

    def _refresh_runtime_connection(self) -> None:
        connection = api_get_runtime(
            {"runtime_name": self.runtime_name, "token": self.access_token or None}, include_token=True
        )
        # Only the personal CLI connection has passed the two-kernel test.
        self.personal = connection["personal"]
        if "TURBOBOOK_COLAB_EXPLORE" not in os.environ:
            self.exploration_enabled = bool(self.snapshot_codec) and connection["personal"]
        conn = connection["runtime"].get("connectionInfo") or {}
        url = str(conn.get("url") or "").rstrip("/")
        ptok = str(conn.get("token") or "")
        if not url or not ptok:
            raise RuntimeError("Colab runtime connectionInfo missing url or token")
        self._set_proxy_conn(url, ptok, _parse_iso_timestamp(conn.get("expireTime")))

    def _create_kernel(self) -> None:
        conn = self._proxy_conn()
        resp = _http_json(
            "POST",
            f"{conn.url}/api/kernels",
            headers=_proxy_headers(conn.token),
            body={"name": "python3"},
            timeout=KERNEL_CREATE_TIMEOUT,
            secrets_to_scrub=self._secrets(conn.token),
        )
        kid = resp.get("id") if isinstance(resp, dict) else None
        if not isinstance(kid, str) or not kid:
            raise _HttpRequestError("Colab Jupyter proxy did not return a kernel ID")
        self.kernel_id = kid

    def _open_kernel_and_ws(self, *, restart: bool = False) -> None:
        if self.kernel_id and restart:
            conn = self._proxy_conn()
            try:
                _http_json(
                    "POST",
                    f"{conn.url}/api/kernels/{urllib.parse.quote(self.kernel_id, safe='')}/restart",
                    headers=_proxy_headers(conn.token),
                    timeout=20.0,
                    secrets_to_scrub=self._secrets(conn.token),
                )
            except Exception:
                self.kernel_id = ""

        if not self.kernel_id:
            self._create_kernel()

        def _dial_ws() -> _WebSocketClient:
            conn = self._proxy_conn()
            parsed = urllib.parse.urlsplit(conn.url)
            ws_scheme = "wss" if parsed.scheme == "https" else "ws"
            base_path = parsed.path.rstrip("/")
            qs = urllib.parse.urlencode(
                {
                    "session_id": self.session_id,
                    "colab-runtime-proxy-token": conn.token,
                    "colab-client-agent": "turbobook",
                }
            )
            ws_url = f"{ws_scheme}://{parsed.netloc}{base_path}/api/kernels/{urllib.parse.quote(self.kernel_id, safe='')}/channels?{qs}"
            return _WebSocketClient(
                ws_url, headers=_proxy_headers(conn.token), timeout=KERNEL_CHANNEL_TIMEOUT
            )

        try:
            self.ws = _dial_ws()
        except Exception:
            if not restart and not self.exploration and not self.branch:
                # Existing kernel_id may have expired on the remote VM; allocate a fresh one.
                self._create_kernel()
                self.ws = _dial_ws()
            else:
                raise

    def _send_jupyter(
        self,
        channel: str,
        msg_type: str,
        content: dict[str, Any],
        *,
        parent_header: dict[str, Any] | None = None,
        msg_id: str | None = None,
    ) -> str:
        mid = msg_id or uuid.uuid4().hex
        msg = {
            "channel": channel,
            "header": {
                "msg_id": mid,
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
        return mid

    def _ws_reader_loop(self) -> None:
        disconnect_reason: str | None = None
        try:
            while not self.stop_event.is_set() and self.ws is not None:
                raw = self.ws.recv_text()
                if raw is None:
                    if not self.stop_event.is_set():
                        disconnect_reason = "WebSocket closed by remote kernel"
                    break
                try:
                    msg = json.loads(raw)
                except json.JSONDecodeError:
                    continue
                self._dispatch_jupyter_msg(msg)
        except Exception as err:
            if not self.stop_event.is_set():
                disconnect_reason = str(err)
        finally:
            if disconnect_reason is not None and not self.stop_event.is_set():
                if self._active_run is not None:
                    self._active_outcome = "failed"
                if not self.exploration:
                    self.events.put(
                        {
                            "event": "startup_error",
                            "message": _scrub_text(
                                f"Colab kernel disconnected: {disconnect_reason}",
                                self._secrets(),
                            ),
                        }
                    )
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
                text = str(content.get("text", ""))
                rpc["stream_size"] = rpc.get("stream_size", 0) + len(text)
                if rpc["stream_size"] <= MAX_TEXT_BYTES:
                    rpc.setdefault("stdout", []).append(text)
                else:
                    rpc["truncated"] = True
            elif msg_type == "complete_reply":
                rpc["reply"] = content
                rpc["done"].set()
            elif msg_type == "execute_reply":
                rpc["reply"] = content
            elif msg_type == "status" and content.get("execution_state") == "idle":
                rpc["idle"] = True
            if rpc.get("idle") and rpc["reply"] is not None:
                rpc["done"].set()
            return

        if active_run is None:
            return

        if msg_type == "input_request":
            with self._lock:
                self._stdin_waiting_run = active_run
            prompt = _clip(_scrub_text(str(content.get("prompt", "")), self._secrets()), MAX_STDIN_PROMPT_BYTES)
            self.events.put(
                {
                    "event": "stdin_request",
                    "run": active_run,
                    "prompt": prompt,
                    "password": bool(content.get("password", False)),
                }
            )
            return

        # Shell and IOPub are independent. Either completion message can arrive first.
        if msg_type in ("execute_reply", "status"):
            if msg_type == "execute_reply":
                self._active_reply = content
            elif content.get("execution_state") == "idle":
                self._active_idle = True
            if self._active_reply is None or not self._active_idle:
                return
            reply = self._active_reply
            status = reply.get("status")
            if status == "ok":
                self._active_outcome = "succeeded"
            elif status in ("abort", "aborted") or reply.get("ename") == "KeyboardInterrupt":
                self._active_outcome = "interrupted"
            else:
                self._active_outcome = "failed"
                if not self._active_saw_error and reply.get("ename"):
                    mapped_err = _jupyter_output_to_turbobook("error", reply, self._secrets())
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
            expire_ts = self._proxy_conn().expire_ts
            if (
                self.runtime_name
                and expire_ts is not None
                and (expire_ts - time.time()) <= PROXY_REFRESH_MARGIN_SECS
            ):
                try:
                    self._refresh_runtime_connection()
                except Exception:
                    pass

    def _silent_exec(self, code: str, timeout: float = 10.0, *, checked: bool = False) -> str:
        done = threading.Event()
        slot: dict[str, Any] = {"done": done, "stdout": [], "reply": None}
        msg_id = uuid.uuid4().hex
        with self._lock:
            self._pending_rpc[msg_id] = slot
        try:
            self._send_jupyter(
                "shell", "execute_request",
                {
                    "code": code,
                    # Checked calls need the printed response. Do not record their source as a cell.
                    "silent": not checked,
                    "store_history": False,
                    "user_expressions": {},
                    "allow_stdin": False,
                    "stop_on_error": True,
                },
                msg_id=msg_id,
            )
            completed = done.wait(timeout=timeout)
            if checked and (not completed or slot["reply"] is None or slot["reply"].get("status") != "ok"):
                raise RuntimeError("Colab could not complete the runtime operation.")
            if checked and slot.get("truncated"):
                raise RuntimeError("Colab runtime response exceeded the 1 MiB output limit.")
            return "".join(slot["stdout"])
        finally:
            with self._lock:
                self._pending_rpc.pop(msg_id, None)

    def _chart_setup(self) -> str:
        # Set up display as part of kernel initialization. Saved cell source stays verbatim.
        if not self.chart_formatter:
            return ""
        setup = self.chart_formatter + "\nregister_chart_formatter(shell)"
        return f"if 'get_ipython' in globals(): exec({setup!r}, {{'shell': get_ipython()}})"

    def connect(self, cfg: dict[str, Any]) -> None:
        self.access_token = str(cfg.get("access_token") or "")
        self.runtime_name = str(cfg.get("runtime_name") or "")
        self.kernel_id = str(cfg.get("kernel_id") or "")
        restart = bool(cfg.get("restart", False))
        self._set_proxy_conn(
            str(cfg.get("proxy_url") or "").rstrip("/"),
            str(cfg.get("proxy_token") or ""),
            _parse_iso_timestamp(cfg.get("expire_time")),
        )

        conn = self._proxy_conn()
        if not conn.url or not conn.token:
            if not self.runtime_name:
                raise RuntimeError("Colab connect requires runtime_name or proxy_url/proxy_token")
            self._refresh_runtime_connection()

        if cfg.get("branch") is True:
            if not self.personal:
                raise RuntimeError("Branches require an attached personal Colab runtime.")
            # Only own and delete kernels we created for this branch.
            self.kernel_id = ""
            self.branch = True
        self._open_kernel_and_ws(restart=restart)
        threading.Thread(target=self._ws_reader_loop, daemon=True).start()
        threading.Thread(target=self._refresh_loop, daemon=True).start()

        info: dict[str, Any] = {}
        try:
            out = self._silent_exec(_REMOTE_INFO_CODE + "\n" + self._chart_setup(), timeout=8.0)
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
                "pid": info.get("pid"),
                "python_version": info.get("python_version"),
                "rss_bytes": self._last_rss,
                "kernel_id": self.kernel_id,
            }
        )

    def _consume_pending_interrupt(self, run: str) -> bool:
        with self._lock:
            if run in self._pending_interrupts:
                self._pending_interrupts.discard(run)
                return True
            return False

    def _handle_execute(self, run: str, source: str) -> None:
        self._active_done.clear()
        self._active_reply = None
        self._active_idle = False
        self._active_outcome = "succeeded"
        self._active_saw_error = False
        msg_id = uuid.uuid4().hex
        with self._lock:
            if run in self._pending_interrupts:
                self._pending_interrupts.discard(run)
                self._active_outcome = "interrupted"
                self.events.put(
                    {
                        "event": "finished",
                        "run": run,
                        "outcome": "interrupted",
                        "rss_bytes": None if self.exploration else self._last_rss,
                    }
                )
                return
            self._active_run = run
            self._active_msg_id = msg_id
            self._active_sent = False
            self._stdin_waiting_run = None
        try:
            self._send_jupyter(
                "shell", "execute_request",
                {
                    "code": source,
                    "silent": False,
                    "store_history": not self.exploration,
                    "user_expressions": {},
                    "allow_stdin": not self.exploration,
                    "stop_on_error": True,
                },
                msg_id=msg_id,
            )
            should_interrupt = False
            with self._lock:
                self._active_sent = True
                if run in self._pending_interrupts:
                    self._pending_interrupts.discard(run)
                    should_interrupt = True
            if should_interrupt:
                self._handle_interrupt()
            if not self._active_done.wait(EXPERIMENT_TIMEOUT if self.exploration else None):
                self._handle_interrupt()
                raise TimeoutError("The Colab experiment timed out.")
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
                self._active_sent = False
                self._stdin_waiting_run = None
                self._pending_interrupts.discard(run)
            self.events.put(
                {
                    "event": "finished",
                    "run": run,
                    "outcome": self._active_outcome,
                    "rss_bytes": None if self.exploration else self._last_rss,
                }
            )

    def _explore_eval(self, body: str, *, timeout: float = 10.0) -> dict[str, Any]:
        code = f"exec({body!r}, {{'notebook_ns': globals()}})"
        stdout = self._silent_exec(code, timeout=timeout, checked=True)
        for line in reversed(stdout.splitlines()):
            if line.startswith("__TB_EXPLORE__"):
                return json.loads(line[len("__TB_EXPLORE__") :])
        raise RuntimeError("The Colab runtime did not return its exploration result.")

    def _new_exploration(self) -> "_ColabKernelBridge":
        if self._unconfirmed_exploration_creation:
            raise RuntimeError(
                "Colab did not confirm the previous Explore kernel. "
                "Check the runtime before reconnecting and starting another."
            )
        self._release_stopped_explorations()
        # Only create a kernel within the already connected runtime. Never create a VM here.
        child = _ColabKernelBridge(
            self.connection, self.snapshot_codec, exploration=True, chart_formatter=self.chart_formatter
        )
        child.events = self.events
        child.access_token = self.access_token
        child._conn_lock = self._conn_lock
        child._conn_state = self._conn_state
        with self._lock:
            if self.stop_event.is_set():
                raise RuntimeError("The Colab connection closed.")
            if len(self._exploration_kernels) >= MAX_EXPLORATIONS:
                raise ValueError("Close an exploration before starting another.")
            self._exploration_kernels.add(child)
        try:
            try:
                child._create_kernel()
                if child.kernel_id == self.kernel_id:
                    child.kernel_id = ""
                    raise RuntimeError("Colab did not create a separate Explore kernel.")
            except _HttpRequestError as error:
                if error.status is None or error.status >= 500 or error.status == 408:
                    self._unconfirmed_exploration_creation = True
                    raise RuntimeError(f"Colab did not confirm Explore kernel startup: {error}") from None
                raise RuntimeError(f"Colab rejected the Explore kernel request: {error}") from None
            finally:
                child._kernel_creation_done.set()
            if self.stop_event.is_set():
                raise RuntimeError("The Colab connection closed.")
            try:
                child._open_kernel_and_ws()
            except (OSError, RuntimeError, ValueError) as error:
                detail = _scrub_text(str(error), child._secrets())
                raise RuntimeError(f"Colab could not connect to the Explore kernel: {detail}") from None
            if self.stop_event.is_set():
                raise RuntimeError("The Colab connection closed.")
            threading.Thread(target=child._ws_reader_loop, daemon=True).start()
            if setup := child._chart_setup():
                child._silent_exec(setup, timeout=5.0)
        except Exception:
            self._cleanup_exploration(child)
            raise
        return child

    def _delete_exploration_kernel(self, kernel_id: str) -> None:
        conn = self._proxy_conn()
        url = f"{conn.url}/api/kernels"
        headers = _proxy_headers(conn.token)
        secrets = self._secrets(conn.token)
        try:
            _http_json(
                "DELETE", f"{url}/{urllib.parse.quote(kernel_id, safe='')}", headers=headers,
                timeout=KERNEL_CHECK_TIMEOUT if self.stop_event.is_set() else KERNEL_DELETE_TIMEOUT,
                secrets_to_scrub=secrets,
            )
        except RuntimeError:
            # The server can finish deletion before the response reaches this worker.
            kernels = _http_json(
                "GET", url, headers=headers, timeout=KERNEL_CHECK_TIMEOUT, secrets_to_scrub=secrets,
            )
            if not isinstance(kernels, list):
                raise
            ids = set()
            for kernel in kernels:
                if not isinstance(kernel, dict) or not isinstance(kernel.get("id"), str) or not kernel["id"]:
                    raise
                ids.add(kernel["id"])
            if kernel_id in ids or (not self.branch and self.kernel_id not in ids):
                raise

    def _remove_exploration(self, child: "_ColabKernelBridge") -> None:
        child.stop_event.set()
        child._kernel_creation_done.wait()
        with child._cleanup_lock:
            try:
                with self._lock:
                    tracked = child in self._exploration_kernels
                if not tracked:
                    return
                if child.kernel_id:
                    self._delete_exploration_kernel(child.kernel_id)
                with self._lock:
                    self._exploration_kernels.remove(child)
            finally:
                if child.ws is not None:
                    child.ws.close()

    def _cleanup_exploration(self, child: "_ColabKernelBridge") -> None:
        try:
            self._remove_exploration(child)
        except (OSError, RuntimeError, ValueError) as error:
            logging.getLogger(__name__).warning(
                "Could not delete a Colab exploration kernel: %s",
                _scrub_text(str(error), [*self._secrets(), *child._secrets()]),
            )

    def _release_stopped_explorations(self) -> None:
        with self._lock:
            stopped = {child for child in self._exploration_kernels if child.stop_event.is_set()}
        if not stopped:
            return
        try:
            with ThreadPoolExecutor(max_workers=len(stopped)) as pool:
                removals = [pool.submit(self._remove_exploration, child) for child in stopped]
                for removal in removals:
                    removal.result()
        except (OSError, RuntimeError, ValueError) as error:
            raise RuntimeError(f"Colab could not release the previous Explore kernel: {error}") from None
        finally:
            with self._lock:
                released = stopped.difference(self._exploration_kernels)
            self.explorations = {
                key: child for key, child in self.explorations.items() if child not in released
            }

    def _import_exploration(
        self, child: "_ColabKernelBridge", names: list[str]
    ) -> dict[str, Any]:
        # Both kernels can access the runtime's filesystem. Only the receipt leaves that runtime.
        path = f"/tmp/.turbobook-input-{uuid.uuid4().hex}"
        try:
            selected = self._explore_eval(
                self.snapshot_codec
                + f"""
import os
selected, skipped = make_snapshot(notebook_ns, {names!r})
fd = os.open({path!r}, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
with os.fdopen(fd, "wb") as output:
    output.write(_json_bytes(selected))
print("__TB_EXPLORE__" + json.dumps({{"skipped": skipped}}))
"""
            )
            received = child._explore_eval(
                self.snapshot_codec
                + f"""
import os
with open({path!r}, "rb") as snapshot:
    values = json.loads(snapshot.read(MAX_SNAPSHOT_BYTES + 1))
os.unlink({path!r})
print("__TB_EXPLORE__" + json.dumps(install_snapshot(notebook_ns, values)))
"""
            )
        except (OSError, RuntimeError, ValueError):
            try:
                self._explore_eval(
                    f"from pathlib import Path\nPath({path!r}).unlink(missing_ok=True)\n"
                    'print("__TB_EXPLORE__{}")'
                )
            except (OSError, RuntimeError, ValueError):
                pass
            raise
        received["skipped"].extend(selected["skipped"])
        return received

    def _exploration_action(self, action: dict[str, Any]) -> dict[str, Any]:
        if not self.snapshot_codec:
            raise RuntimeError("This worker does not support runtime inspection.")
        op = action.get("op")
        if op == "inspect_runtime":
            return self._explore_eval(
                self.snapshot_codec
                + '\nprint("__TB_EXPLORE__" + json.dumps(inspect_runtime(notebook_ns)))'
            )
        if op == "inspect_variable":
            name = action["name"]
            if type(name) is not str or not 0 < len(name) <= 128:
                raise ValueError("Specify a valid variable name.")
            return self._explore_eval(
                self.snapshot_codec
                + f'\nprint("__TB_EXPLORE__" + json.dumps(inspect_variable(notebook_ns, {name!r})))'
            )
        if not self.exploration_enabled:
            raise RuntimeError("Colab Explore is disabled pending verification on your runtime.")
        identifier = action["id"]
        if type(identifier) is not str or not 0 < len(identifier) <= 128:
            raise ValueError("An exploration ID must contain 1 to 128 characters.")
        if op == "create_exploration":
            if action.get("sandbox", False):
                raise ValueError("Colab Explore shares the attached runtime's files and network.")
            if identifier in self.explorations:
                raise ValueError("This exploration already exists.")
            self.explorations[identifier] = self._new_exploration()
            return {"id": identifier, "isolation": "colab_kernel"}
        if op == "close_exploration":
            child = self.explorations.get(identifier)
            if child is not None:
                self._remove_exploration(child)
                del self.explorations[identifier]
            return {"id": identifier}
        if op == "import_variables":
            child = self.explorations.get(identifier)
            if child is None:
                raise ValueError("This exploration is not open.")
            names = action["names"]
            if type(names) is not list or not 0 < len(names) <= 32 or any(
                type(name) is not str or len(name) > 128 for name in names
            ):
                raise ValueError("Select 1 to 32 variable names.")
            return {"id": identifier, **self._import_exploration(child, names)}
        raise ValueError("Unknown exploration operation.")

    def _handle_exploration(self, request_id: str, action: dict[str, Any]) -> None:
        event = {"event": "exploration", "request_id": request_id, "result": None}
        try:
            event["result"] = self._exploration_action(action)
        except (OSError, ValueError, RuntimeError) as error:
            event["error"] = _scrub_text(str(error), self._secrets())[:1024]
        except (KeyError, TypeError):
            event["error"] = "Invalid exploration request."
        self.events.put(event)

    def _handle_experiment(self, run: str, identifier: str, source: str, names: list[str]) -> None:
        child = None
        try:
            if not self.exploration_enabled:
                raise RuntimeError("Colab Explore is disabled pending verification on your runtime.")
            if self._consume_pending_interrupt(run):
                self.events.put({"event": "finished", "run": run, "outcome": "interrupted"})
                return
            child = self._new_exploration() if identifier == "" else self.explorations.get(identifier)
            if child is None:
                raise ValueError("This exploration is not open.")
            if self._consume_pending_interrupt(run):
                self.events.put({"event": "finished", "run": run, "outcome": "interrupted"})
                return
            if names:
                if identifier:
                    raise ValueError("Import variables before running a named exploration.")
                result = self._import_exploration(child, names)
                if result["skipped"]:
                    raise ValueError("Cannot import all selected variables.")
            with self._lock:
                if run in self._pending_interrupts:
                    self._pending_interrupts.discard(run)
                    self.events.put({"event": "finished", "run": run, "outcome": "interrupted"})
                    return
                self.active_exploration = (run, child)
            child._handle_execute(run, source)
        except (OSError, ValueError, RuntimeError) as error:
            self.events.put(
                {
                    "event": "output",
                    "run": run,
                    "output": {"type": "error", "text": _scrub_text(str(error), self._secrets())},
                }
            )
            self.events.put({"event": "finished", "run": run, "outcome": "failed"})
        finally:
            with self._lock:
                self.active_exploration = None
                self._pending_interrupts.discard(run)
            if not identifier and child is not None:
                self._cleanup_exploration(child)

    def _interrupt_run(self, run: str) -> None:
        target: _ColabKernelBridge | None = None
        with self._lock:
            self._pending_interrupts.add(run)
            active = self.active_exploration
            if active is not None and run == active[0]:
                child = active[1]
                with child._lock:
                    child._pending_interrupts.add(run)
                    if child._active_run == run and child._active_sent:
                        child._pending_interrupts.discard(run)
                        target = child
            elif run == self._active_run and self._active_sent:
                self._pending_interrupts.discard(run)
                target = self
        if target is not None:
            target._handle_interrupt()

    def _handle_interrupt(self) -> None:
        conn = self._proxy_conn()
        if not conn.url or not self.kernel_id:
            return
        try:
            _http_json(
                "POST",
                f"{conn.url}/api/kernels/{urllib.parse.quote(self.kernel_id, safe='')}/interrupt",
                headers=_proxy_headers(conn.token),
                timeout=10.0,
                secrets_to_scrub=self._secrets(conn.token),
            )
        except Exception:
            pass

    def _handle_stdin_reply(self, text: str | None, run: str | None = None) -> None:
        if self.ws is None:
            return
        with self._lock:
            expected = self._stdin_waiting_run or self._active_run
            if run and expected is not None and run != expected:
                return
            self._stdin_waiting_run = None
        try:
            self._send_jupyter("stdin", "input_reply", {"value": "" if text is None else text})
        except Exception:
            pass

    def _handle_inspect_vars(self, request_id: str) -> None:
        variables: list[dict[str, Any]] = []
        try:
            out = self._silent_exec(_REMOTE_VARS_CODE, timeout=6.0)
            for line in reversed(out.splitlines()):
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
            self._send_jupyter("shell", "complete_request", {"code": code, "cursor_pos": cursor_pos}, msg_id=msg_id)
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

    def _handle_checkpoint(self, request: dict[str, Any]) -> None:
        if not self.personal or not self.snapshot_codec:
            self.events.put({
                "event": "checkpoint", "request_id": request["request_id"], "result": None,
                "error": "Checkpoints require an attached personal Colab runtime.",
            })
            return
        # Only the embedded program runs on the host. Remote responses are parsed as JSON.
        codec: dict[str, Any] = {"__name__": "_turbobook_checkpoints"}
        exec(compile(self.snapshot_codec, "<checkpoints>", "exec"), codec)

        def rpc(message: dict[str, Any]) -> dict[str, Any]:
            return self._explore_eval(self.snapshot_codec + f"""
request = {message!r}
reply = checkpoint_event(request, lambda: checkpoint_command(notebook_ns, request, "colab"))
sys.stdout.write("__TB_EXPLORE__" + json.dumps(reply) + "\\n")
""", timeout=EXPERIMENT_TIMEOUT)

        self.events.put(codec["checkpoint_event"](
            request, lambda: codec["relay_checkpoint"](request, rpc, sandbox=False)
        ))

    def _handle_execute_sql(
        self, run: str, sql: str, connection: dict[str, Any] | None, into: str | None
    ) -> None:
        try:
            connection = _colab_connection(connection)
        except ValueError:
            self.events.put({
                "event": "output", "run": run, "output": {"type": "error", "text": _SQL_ERROR},
            })
            self.events.put({"event": "finished", "run": run, "outcome": "failed"})
            return
        payload = json.dumps({"sql": sql, "connection": connection, "into": into})
        body = _REMOTE_SQL_HELPERS + "\n" + r"""
from IPython.display import display as _disp
req = _j.loads(_req_json)
spec = req["connection"]
kind, path, cid, into = spec["type"], spec["path"], spec["id"], req.get("into")
bind = bool(into and into.isidentifier())
cols, types, rows, tot, exact, rc = [], [], [], 0, True, -1
stmts = _split_sq(req["sql"]) if kind == "sqlite" else None
if kind == "duckdb" or stmts:
    c, close = _open_sql(kind, path, notebook_ns, cid=cid)
    try:
        if kind == "sqlite":
            cur = c.cursor()
            try:
                for s in stmts:
                    cur.execute(s)
                    if cur.description:
                        cols = [str(d[0]) for d in cur.description]
                        f = [tuple(r) for r in (cur.fetchall() if bind else cur.fetchmany(101))]
                        exact = bind or len(f) <= 100
                        rows = f if bind else f[:100]
                        tot = len(f) if exact else len(rows)
                        types = _infer_t(cols, rows)
                    else: rc = cur.rowcount
            finally:
                cur.close()
            c.commit()
        else:
            _sync_ddb(c, notebook_ns, track=not close)
            stmts = ([st.query for st in c.extract_statements(req["sql"])]
                     if hasattr(c, "extract_statements")
                     else ([req["sql"]] if _sql_st(req["sql"]) >= 2 else []))
            for s in stmts:
                rel = c.execute(s)
                if rel is not None and getattr(rel, "description", None):
                    cols = [str(d[0]) for d in rel.description]
                    types = [str(d[1]) if len(d) > 1 and d[1] is not None else "ANY" for d in rel.description]
                    f = [tuple(r) for r in (rel.fetchall() if bind else rel.fetchmany(101))]
                    exact = bind or len(f) <= 100
                    rows = f if bind else f[:100]
                    tot = len(f) if exact else len(rows)
                elif rel is not None: rc = getattr(rel, "rowcount", -1)
    except BaseException:
        if kind != "sqlite" or getattr(c, "in_transaction", False):
            with _cl.suppress(Exception): c.rollback()
        raise
    finally:
        if close: c.close()
    if cols:
        txt, tbl = _table_s(tot, len(cols), cols, types, rows, exact=exact)
        _disp({"application/vnd.turbobook.table+json": tbl, "text/plain": txt}, raw=True)
        if bind:
            try:
                import pandas as _pd
                notebook_ns[into] = _pd.DataFrame(rows, columns=cols)
            except ImportError:
                notebook_ns[into] = [dict(zip(cols, r)) for r in rows]
    elif stmts:
        print(f"OK ({rc} rows affected)" if rc >= 0 else "OK")
        if bind: notebook_ns[into] = []
""".strip()
        self._handle_execute(run, f"exec({body!r}, {{'notebook_ns': globals(), '_req_json': {payload!r}}})")

    def _handle_introspect_schema(
        self, request_id: str, connection: dict[str, Any] | None
    ) -> None:
        try:
            spec = _colab_connection(connection)
        except ValueError:
            self.events.put({
                "event": "schema", "request_id": request_id, "tables": [], "error": _SQL_ERROR,
            })
            return
        payload = json.dumps(spec)
        body = _REMOTE_SQL_HELPERS + "\n" + r"""
spec = _j.loads(_spec_json)
kind, path, cid, tables = spec["type"], spec["path"], spec["id"], []
c, close = _open_sql(kind, path, notebook_ns, cid=cid, create=False, readonly=True)
if kind == "sqlite":
    if c is not None:
        try:
            cur = c.cursor()
            srcs = (("main", "sqlite_master"),) if close else (("main", "sqlite_master"), ("temp", "sqlite_temp_master"))
            seen_m = set()
            for src, mst in srcs:
                cur.execute(f"SELECT name FROM {mst} WHERE type IN ('table','view') AND name NOT LIKE 'sqlite_%' ORDER BY name")
                for (n,) in cur.fetchall():
                    sn = str(n)
                    if src == "main": seen_m.add(sn)
                    esc = sn.replace('"', '""')
                    cur.execute(f'PRAGMA {src}.table_info("{esc}")')
                    disp = f"temp.{sn}" if src == "temp" and sn in seen_m else sn
                    tables.append({"name": disp, "columns": [{"name": str(r[1]), "dtype": str(r[2] or "ANY")} for r in cur.fetchall()]})
            cur.close()
        finally:
            if close: c.close()
else:
    grouped, def_cat = {}, "memory"
    if c is not None:
        try:
            _sync_ddb(c, notebook_ns, track=not close)
            cur = c.execute("SELECT table_catalog, table_schema, table_name, column_name, data_type, current_database() FROM information_schema.columns WHERE table_schema NOT IN ('information_schema', 'pg_catalog') ORDER BY table_catalog, table_schema, table_name, ordinal_position")
            for cat, sch, t, col, dt, dcat in cur.fetchall():
                if dcat is not None: def_cat = str(dcat)
                grouped.setdefault((str(cat), str(sch), str(t)), []).append({"name": str(col), "dtype": str(dt)})
        finally:
            if close: c.close()
    seen = set()
    for (cat, sch, t), cs in grouped.items():
        if cat == def_cat: disp = t if sch in ("main", "") else f"{sch}.{t}"
        elif cat == "temp":
            if sch in ("main", ""):
                disp = f"temp.{t}" if (def_cat, "main", t) in grouped else t
                seen.add(t)
            else: disp = f"temp.{sch}.{t}"
        else: disp = f"{cat}.{t}" if sch in ("main", "") else f"{cat}.{sch}.{t}"
        seen.add(disp)
        tables.append({"name": disp, "columns": cs})
    if path == ":memory:":
        for k, v in sorted(notebook_ns.items()):
            if k in seen or not k.isidentifier() or k.startswith("_"): continue
            if hasattr(v, "schema") and hasattr(v.schema, "items"):
                tables.append({"name": k, "columns": [{"name": str(n), "dtype": str(d)} for n, d in list(v.schema.items())[:200]]})
            elif hasattr(v, "dtypes") and hasattr(v, "columns"):
                tables.append({"name": k, "columns": [{"name": str(n), "dtype": str(d)} for n, d in zip(list(v.columns)[:200], list(v.dtypes)[:200])]})
print("__TB_SCHEMA__" + _j.dumps(tables))
""".strip()
        try:
            out = self._silent_exec(
                f"exec({body!r}, {{'notebook_ns': globals(), '_spec_json': {payload!r}}})",
                timeout=6.0, checked=True,
            )
            tables: list[dict[str, Any]] | None = None
            for line in reversed(out.splitlines()):
                if line.startswith("__TB_SCHEMA__"):
                    parsed = json.loads(line[len("__TB_SCHEMA__") :])
                    if not isinstance(parsed, list):
                        raise RuntimeError("Colab returned an invalid schema response.")
                    tables = parsed
                    break
            if tables is None:
                raise RuntimeError("Colab schema response was incomplete or missing its result marker.")
            self.events.put({"event": "schema", "request_id": request_id, "tables": tables})
        except Exception as err:
            self.events.put({
                "event": "schema",
                "request_id": request_id,
                "tables": [],
                "error": _clip(_scrub_text(str(err), self._secrets()), 1024),
            })

    def serve(self) -> None:
        writer = threading.Thread(target=self._writer_loop, daemon=True)
        writer.start()
        exec_queue: queue.Queue[dict[str, Any] | None] = queue.Queue()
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

            def _exec_loop() -> None:
                while True:
                    cmd = exec_queue.get()
                    if cmd is None or self.stop_event.is_set():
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
                    elif kind.startswith("checkpoint_"):
                        self._handle_checkpoint(cmd)
                    elif kind == "exploration_request":
                        self._handle_exploration(cmd["request_id"], cmd["action"])
                    elif kind == "execute_experiment":
                        self._handle_experiment(
                            cmd["run"], cmd["exploration"], cmd["source"], cmd["names"]
                        )

            exec_thread = threading.Thread(target=_exec_loop, daemon=True)
            exec_thread.start()

            while True:
                line = reader.readline()
                if not line:
                    break
                cmd = json.loads(line.decode("utf-8"))
                kind = cmd.get("command")
                if kind in (
                    "execute", "execute_sql", "exploration_request", "execute_experiment",
                    "checkpoint_capture", "checkpoint_restore", "checkpoint_delete", "checkpoint_download",
                ):
                    exec_queue.put(cmd)
                elif kind == "interrupt":
                    threading.Thread(target=self._interrupt_run, args=(cmd["run"],), daemon=True).start()
                elif kind == "stdin_reply":
                    self._handle_stdin_reply(cmd.get("text"), cmd.get("run"))
                elif kind == "inspect_vars":
                    threading.Thread(target=self._handle_inspect_vars, args=(str(cmd["request_id"]),), daemon=True).start()
                elif kind == "complete":
                    threading.Thread(
                        target=self._handle_complete,
                        args=(str(cmd["request_id"]), str(cmd.get("code", "")), int(cmd.get("line", 0)), int(cmd.get("col", 0))),
                        daemon=True,
                    ).start()
                elif kind == "introspect_schema":
                    threading.Thread(
                        target=self._handle_introspect_schema,
                        args=(str(cmd["request_id"]), cmd.get("connection")), daemon=True,
                    ).start()
                elif kind == "widget_update":
                    pass
        finally:
            reader.close()
            self.stop_event.set()
            exec_queue.put(None)
            with self._lock:
                children = tuple(self._exploration_kernels)
            # Wait for an outstanding request and a bounded delete and verification on shutdown.
            in_flight = (
                KERNEL_CREATE_TIMEOUT
                if any(not child._kernel_creation_done.is_set() for child in children)
                else KERNEL_DELETE_TIMEOUT + KERNEL_CHECK_TIMEOUT
            )
            deadline = time.monotonic() + in_flight + 2 * KERNEL_CHECK_TIMEOUT + 0.5
            cleaners = [
                threading.Thread(target=self._cleanup_exploration, args=(child,), daemon=True)
                for child in children
            ]
            for cleaner in cleaners:
                cleaner.start()
            for cleaner in cleaners:
                cleaner.join(timeout=max(0.0, deadline - time.monotonic()))
            if any(cleaner.is_alive() for cleaner in cleaners):
                logging.getLogger(__name__).warning("Colab exploration kernel cleanup timed out.")
            if self.ws is not None:
                self.ws.close()
            if self.branch and self.kernel_id:
                try:
                    self._delete_exploration_kernel(self.kernel_id)
                except (RuntimeError, OSError, ValueError):
                    logging.getLogger(__name__).warning("Colab branch kernel cleanup failed.")
            self.events.put(None)
            writer.join(timeout=min(2.0, max(0.0, deadline - time.monotonic())))


def main() -> NoReturn:
    if len(sys.argv) >= 2 and sys.argv[1] == "--api":
        raise SystemExit(run_api_mode())
    if len(sys.argv) < 2:
        raise SystemExit("Usage: colab_worker.py [--api | <socket_fd>]")
    with socket.socket(fileno=int(sys.argv[1])) as connection:
        snapshot_codec = sys.argv[2] if len(sys.argv) >= 3 else ""
        chart_formatter = sys.argv[3] if len(sys.argv) >= 4 else ""
        _ColabKernelBridge(connection, snapshot_codec, chart_formatter=chart_formatter).serve()
    raise SystemExit(0)


if __name__ == "__main__":
    main()
