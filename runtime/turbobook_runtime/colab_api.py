"""Google Colab & Drive --api command handlers.

Embedded by ``src/colab.rs`` immediately after ``colab_http.py`` (``COLAB_API_SCRIPT``).
"""

import base64
import contextlib
import hashlib
import http.server
import json
import os
import secrets
import shutil
import sys
import threading
import time
import urllib.parse
import urllib.request
import uuid
import webbrowser
from http import HTTPStatus
from pathlib import Path
from typing import Any

if "_http_json" not in globals():
    import importlib

    _pfx = f"{__package__}." if __package__ else ("" if __name__ == "__main__" else "runtime.turbobook_runtime.")
    _m = importlib.import_module(f"{_pfx}colab_http")
    globals().update({k: getattr(_m, k) for k in dir(_m) if not (k.startswith("__") and k.endswith("__"))})
    del importlib, _pfx, _m

DRIVE_SCOPE = "https://www.googleapis.com/auth/drive"
EMAIL_SCOPE = "https://www.googleapis.com/auth/userinfo.email"
DELETE_POLL_TIMEOUT = 3.0
_DRIVE_FIELDS = "id,name,modifiedTime,headRevisionId,webViewLink,mimeType,size"


def _drive_api_base() -> str:
    return os.environ.get("TURBOBOOK_DRIVE_API_BASE", DEFAULT_DRIVE_API_BASE).rstrip("/")


def _http_bytes(
    method: str,
    url: str,
    *,
    headers: dict[str, str] | None = None,
    timeout: float = 60.0,
    secrets_to_scrub: list[str] | None = None,
) -> bytes:
    return _http_json(
        method, url, headers=headers, timeout=timeout, secrets_to_scrub=secrets_to_scrub, raw_response=True
    )[1]


def _load_custom_oauth_client() -> tuple[str, str | None] | None:
    cfg = _config_dir() / "google-oauth.json"
    if not cfg.is_file():
        return None
    data = json.loads(cfg.read_text(encoding="utf-8"))
    section = data.get("installed") or data.get("web") or data
    client_id = section.get("client_id")
    return (str(client_id), section.get("client_secret")) if client_id else None


def _run_pkce_oauth_login() -> dict[str, Any]:
    _remaining_timeout(180.0)
    client = _load_custom_oauth_client()
    if client is None:
        raise RuntimeError(f"Missing custom OAuth client JSON at {_config_dir() / 'google-oauth.json'}.")
    cid, csec = client
    b64u = lambda b: base64.urlsafe_b64encode(b).rstrip(b"=").decode("ascii")
    verifier = b64u(secrets.token_bytes(32))
    challenge = b64u(hashlib.sha256(verifier.encode("ascii")).digest())
    state = secrets.token_urlsafe(16)
    result: dict[str, str | None] = {"code": None, "error": None}
    done = threading.Event()

    class _CallbackHandler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:  # noqa: N802
            parsed = urllib.parse.urlsplit(self.path)
            if parsed.path != "/callback":
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            if not done.is_set():
                qs = urllib.parse.parse_qs(parsed.query)
                if qs.get("state", [None])[0] != state:
                    result["error"] = "OAuth state mismatch"
                elif "error" in qs:
                    result["error"] = qs["error"][0]
                else:
                    result["code"] = qs.get("code", [None])[0]
                done.set()
            body = b"<html><body><h3>Turbobook Google sign-in complete.</h3><p>You can close this tab.</p></body></html>"
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return

    srv = http.server.HTTPServer(("127.0.0.1", 0), _CallbackHandler)
    redirect_uri = f"http://127.0.0.1:{srv.server_address[1]}/callback"
    _spawn_daemon(srv.serve_forever)
    try:
        auth_url = "https://accounts.google.com/o/oauth2/v2/auth?" + urllib.parse.urlencode(
            {
                "client_id": cid,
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
        wait_s = _remaining_timeout(180.0)
        webbrowser.open(auth_url)
        if not done.wait(timeout=wait_s):
            raise RuntimeError("Timed out waiting for Google OAuth sign-in in browser.")
    finally:
        srv.shutdown()
        srv.server_close()

    if result["error"] or not result["code"]:
        raise RuntimeError(f"Google OAuth sign-in failed: {result['error'] or 'missing code'}")
    form = {
        "client_id": cid,
        "code": result["code"],
        "code_verifier": verifier,
        "grant_type": "authorization_code",
        "redirect_uri": redirect_uri,
    }
    if csec:
        form["client_secret"] = csec
    req = urllib.request.Request(
        _oauth_token_url(),
        data=urllib.parse.urlencode(form).encode(),
        headers={"Content-Type": "application/x-www-form-urlencoded"},
        method="POST",
    )
    with _dl_watch(_dl_end(15.0)), _urlopen(req, _remaining_timeout(15.0)) as resp:
        tok = json.loads(_read_deadline_body(resp, 15.0).decode("utf-8"))
    tok["client_id"] = cid
    if csec:
        tok["client_secret"] = csec
    tok["expiry"] = time.time() + int(tok.get("expires_in", 3600))
    tok["scopes"] = str(tok.get("scope", "")).split()
    _remaining_timeout(15.0)
    _save_custom_oauth_token(tok)
    return {"authenticated": True, "source": "turbobook-oauth"}


def api_auth_status(params: dict[str, Any]) -> dict[str, Any]:
    base = {
        "colab_cli_available": google_colab is not None or shutil.which("colab") is not None,
        "gcloud_available": shutil.which("gcloud") is not None,
        "custom_oauth_configured": _load_custom_oauth_client() is not None,
    }
    try:
        token, meta = resolve_access_token(params.get("token"))
        return {
            "authenticated": True,
            "source": meta.get("source"),
            "account": meta.get("account"),
            "scopes": meta.get("scopes") or [],
            **base,
            "token_present": bool(token),
        }
    except Exception as err:
        return {"authenticated": False, "source": None, "account": None, "scopes": [], **base, "error": str(err)}


def _api_auth_logout(_params: dict[str, Any]) -> dict[str, Any]:
    _check_deadline()
    deleted = _delete_keyring_secret(*_KEYRING_TB)
    token_file = _config_dir() / "google-oauth-token.json"
    _check_deadline()
    if token_file.exists():
        token_file.unlink()
    if not deleted:
        raise RuntimeError("Could not remove saved Google OAuth credentials from the system keyring.")
    return {"logged_out": True}


def _personal_shapes(device: Any) -> tuple[str, ...]:
    if google_colab.resolve_assign_shape(device, high_mem=True).name == "HIGH_RAM":
        return ("SHAPE_STANDARD", "SHAPE_HIGHMEM")
    return ("SHAPE_STANDARD",)


def api_list_specs(params: dict[str, Any]) -> dict[str, Any]:
    token, client = _runtime_access(params)
    if client is not None:
        choices = (
            ("VARIANT_CPU", (google_colab.Accelerator.NONE,)),
            ("VARIANT_GPU", colab_session.GPU_ACCELERATORS.values()),
            ("VARIANT_TPU", colab_session.TPU_ACCELERATORS.values()),
        )
        return {
            "specs": [
                {"variant": variant, "accelerator": dev.value, "shape": shape}
                for variant, devices in choices
                for dev in devices
                for shape in _personal_shapes(dev)
            ]
        }
    data = _colab_req("GET", "runtimespecs", token)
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
            val = key.get(field)
            if not isinstance(val, str) or not val:
                raise ValueError(f"Eligible Colab runtime specification has an invalid {field}")
            spec[field] = val
        specs.append(spec)
    return {"specs": specs}


def api_list_runtimes(params: dict[str, Any]) -> dict[str, Any]:
    token, client = _runtime_access(params)
    if client is not None:
        return {"runtimes": [_sanitize_runtime(_cli_runtime(a)) for a in client.list_assignments()]}
    data = _colab_req("GET", "runtimes", token)
    return {"runtimes": [_sanitize_runtime(rt) for rt in (data.get("runtimes") or [])]}


def api_create_runtime(params: dict[str, Any]) -> dict[str, Any]:
    token, client = _runtime_access(params)
    variant = params.get("variant") or "VARIANT_CPU"
    accel = params.get("accelerator") or "NONE"
    shape = params.get("shape") or "SHAPE_STANDARD"
    body: dict[str, Any] = {"runtimeSpec": {"variant": variant, "accelerator": accel, "shape": shape}}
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
        if not isinstance(accel, str):
            raise ValueError("A Colab accelerator name must be a string.")
        try:
            accelerator = google_colab.Accelerator(accel.upper())
        except ValueError:
            supported = ", ".join(m.value for m in google_colab.Accelerator)
            raise ValueError(
                f"Accelerator {accel!r} is unavailable with the personal Colab CLI. "
                f"Supported accelerators are {supported}."
            ) from None
        assigned = client.assign(
            uuid.uuid4(),
            variants[variant],
            accelerator,
            google_colab.resolve_assign_shape(accelerator, high_mem=shape == "SHAPE_HIGHMEM"),
        )
        return {"runtime": _sanitize_runtime(_cli_runtime(assigned, body["runtimeSpec"])), "created": True}
    status, data = _colab_req("POST", "runtimes", token, body=body, timeout=60.0, include_http_status=True)
    return {
        "runtime": _sanitize_runtime(data) if isinstance(data, dict) else {},
        "created": status == HTTPStatus.CREATED,
    }


def _valid_cli_ep(endpoint: Any) -> bool:
    return (
        isinstance(endpoint, str)
        and bool(endpoint)
        and _RT_RE.fullmatch(f"runtimes/{endpoint}") is not None
        and endpoint not in (".", "..")
    )


def _valid_cli_list_resp(responses: list[Any], expected_count: int) -> bool:
    """Confirm the raw HTTP 200 list body actually parsed cleanly before trusting an empty/absent runtime list."""
    if not responses:
        return False
    resp = responses[-1]
    if getattr(resp, "status_code", None) != 200:
        return False
    raw = getattr(resp, "content", None)
    if not isinstance(raw, (bytes, bytearray)):
        return False
    try:
        text = raw.decode("utf-8")
        if text.startswith(")]}'\n"):
            text = text[5:]
        text = text.strip()
        if not text:
            return False
        body = json.loads(text)
    except (UnicodeDecodeError, ValueError):
        return False
    if isinstance(body, dict):
        coll = body.get("assignments") if "assignments" in body else body.get("runtimes")
        return isinstance(coll, list) and len(coll) == expected_count
    return isinstance(body, list) and len(body) == expected_count and all(isinstance(x, dict) for x in body)


def _poll_deleted(runtime_name: str, check_gone: Any) -> dict[str, str]:
    end = _now() + _remaining_timeout(DELETE_POLL_TIMEOUT)
    with _with_deadline(end):
        while (rem := end - _now()) > 0:
            try:
                gone = check_gone(rem)
            except TimeoutError:
                if _env_dl_expired():
                    raise
                break
            if gone:
                if _now() > end:
                    break
                return {"deleted": runtime_name}
            rem = end - _now()
            if rem <= 0:
                break
            time.sleep(min(0.1, rem))
    raise RuntimeError(f"Colab did not confirm deletion of {runtime_name}; runtime may still be active.")


def api_delete_runtime(params: dict[str, Any]) -> dict[str, str]:
    runtime_name = _valid_runtime_name(params.get("runtime_name"))
    token, client = _runtime_access(params)
    if client is not None:
        endpoint = _cli_assignment(client, runtime_name).endpoint
        session = getattr(client, "_tb_sess", None)
        client.unassign(endpoint)

        def _cli_gone(_rem: float) -> bool:
            captured: list[Any] | None = [] if getattr(session, "_tb_dl", False) else None
            if captured is not None:
                session._tb_cap = captured
            try:
                items = client.list_assignments()
            except TimeoutError:
                raise
            except Exception:
                return False
            finally:
                if captured is not None:
                    session._tb_cap = None
            return (
                isinstance(items, (list, tuple))
                and (captured is None or _valid_cli_list_resp(captured, len(items)))
                and all(_valid_cli_ep(getattr(a, "endpoint", None)) and a.endpoint != endpoint for a in items)
            )

        return _poll_deleted(runtime_name, _cli_gone)

    status, raw = _colab_req("DELETE", runtime_name, token, allow_redirects=False, raw_response=True)
    if status not in (HTTPStatus.OK, HTTPStatus.ACCEPTED, HTTPStatus.NO_CONTENT):
        raise RuntimeError(f"Colab did not confirm deletion of {runtime_name}: deletion failed (HTTP {status}).")
    non_empty = bool(raw)
    if non_empty:
        decoded = None
        with contextlib.suppress(UnicodeDecodeError, ValueError):
            decoded = json.loads(raw.decode("utf-8"))
        if isinstance(decoded, dict) and decoded.get("error") is not None:
            raise RuntimeError(f"Colab did not confirm deletion of {runtime_name}: deletion failed (HTTP {status}).")
    if status == HTTPStatus.ACCEPTED or non_empty:
        return _poll_deleted(
            runtime_name,
            lambda rem: api_get_runtime({"runtime_name": runtime_name, "token": token}, timeout=rem).get("runtime_not_found") is True,
        )
    return {"deleted": runtime_name}


def _runtime_proxy_info(params: dict[str, Any]) -> tuple[str, str]:
    conn = api_get_runtime(params, include_token=True)["runtime"].get("connectionInfo") or {}
    base_url = str(conn.get("url") or "").rstrip("/")
    proxy_token = str(conn.get("token") or "")
    if not base_url or not proxy_token:
        raise RuntimeError("Colab runtime did not return connectionInfo")
    return base_url, proxy_token


def api_upload_file(params: dict[str, Any]) -> dict[str, Any]:
    base_url, proxy_token = _runtime_proxy_info(params)
    remote = str(params["remote_path"]).lstrip("/")
    raw = Path(params["local_path"]).read_bytes()
    _http_json(
        "PUT",
        f"{base_url}/api/contents/{_quote(remote, '/')}",
        headers=_proxy_headers(proxy_token),
        body={"type": "file", "format": "base64", "content": base64.b64encode(raw).decode("ascii")},
        timeout=120.0,
        secrets_to_scrub=[proxy_token],
    )
    return {"remote_path": remote, "bytes": len(raw)}


def api_download_file(params: dict[str, Any]) -> dict[str, Any]:
    base_url, proxy_token = _runtime_proxy_info(params)
    remote = str(params["remote_path"]).lstrip("/")
    local = Path(params["local_path"])
    raw = _http_bytes(
        "GET",
        f"{base_url}/files/{_quote(remote, '/')}",
        headers=_proxy_headers(proxy_token),
        timeout=120.0,
        secrets_to_scrub=[proxy_token],
    )
    _write_atomic_file(local, raw)
    return {"local_path": str(local), "bytes": len(raw)}


def _with_drive_link(meta: dict[str, Any]) -> dict[str, Any]:
    if not meta.get("webViewLink") and meta.get("id"):
        meta["webViewLink"] = f"https://colab.research.google.com/drive/{meta['id']}"
    return meta


def _drive_ctx(params: dict[str, Any]) -> tuple[str, str, dict[str, str]]:
    token, _ = resolve_access_token(params.get("token"))
    base = _drive_api_base()
    return token, base, _google_headers(token, base)


def _drive_file_info(raw: bytes) -> dict[str, Any]:
    return {"sha256": hashlib.sha256(raw).hexdigest(), "bytes": len(raw)}


def api_drive_list(params: dict[str, Any]) -> dict[str, Any]:
    token, base, headers = _drive_ctx(params)
    query_text = str(params.get("query") or "").strip()
    limit = int(params.get("limit") or 30)
    query = "(mimeType = 'application/vnd.google.colaboratory' or name contains '.ipynb') and trashed = false"
    if query_text:
        escaped = query_text.replace("\\", "\\\\").replace("'", "\\'")
        query = f"({query}) and name contains '{escaped}'"
    qs = urllib.parse.urlencode(
        {
            "q": query,
            "orderBy": "modifiedTime desc",
            "pageSize": str(max(1, min(limit, 100))),
            "fields": f"files({_DRIVE_FIELDS})",
        }
    )
    data = _http_json("GET", f"{base}/drive/v3/files?{qs}", headers=headers, secrets_to_scrub=[token])
    return {"files": [_with_drive_link(f) for f in (data.get("files") or [])]}


def api_drive_get_meta(params: dict[str, Any]) -> dict[str, Any]:
    token, base, headers = _drive_ctx(params)
    qs = urllib.parse.urlencode({"fields": _DRIVE_FIELDS})
    meta = _http_json(
        "GET", f"{base}/drive/v3/files/{_quote(str(params['file_id']))}?{qs}", headers=headers, secrets_to_scrub=[token]
    )
    return {"file": _with_drive_link(meta)}


def api_drive_download(params: dict[str, Any]) -> dict[str, Any]:
    token, base, headers = _drive_ctx(params)
    file_id = str(params["file_id"])
    meta = api_drive_get_meta({"file_id": file_id, "token": token})["file"]
    raw = _http_bytes(
        "GET", f"{base}/drive/v3/files/{_quote(file_id)}?alt=media", headers=headers, timeout=60.0, secrets_to_scrub=[token]
    )
    dest = Path(params["local_path"])
    _write_atomic_file(dest, raw)
    return {"file": meta, "local_path": str(dest), **_drive_file_info(raw)}


def api_drive_upload_update(params: dict[str, Any]) -> dict[str, Any]:
    token, base, headers = _drive_ctx(params)
    file_id = str(params["file_id"])
    force = bool(params.get("force", False))
    exp_rev = params.get("expected_revision_id")
    exp_mod = params.get("expected_modified_time")
    if not force and (exp_rev or exp_mod):
        remote = api_drive_get_meta({"file_id": file_id, "token": token})["file"]
        rem_rev, rem_mod = remote.get("headRevisionId"), remote.get("modifiedTime")
        rev_matches = bool(exp_rev and rem_rev and rem_rev == exp_rev)
        mod_matches = bool(not (exp_rev and rem_rev) and exp_mod and rem_mod and rem_mod == exp_mod)
        if not (rev_matches or mod_matches):
            return {"conflict": True, "remote": remote}
    raw = Path(params["local_path"]).read_bytes()
    qs = urllib.parse.urlencode({"uploadType": "media", "fields": _DRIVE_FIELDS})
    updated = _http_json(
        "PATCH",
        f"{base}/upload/drive/v3/files/{_quote(file_id)}?{qs}",
        headers={**headers, "Content-Type": "application/json"},
        raw_bytes=raw,
        timeout=60.0,
        secrets_to_scrub=[token],
    )
    return {"conflict": False, "file": _with_drive_link(updated), **_drive_file_info(raw)}


def api_drive_create(params: dict[str, Any]) -> dict[str, Any]:
    token, base, headers = _drive_ctx(params)
    local_path = Path(params["local_path"])
    name = str(params.get("name") or local_path.name)
    if not name.endswith(".ipynb"):
        name = f"{name}.ipynb"
    raw = local_path.read_bytes()
    meta: dict[str, Any] = {"name": name, "mimeType": "application/vnd.google.colaboratory"}
    if params.get("folder_id"):
        meta["parents"] = [str(params["folder_id"])]
    boundary = f"turbobook_{secrets.token_hex(12)}"
    body = b"".join(
        [
            f"--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n".encode(),
            json.dumps(meta).encode(),
            f"\r\n--{boundary}\r\nContent-Type: application/json\r\n\r\n".encode(),
            raw,
            f"\r\n--{boundary}--\r\n".encode(),
        ]
    )
    qs = urllib.parse.urlencode({"uploadType": "multipart", "fields": _DRIVE_FIELDS})
    created = _http_json(
        "POST",
        f"{base}/upload/drive/v3/files?{qs}",
        headers={**headers, "Content-Type": f"multipart/related; boundary={boundary}"},
        raw_bytes=body,
        timeout=60.0,
        secrets_to_scrub=[token],
    )
    return {"file": _with_drive_link(created), **_drive_file_info(raw)}


def run_api_mode() -> int:
    _env_dl()
    try:
        req = json.loads(sys.stdin.read())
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
        payload = _clean_json({"ok": True, "data": handler(params)})
        sys.stdout.write(json.dumps(payload, ensure_ascii=False) + "\n")
    except Exception as err:
        payload = _clean_json({"ok": False, "error": _scrub_text(str(err))})
        sys.stdout.write(json.dumps(payload, ensure_ascii=False) + "\n")
    sys.stdout.flush()
    return 0


if __name__ == "__main__" and not globals().get("_TB_FACADE_LOAD"):
    raise SystemExit(run_api_mode())
