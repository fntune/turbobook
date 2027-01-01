"""Offline tests for the personal Colab CLI runtime adapter."""

from datetime import datetime, timezone
from enum import Enum
import importlib
import importlib.util
import json
import os
from pathlib import Path
from types import ModuleType, SimpleNamespace
from unittest.mock import ANY, Mock, sentinel

import pytest


def _require_optional(name: str) -> ModuleType:
    if os.environ.get("CI"):
        return importlib.import_module(name)
    return pytest.importorskip(name)


class Variant(Enum):
    DEFAULT = "DEFAULT"
    GPU = "GPU"
    TPU = "TPU"


class Accelerator(Enum):
    NONE = "NONE"
    T4 = "T4"
    V5E1 = "V5E1"


class MachineShape(Enum):
    STANDARD = "STANDARD"
    HIGH_RAM = "HIGH_RAM"


class MissingKeyring(RuntimeError):
    pass


class FailedGoogleRefresh(RuntimeError):
    pass


@pytest.fixture
def auth_worker(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> ModuleType:
    script = Path(__file__).parents[1] / "turbobook_runtime" / "colab_worker.py"
    spec = importlib.util.spec_from_file_location("turbobook_colab_worker", script)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    for variable in (
        "CLOUDSDK_CONFIG",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "TURBOBOOK_COLAB_API_BASE",
        "TURBOBOOK_COLAB_CLI_TOKEN_FILE",
        "TURBOBOOK_COLAB_TOKEN",
        "TURBOBOOK_CONFIG_DIR",
    ):
        monkeypatch.delenv(variable, raising=False)
    monkeypatch.setenv("HOME", str(tmp_path))
    spec.loader.exec_module(module)
    monkeypatch.setattr(module, "_read_keyring_secret", Mock(return_value=None))
    monkeypatch.setattr(module.shutil, "which", Mock(return_value=None))
    monkeypatch.setattr(module.subprocess, "run", Mock(side_effect=AssertionError("Unexpected process")))
    monkeypatch.setattr(module, "_refresh_oauth_token", Mock(side_effect=AssertionError("Unexpected refresh")))
    monkeypatch.setattr(module, "_http_json", Mock(side_effect=AssertionError("Unexpected REST call")))
    return module


@pytest.fixture
def worker(auth_worker: ModuleType, monkeypatch: pytest.MonkeyPatch) -> ModuleType:
    monkeypatch.setattr(auth_worker, "resolve_access_token", Mock(return_value=(
        "fake-access-token", {"source": auth_worker.COLAB_CLI_SOURCE},
    )))
    return auth_worker


@pytest.fixture
def keyring(auth_worker: ModuleType, monkeypatch: pytest.MonkeyPatch) -> Mock:
    keyring = Mock(spec=["get_password", "set_password"])
    monkeypatch.setattr(auth_worker, "google_colab", sentinel.installed_cli)
    monkeypatch.setattr(auth_worker, "keyring", keyring, raising=False)
    monkeypatch.setattr(auth_worker, "NoKeyringError", MissingKeyring, raising=False)
    return keyring


@pytest.fixture
def cli(worker: ModuleType, monkeypatch: pytest.MonkeyPatch) -> Mock:
    active = [_assignment("session-extra"), _assignment("session")]
    client = Mock(spec=["list_assignments", "assign", "unassign"])
    client.list_assignments.side_effect = lambda: list(active)
    client.unassign.side_effect = lambda ep: active[:] if not any(a.endpoint == ep for a in active) else active.__setitem__(slice(None), [a for a in active if a.endpoint != ep])
    client.assign.return_value = _assignment("t4", Variant.GPU, Accelerator.T4, MachineShape.HIGH_RAM)
    fake_cli = SimpleNamespace(
        Client=Mock(return_value=client),
        Prod=Mock(return_value=sentinel.production),
        Variant=Variant,
        Accelerator=Accelerator,
        resolve_assign_shape=Mock(return_value=MachineShape.HIGH_RAM),
    )
    monkeypatch.setattr(worker, "google_colab", fake_cli)
    monkeypatch.setattr(worker, "Credentials", Mock(return_value=sentinel.credential), raising=False)
    monkeypatch.setattr(worker, "AuthorizedSession", Mock(return_value=sentinel.session), raising=False)
    return client


def _assignment(
    endpoint: str,
    variant: Variant = Variant.DEFAULT,
    accelerator: Accelerator = Accelerator.NONE,
    machine_shape: MachineShape = MachineShape.STANDARD,
) -> SimpleNamespace:
    return SimpleNamespace(
        endpoint=endpoint,
        variant=variant,
        accelerator=accelerator,
        machine_shape=machine_shape,
        runtime_proxy_info=SimpleNamespace(
            url=f"https://{endpoint}.invalid",
            token=f"fake-proxy-token-{endpoint}",
            expires_at=lambda: datetime(2030, 1, 1, tzinfo=timezone.utc),
        ),
    )


def test_personal_specs_use_cli_options_without_allocating(
    worker: ModuleType, cli: Mock, monkeypatch: pytest.MonkeyPatch,
) -> None:
    session = SimpleNamespace(GPU_ACCELERATORS={"t4": Accelerator.T4}, TPU_ACCELERATORS={"v5e1": Accelerator.V5E1})
    monkeypatch.setattr(worker, "colab_session", session, raising=False)
    worker.google_colab.resolve_assign_shape.side_effect = [
        MachineShape.HIGH_RAM, MachineShape.HIGH_RAM, MachineShape.STANDARD,
    ]
    choices = worker.api_list_specs({})["specs"]
    assert [(item["variant"], item["accelerator"], item["shape"]) for item in choices] == [
        ("VARIANT_CPU", "NONE", "SHAPE_STANDARD"),
        ("VARIANT_CPU", "NONE", "SHAPE_HIGHMEM"),
        ("VARIANT_GPU", "T4", "SHAPE_STANDARD"),
        ("VARIANT_GPU", "T4", "SHAPE_HIGHMEM"),
        ("VARIANT_TPU", "V5E1", "SHAPE_STANDARD"),
    ]
    worker._http_json.assert_not_called()
    cli.assign.assert_not_called()


def test_personal_runtime_list_and_exact_lookup_hide_proxy_tokens(worker: ModuleType, cli: Mock) -> None:
    listed = worker.api_list_runtimes({})["runtimes"]
    assert [runtime["name"] for runtime in listed] == ["runtimes/session-extra", "runtimes/session"]
    assert "fake-proxy-token" not in json.dumps(listed)

    selected = worker.api_get_runtime({"runtime_name": "/runtimes/session"})["runtime"]
    assert selected == listed[1]
    assert selected["runtimeSpec"] == {
        "variant": "VARIANT_CPU", "accelerator": "NONE", "shape": "SHAPE_STANDARD",
    }
    assert selected["connectionInfo"] == {
        "url": "https://session.invalid", "expireTime": "2030-01-01T00:00:00+00:00", "hasToken": True,
    }
    internal = worker.api_get_runtime({"runtime_name": "session"}, include_token=True)["runtime"]
    assert internal["connectionInfo"]["token"] == "fake-proxy-token-session"
    with pytest.raises(ValueError, match="no longer in the signed-in Colab account"):
        worker.api_get_runtime({"runtime_name": "sess"})


def test_personal_t4_creation_and_exact_deletion(worker: ModuleType, cli: Mock) -> None:
    spec = {"variant": "VARIANT_GPU", "accelerator": "T4", "shape": "SHAPE_HIGHMEM"}
    created = worker.api_create_runtime(spec)["runtime"]

    worker.google_colab.resolve_assign_shape.assert_called_once_with(Accelerator.T4, high_mem=True)
    cli.assign.assert_called_once_with(ANY, Variant.GPU, Accelerator.T4, MachineShape.HIGH_RAM)
    assert created["name"] == "runtimes/t4"
    assert created["runtimeSpec"] == spec
    assert "fake-proxy-token" not in json.dumps(created)

    with pytest.raises(ValueError, match="no longer in the signed-in Colab account"):
        worker.api_delete_runtime({"runtime_name": "sess"})
    cli.unassign.assert_not_called()
    assert worker.api_delete_runtime({"runtime_name": "session"}) == {"deleted": "runtimes/session"}
    cli.unassign.assert_called_once_with("session")


@pytest.mark.parametrize("variant, accelerator", [("VARIANT_GPU", "V100"), ("VARIANT_TPU", "v28")])
def test_personal_creation_reports_supported_accelerators(
    worker: ModuleType, cli: Mock, variant: str, accelerator: str,
) -> None:
    with pytest.raises(ValueError) as error:
        worker.api_create_runtime({"variant": variant, "accelerator": accelerator})

    assert str(error.value) == (
        f"Accelerator {accelerator!r} is unavailable with the personal Colab CLI. "
        "Supported accelerators are NONE, T4, V5E1."
    )
    cli.assign.assert_not_called()
    worker._http_json.assert_not_called()


@pytest.mark.parametrize("override_base", [False, True])
def test_public_rest_path_remains_available(
    worker: ModuleType, cli: Mock, monkeypatch: pytest.MonkeyPatch, override_base: bool,
) -> None:
    base = worker.DEFAULT_COLAB_API_BASE
    params = {}
    if override_base:
        base = "https://colab-api.invalid"
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", f"{base}/")
    else:
        params = {"token": "fake-access-token"}
        worker.resolve_access_token.return_value = "fake-access-token", {"source": "explicit"}
    worker._http_json.side_effect = None
    worker._http_json.return_value = {"runtimes": [{"name": "runtimes/rest"}]}

    runtimes = worker.api_list_runtimes(params)["runtimes"]

    assert [runtime["name"] for runtime in runtimes] == ["runtimes/rest"]
    worker._http_json.assert_called_once_with(
        "GET", f"{base}/v1beta/runtimes", headers=ANY, secrets_to_scrub=["fake-access-token"],
    )
    assert worker._http_json.call_args.kwargs["headers"]["Authorization"] == "Bearer fake-access-token"
    worker.google_colab.Client.assert_not_called()


def test_personal_accelerator_validation_keeps_public_rest_spec(worker: ModuleType, cli: Mock) -> None:
    worker.resolve_access_token.return_value = "fake-access-token", {"source": "explicit"}
    worker._http_json.side_effect = None
    worker._http_json.return_value = 201, {"name": "runtimes/rest"}
    spec = {"variant": "VARIANT_GPU", "accelerator": "V100", "shape": "SHAPE_STANDARD"}

    assert worker.api_create_runtime(spec)["runtime"]["name"] == "runtimes/rest"

    assert worker._http_json.call_args.kwargs["body"] == {"runtimeSpec": spec}
    cli.assign.assert_not_called()


def test_missing_colab_keyring_uses_configured_adc(
    auth_worker: ModuleType, keyring: Mock, monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    keyring.get_password.side_effect = MissingKeyring("no backend")
    adc_file = tmp_path / "adc.json"
    adc_file.write_text(json.dumps({
        "type": "authorized_user", "client_id": "fake-client", "refresh_token": "fake-refresh",
    }), encoding="utf-8")
    monkeypatch.setenv("GOOGLE_APPLICATION_CREDENTIALS", str(adc_file))
    auth_worker._refresh_oauth_token.side_effect = None
    auth_worker._refresh_oauth_token.return_value = {"access_token": "fake-adc-token", "expiry": 2_000_000_000}

    token, details = auth_worker.resolve_access_token()

    assert token == "fake-adc-token"
    assert details["source"] == "gcloud ADC"
    auth_worker._refresh_oauth_token.assert_called_once_with("fake-client", "fake-refresh", None)


def test_explicit_tokens_take_precedence_over_keyring(
    auth_worker: ModuleType, keyring: Mock, monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", "fake-env-token")

    assert auth_worker.resolve_access_token("fake-explicit-token")[0] == "fake-explicit-token"
    assert auth_worker.resolve_access_token()[0] == "fake-env-token"
    with pytest.raises(ValueError, match="explicit Colab access token must be a nonempty string"):
        auth_worker.resolve_access_token(" ")

    keyring.get_password.assert_not_called()
    auth_worker._read_keyring_secret.assert_not_called()


@pytest.mark.parametrize("raw", ["", "{", "[]"])
def test_invalid_colab_keyring_credential_stops_discovery(
    auth_worker: ModuleType, keyring: Mock, monkeypatch: pytest.MonkeyPatch, raw: str,
) -> None:
    keyring.get_password.return_value = raw
    adc = Mock(side_effect=AssertionError("Unexpected switch to ADC"))
    monkeypatch.setattr(auth_worker, "_resolve_adc_token", adc)

    with pytest.raises(RuntimeError, match="saved google-colab-cli.*credential is invalid"):
        auth_worker.resolve_access_token()

    adc.assert_not_called()


def test_failed_colab_refresh_stops_discovery(
    auth_worker: ModuleType, keyring: Mock, monkeypatch: pytest.MonkeyPatch,
) -> None:
    keyring.get_password.return_value = "{}"
    refresh = Mock(side_effect=FailedGoogleRefresh("fake-private-refresh-detail"))
    credentials = Mock()
    credentials.from_authorized_user_info.return_value = SimpleNamespace(valid=False, refresh=refresh)
    monkeypatch.setattr(auth_worker, "Credentials", credentials, raising=False)
    monkeypatch.setattr(auth_worker, "GoogleRequest", Mock(), raising=False)
    monkeypatch.setattr(auth_worker, "GoogleAuthError", FailedGoogleRefresh, raising=False)
    adc = Mock(side_effect=AssertionError("Unexpected switch to ADC"))
    monkeypatch.setattr(auth_worker, "_resolve_adc_token", adc)

    status = auth_worker.api_auth_status({})

    assert not status["authenticated"]
    assert status["error"] == "Cannot refresh the saved Colab CLI credential. Sign in with `colab sessions`."
    keyring.set_password.assert_not_called()
    adc.assert_not_called()


def test_invalid_configured_adc_does_not_switch_to_default_file(
    auth_worker: ModuleType, monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    default_adc = tmp_path / "application_default_credentials.json"
    default_adc.write_text(json.dumps({"type": "authorized_user", "token": "fake-default-token"}), encoding="utf-8")
    monkeypatch.setenv("CLOUDSDK_CONFIG", str(tmp_path))
    monkeypatch.setenv("GOOGLE_APPLICATION_CREDENTIALS", str(tmp_path / "missing.json"))

    with pytest.raises(RuntimeError, match="configured gcloud ADC credential file is missing"):
        auth_worker.resolve_access_token()

    auth_worker.subprocess.run.assert_not_called()


def test_expired_turbobook_credential_stops_discovery(
    auth_worker: ModuleType, keyring: Mock, tmp_path: Path,
) -> None:
    config = tmp_path / ".config" / "turbobook"
    config.mkdir(parents=True)
    (config / "google-oauth-token.json").write_text(
        json.dumps({"access_token": "fake-expired-token", "expiry": 1}), encoding="utf-8",
    )

    with pytest.raises(RuntimeError, match="turbobook-oauth credential has no usable access token"):
        auth_worker.resolve_access_token()

    keyring.get_password.assert_not_called()


@pytest.mark.parametrize("project", [None, "notebook-test"])
def test_google_api_quota_project_is_explicit(
    worker: ModuleType, monkeypatch: pytest.MonkeyPatch, project: str | None,
) -> None:
    monkeypatch.delenv("TURBOBOOK_DRIVE_API_BASE", raising=False)
    if project is None:
        monkeypatch.delenv("GOOGLE_CLOUD_QUOTA_PROJECT", raising=False)
    else:
        monkeypatch.setenv("GOOGLE_CLOUD_QUOTA_PROJECT", project)
    worker._http_json.side_effect = None
    worker._http_json.return_value = {}

    worker.api_list_specs({})
    worker.api_drive_list({})
    for call in worker._http_json.call_args_list:
        assert call.kwargs["headers"].get("X-Goog-User-Project") == project


def test_quota_project_stays_off_custom_endpoints_and_kernel(
    worker: ModuleType, monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv("GOOGLE_CLOUD_QUOTA_PROJECT", "notebook-test")
    monkeypatch.setenv("TURBOBOOK_DRIVE_API_BASE", "https://drive.invalid")
    monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", "https://colab.invalid")
    worker._http_json.side_effect = None
    worker._http_json.return_value = {}
    worker.api_list_specs({})
    worker.api_drive_list({})
    assert "X-Goog-User-Project" not in worker._proxy_headers("fake-proxy-token")
    for call in worker._http_json.call_args_list:
        assert "X-Goog-User-Project" not in call.kwargs["headers"]


@pytest.mark.parametrize("project", ["", "x\r\nOther: header"])
def test_invalid_quota_project_prevents_request(
    worker: ModuleType, monkeypatch: pytest.MonkeyPatch, project: str,
) -> None:
    monkeypatch.setenv("GOOGLE_CLOUD_QUOTA_PROJECT", project)
    with pytest.raises(ValueError, match="GOOGLE_CLOUD_QUOTA_PROJECT"):
        worker.api_list_specs({})
    worker._http_json.assert_not_called()


def test_personal_cli_credential_refresh_and_listing_honor_tb_deadline_epoch_ms(
    auth_worker: ModuleType, keyring: Mock, monkeypatch: pytest.MonkeyPatch,
) -> None:
    import time

    # 1. Expired TB_DEADLINE_EPOCH_MS=1 aborts personal CLI credential refresh BEFORE calling login.refresh().
    keyring.get_password.return_value = "{}"
    refresh = Mock(side_effect=AssertionError("login.refresh must not run past deadline"))
    credentials = Mock()
    credentials.from_authorized_user_info.return_value = SimpleNamespace(valid=False, refresh=refresh)
    monkeypatch.setattr(auth_worker, "Credentials", credentials, raising=False)
    monkeypatch.setattr(auth_worker, "GoogleRequest", Mock(), raising=False)
    monkeypatch.setattr(auth_worker, "GoogleAuthError", FailedGoogleRefresh, raising=False)
    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", "1")

    with pytest.raises(TimeoutError, match="deadline"):
        auth_worker.resolve_access_token()
    refresh.assert_not_called()

    # 2. Future deadline clamps timeout passed through _DeadlineTransport to GoogleRequest.
    seen_timeouts: list[float] = []

    def fake_inner_request(*_a: object, **kw: object) -> str:
        seen_timeouts.append(float(kw["timeout"]))  # type: ignore[arg-type]
        return "ok"

    def fake_refresh(transport: object) -> None:
        assert callable(transport)
        transport("https://oauth2.googleapis.com/token", method="POST")

    credentials.from_authorized_user_info.return_value = SimpleNamespace(
        valid=False, refresh=fake_refresh, token="refreshed-tok", scopes=[], account="u@example.com",
        to_json=lambda: '{"token":"refreshed-tok"}',
    )
    monkeypatch.setattr(auth_worker, "GoogleRequest", Mock(return_value=fake_inner_request), raising=False)
    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 5.0) * 1000)))
    tok, _meta = auth_worker.resolve_access_token()
    assert tok == "refreshed-tok"
    assert len(seen_timeouts) == 1 and 0.5 < seen_timeouts[0] <= 4.5

    # 3. Expired TB_DEADLINE_EPOCH_MS=1 aborts personal CLI assignment listing BEFORE calling list_assignments/session.request.
    seen_session_calls: list[dict[str, object]] = []

    class FakeSession:
        def request(self, method: str, url: str, **kw: object) -> str:
            seen_session_calls.append({"method": method, "url": url, "timeout": kw.get("timeout")})
            return "resp"

        def get(self, url: str, **kw: object) -> str:
            return self.request("GET", url, **kw)

    session_obj = FakeSession()
    list_mock = Mock(side_effect=lambda: session_obj.get("https://colab.invalid/assignments"))
    fake_cli = SimpleNamespace(
        Client=Mock(return_value=SimpleNamespace(list_assignments=list_mock)),
        Prod=Mock(return_value=sentinel.production),
    )
    monkeypatch.setattr(auth_worker, "google_colab", fake_cli)
    monkeypatch.setattr(auth_worker, "Credentials", Mock(return_value=sentinel.credential), raising=False)
    monkeypatch.setattr(auth_worker, "AuthorizedSession", Mock(return_value=session_obj), raising=False)
    monkeypatch.setattr(auth_worker, "resolve_access_token", Mock(return_value=("tok", {"source": auth_worker.COLAB_CLI_SOURCE})))

    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", "1")
    with pytest.raises(TimeoutError, match="deadline"):
        auth_worker.api_list_runtimes({})
    list_mock.assert_not_called()
    assert seen_session_calls == []

    # 4. Future deadline wraps AuthorizedSession.request to clamp per-call timeout (scalar & tuple) and rejects if expired mid-flight!
    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 5.0) * 1000)))
    _tok, _client = auth_worker._runtime_access({})
    session_obj.get("https://colab.invalid/assignments")
    session_obj.get("https://colab.invalid/assignments", timeout=(10.0, 20.0))
    assert len(seen_session_calls) == 2
    t1 = seen_session_calls[0]["timeout"]
    t2 = seen_session_calls[1]["timeout"]
    assert isinstance(t1, float) and 0.5 < t1 <= 4.5
    assert isinstance(t2, tuple) and 0.5 < t2[0] <= 4.5 and 0.5 < t2[1] <= 4.5

    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", "1")
    with pytest.raises(TimeoutError, match="deadline"):
        session_obj.get("https://colab.invalid/assignments")
    assert len(seen_session_calls) == 2

    # 5. 2-tuple timeout containing None does not raise TypeError.
    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 5.0) * 1000)))
    session_obj.get("https://colab.invalid/assignments", timeout=(10.0, None))
    t3 = seen_session_calls[-1]["timeout"]
    assert isinstance(t3, tuple) and 0.5 < t3[0] <= 4.5 and 0.5 < t3[1] <= 4.5


def test_personal_cli_redirects_respect_tb_deadline_epoch_ms_mock_session(
    auth_worker: ModuleType, monkeypatch: pytest.MonkeyPatch,
) -> None:
    import time

    # Pure-stdlib test of Session.send() redirect clamping (works even when `requests` is absent).
    hops_sent: list[tuple[str, float]] = []

    class FakeRedirectSession:
        def request(self, method: str, url: str, **kwargs: object) -> str:
            return self.send((method, url), **kwargs)

        def send(self, req: tuple[str, str], **kwargs: object) -> str:
            timeout = float(kwargs["timeout"])  # type: ignore[arg-type]
            hops_sent.append((req[1], timeout))
            delay = 0.92
            if delay > timeout:
                time.sleep(timeout)
                raise TimeoutError("hop timed out")
            time.sleep(delay)
            hop_idx = int(req[1].rsplit("/hop", 1)[1])
            if hop_idx < 3:
                # Mimic requests.Session.resolve_redirects passing original timeout to self.send().
                return self.send((req[0], f"https://example.invalid/hop{hop_idx + 1}"), timeout=kwargs["timeout"])
            return "final-ok"

    # 1. Assignment listing session aborts strictly before 2.5s deadline across 0.92s 307 hops.
    sess = auth_worker._wrap_deadline_session(FakeRedirectSession())
    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.5) * 1000)))
    t0 = time.monotonic()
    with pytest.raises(TimeoutError):
        sess.request("GET", "https://example.invalid/hop0")
    elapsed = time.monotonic() - t0
    assert elapsed < 2.5, f"Exceeded 2.5s deadline: {elapsed:.2f}s"
    assert all(url != "https://example.invalid/hop3" for url, _ in hops_sent)
    assert len(hops_sent) == 2 and hops_sent[1][1] < hops_sent[0][1]

    # 2. _DeadlineTransport wraps inner.session.send() too.
    hops_sent.clear()
    inner = SimpleNamespace(session=FakeRedirectSession())
    inner_call = lambda url, **kw: inner.session.request("POST", url, **kw)
    inner_call.session = inner.session  # type: ignore[attr-defined]
    transport = auth_worker._DeadlineTransport(inner_call)
    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.5) * 1000)))
    t0 = time.monotonic()
    with pytest.raises(TimeoutError):
        transport("https://example.invalid/hop0")
    elapsed = time.monotonic() - t0
    assert elapsed < 2.5, f"Exceeded 2.5s deadline: {elapsed:.2f}s"
    assert all(url != "https://example.invalid/hop3" for url, _ in hops_sent)


def test_personal_cli_real_http_307_redirects_abort_before_tb_deadline_epoch_ms(
    auth_worker: ModuleType, keyring: Mock, monkeypatch: pytest.MonkeyPatch,
) -> None:
    import http.server
    import socketserver
    import threading
    import time

    _require_optional("requests")
    google_requests = _require_optional("google.auth.transport.requests")
    google_creds = _require_optional("google.oauth2.credentials")
    google_exc = _require_optional("google.auth.exceptions")

    seen_paths: list[str] = []

    class Slow307Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: object) -> None:  # noqa: A002
            return

        def _handle(self) -> None:
            length = int(self.headers.get("Content-Length") or "0")
            if length > 0:
                self.rfile.read(length)
            seen_paths.append(self.path)
            if self.path in ("/hop0", "/hop1", "/hop2"):
                time.sleep(0.92)
                nxt = f"/hop{int(self.path[-1]) + 1}"
                try:
                    self.send_response(307)
                    self.send_header("Location", nxt)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                except OSError:
                    pass
                return
            body = json.dumps({"access_token": "late-tok", "expires_in": 3600, "assignments": []}).encode()
            try:
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            except OSError:
                pass

        do_GET = _handle  # noqa: N815
        do_POST = _handle  # noqa: N815

    class _Srv(socketserver.ThreadingMixIn, http.server.HTTPServer):
        daemon_threads = True

    srv = _Srv(("127.0.0.1", 0), Slow307Handler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{srv.server_address[1]}"
    try:
        # 1. Assignment listing via real AuthorizedSession wrapped by _runtime_access aborts before 2.5s.
        def fake_client(_env: object, session: object) -> object:
            return SimpleNamespace(list_assignments=lambda: session.get(f"{base}/hop0"))  # type: ignore[attr-defined]

        monkeypatch.setattr(auth_worker, "google_colab", SimpleNamespace(Client=fake_client, Prod=lambda: sentinel.prod))
        monkeypatch.setattr(auth_worker, "Credentials", google_creds.Credentials, raising=False)
        monkeypatch.setattr(auth_worker, "AuthorizedSession", google_requests.AuthorizedSession, raising=False)
        monkeypatch.setattr(auth_worker, "resolve_access_token", Mock(return_value=("tok", {"source": auth_worker.COLAB_CLI_SOURCE})))

        seen_paths.clear()
        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.5) * 1000)))
        t0 = time.monotonic()
        with pytest.raises(TimeoutError, match="deadline"):
            auth_worker.api_list_runtimes({})
        elapsed_list = time.monotonic() - t0
        assert elapsed_list < 2.5, f"Assignment listing exceeded 2.5s deadline: {elapsed_list:.2f}s"
        assert "/hop3" not in seen_paths, f"Should have aborted before /hop3: {seen_paths}"

        # 2. Credential refresh via real Credentials.refresh(_DeadlineTransport(GoogleRequest())) aborts before 2.5s.
        monkeypatch.undo()
        local_creds = google_creds.Credentials(
            token=None,
            refresh_token="rtok",
            token_uri=f"{base}/hop0",
            client_id="cid",
            client_secret="csec",
        )
        creds_cls = SimpleNamespace(from_authorized_user_info=lambda _info: local_creds)
        monkeypatch.setattr(auth_worker, "google_colab", sentinel.installed_cli)
        monkeypatch.setattr(auth_worker, "keyring", keyring, raising=False)
        monkeypatch.setattr(auth_worker, "NoKeyringError", MissingKeyring, raising=False)
        monkeypatch.setattr(auth_worker, "Credentials", creds_cls, raising=False)
        monkeypatch.setattr(auth_worker, "GoogleRequest", google_requests.Request, raising=False)
        monkeypatch.setattr(auth_worker, "GoogleAuthError", google_exc.GoogleAuthError, raising=False)
        keyring.get_password.return_value = json.dumps({
            "client_id": "cid",
            "client_secret": "csec",
            "refresh_token": "rtok",
        })

        seen_paths.clear()
        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.5) * 1000)))
        t0 = time.monotonic()
        with pytest.raises(TimeoutError, match="deadline"):
            auth_worker._resolve_colab_cli_token()
        elapsed_refresh = time.monotonic() - t0
        assert elapsed_refresh < 2.5, f"Credential refresh exceeded 2.5s deadline: {elapsed_refresh:.2f}s"
        assert "/hop0" in seen_paths and "/hop3" not in seen_paths, f"Should have aborted before /hop3: {seen_paths}"
    finally:
        srv.shutdown()
        srv.server_close()


def test_personal_cli_slow_chunked_bodies_after_redirect_abort_before_tb_deadline_epoch_ms(
    auth_worker: ModuleType, keyring: Mock, monkeypatch: pytest.MonkeyPatch,
) -> None:
    import http.server
    import socketserver
    import threading
    import time

    _require_optional("requests")
    google_requests = _require_optional("google.auth.transport.requests")
    google_creds = _require_optional("google.oauth2.credentials")
    google_exc = _require_optional("google.auth.exceptions")

    chunks_payload = [b'{"access_token":', b'"late-tok",', b'"expires_in":', b'3600,', b'"assignments":', b'[]}']

    class SlowChunkedHandler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, format: str, *args: object) -> None:  # noqa: A002
            return

        def _handle(self) -> None:
            length = int(self.headers.get("Content-Length") or "0")
            if length > 0:
                self.rfile.read(length)
            if self.path == "/redir-302":
                self.send_response(302)
                self.send_header("Location", "/slow-chunks")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            if self.path == "/redir-307":
                self.send_response(307)
                self.send_header("Location", "/slow-chunks")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            if self.path == "/fast-chunks":
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Transfer-Encoding", "chunked")
                self.end_headers()
                for part in chunks_payload:
                    self.wfile.write(f"{len(part):x}\r\n".encode("ascii") + part + b"\r\n")
                self.wfile.write(b"0\r\n\r\n")
                self.wfile.flush()
                return
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            try:
                for part in chunks_payload:
                    time.sleep(0.4)
                    self.wfile.write(f"{len(part):x}\r\n".encode("ascii") + part + b"\r\n")
                    self.wfile.flush()
                self.wfile.write(b"0\r\n\r\n")
                self.wfile.flush()
            except OSError:
                pass

        do_GET = _handle  # noqa: N815
        do_POST = _handle  # noqa: N815

    class _Srv(socketserver.ThreadingMixIn, http.server.HTTPServer):
        daemon_threads = True

    srv = _Srv(("127.0.0.1", 0), SlowChunkedHandler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{srv.server_address[1]}"
    try:
        # 1. Assignment listing via AuthorizedSession + 302 redirect + 6x400ms chunks aborts < 2.0s deadline.
        def fake_client(_env: object, session: object) -> object:
            return SimpleNamespace(list_assignments=lambda: session.get(f"{base}/redir-302").json()["assignments"])  # type: ignore[attr-defined]

        monkeypatch.setattr(auth_worker, "google_colab", SimpleNamespace(Client=fake_client, Prod=lambda: sentinel.prod))
        monkeypatch.setattr(auth_worker, "Credentials", google_creds.Credentials, raising=False)
        monkeypatch.setattr(auth_worker, "AuthorizedSession", google_requests.AuthorizedSession, raising=False)
        monkeypatch.setattr(auth_worker, "resolve_access_token", Mock(return_value=("tok", {"source": auth_worker.COLAB_CLI_SOURCE})))

        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.0) * 1000)))
        t0 = time.monotonic()
        with pytest.raises(TimeoutError, match="deadline"):
            auth_worker.api_list_runtimes({})
        elapsed_list = time.monotonic() - t0
        assert elapsed_list < 2.0, f"Slow chunked assignment listing exceeded 2.0s deadline: {elapsed_list:.2f}s"

        # Fast chunked response succeeds within a 2.0s deadline.
        def fake_fast_client(_env: object, session: object) -> object:
            return SimpleNamespace(list_assignments=lambda: session.get(f"{base}/fast-chunks").json()["assignments"])  # type: ignore[attr-defined]

        monkeypatch.setattr(auth_worker, "google_colab", SimpleNamespace(Client=fake_fast_client, Prod=lambda: sentinel.prod))
        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.0) * 1000)))
        assert auth_worker.api_list_runtimes({}) == {"runtimes": []}

        # 2. Credential refresh via _DeadlineTransport + 307 redirect + 6x400ms chunks aborts < 2.0s and never saves token.
        monkeypatch.undo()
        local_creds = google_creds.Credentials(
            token=None,
            refresh_token="rtok",
            token_uri=f"{base}/redir-307",
            client_id="cid",
            client_secret="csec",
        )
        creds_cls = SimpleNamespace(from_authorized_user_info=lambda _info: local_creds)
        monkeypatch.setattr(auth_worker, "google_colab", sentinel.installed_cli)
        monkeypatch.setattr(auth_worker, "keyring", keyring, raising=False)
        monkeypatch.setattr(auth_worker, "NoKeyringError", MissingKeyring, raising=False)
        monkeypatch.setattr(auth_worker, "Credentials", creds_cls, raising=False)
        monkeypatch.setattr(auth_worker, "GoogleRequest", google_requests.Request, raising=False)
        monkeypatch.setattr(auth_worker, "GoogleAuthError", google_exc.GoogleAuthError, raising=False)
        keyring.get_password.return_value = json.dumps({
            "client_id": "cid", "client_secret": "csec", "refresh_token": "rtok",
        })
        keyring.set_password.reset_mock()

        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.0) * 1000)))
        t0 = time.monotonic()
        with pytest.raises(TimeoutError, match="deadline"):
            auth_worker._resolve_colab_cli_token()
        elapsed_refresh = time.monotonic() - t0
        assert elapsed_refresh < 2.0, f"Slow chunked credential refresh exceeded 2.0s deadline: {elapsed_refresh:.2f}s"
        keyring.set_password.assert_not_called()

        # 3. Direct urllib helpers (_http_json and _http_bytes) also abort slow chunked bodies < 2.0s.
        monkeypatch.undo()
        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.0) * 1000)))
        t0 = time.monotonic()
        with pytest.raises(TimeoutError, match="deadline"):
            auth_worker._http_json("GET", f"{base}/redir-302")
        assert time.monotonic() - t0 < 2.0

        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.0) * 1000)))
        t0 = time.monotonic()
        with pytest.raises(TimeoutError, match="deadline"):
            auth_worker._http_bytes("GET", f"{base}/redir-302")
        assert time.monotonic() - t0 < 2.0
    finally:
        srv.shutdown()
        srv.server_close()


def test_personal_cli_delete_verifies_absence_from_assignments_after_202(
    worker: ModuleType, monkeypatch: pytest.MonkeyPatch,
) -> None:
    import http.server
    import socketserver
    import threading

    requests = _require_optional("requests")
    monkeypatch.setattr(worker, "DELETE_POLL_TIMEOUT", 0.35)

    state = {"endpoints": ["rt", "other"], "drop_on_poll": None, "polls_after_unassign": 0, "unassigned": 0, "malformed": False}

    class PersonalCliHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: object) -> None:  # noqa: A002
            return

        def do_GET(self) -> None:  # noqa: N802
            if self.path == "/assignments":
                if state["unassigned"] > 0:
                    state["polls_after_unassign"] += 1
                    if state["drop_on_poll"] is not None and state["polls_after_unassign"] >= state["drop_on_poll"]:
                        state["endpoints"] = [e for e in state["endpoints"] if e != "rt"]
                if state["malformed"]:
                    body = b'{"bad": true}'
                else:
                    body = json.dumps([{"endpoint": ep} for ep in state["endpoints"]]).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()

        def do_POST(self) -> None:  # noqa: N802
            if self.path == "/unassign/rt":
                state["unassigned"] += 1
                self.send_response(202)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()

    class _Srv(socketserver.ThreadingMixIn, http.server.HTTPServer):
        daemon_threads = True

    srv = _Srv(("127.0.0.1", 0), PersonalCliHandler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{srv.server_address[1]}"
    try:
        class LocalPersonalClient:
            def __init__(self, _env: object, session: object) -> None:
                self._session = session

            def list_assignments(self) -> object:
                data = self._session.get(f"{base}/assignments").json()  # type: ignore[attr-defined]
                if not isinstance(data, list):
                    return data
                return [_assignment(item["endpoint"]) for item in data]

            def unassign(self, endpoint: str) -> None:
                resp = self._session.post(f"{base}/unassign/{endpoint}")  # type: ignore[attr-defined]
                assert resp.status_code == 202 and resp.content == b""

        monkeypatch.setattr(worker, "google_colab", SimpleNamespace(Client=LocalPersonalClient, Prod=lambda: sentinel.prod))
        monkeypatch.setattr(worker, "Credentials", Mock(return_value=sentinel.cred), raising=False)
        monkeypatch.setattr(worker, "AuthorizedSession", lambda _cred: requests.Session(), raising=False)

        # 1. HTTP 202 empty body while `runtimes/rt` stays in assignments MUST raise (never return deleted).
        with pytest.raises(RuntimeError, match="did not confirm deletion"):
            worker.api_delete_runtime({"runtime_name": "runtimes/rt"})
        assert state["unassigned"] == 1
        assert state["polls_after_unassign"] >= 1
        assert "rt" in state["endpoints"]

        # 2. Malformed assignment response during verification MUST raise rather than falsely confirming deletion.
        state["unassigned"] = 0
        state["polls_after_unassign"] = 0

        class MalformedAfterUnassignClient(LocalPersonalClient):
            def unassign(self, endpoint: str) -> None:
                super().unassign(endpoint)
                state["malformed"] = True

        monkeypatch.setattr(worker, "google_colab", SimpleNamespace(Client=MalformedAfterUnassignClient, Prod=lambda: sentinel.prod))
        with pytest.raises(RuntimeError, match="did not confirm deletion"):
            worker.api_delete_runtime({"runtime_name": "runtimes/rt"})

        # 3. Once `runtimes/rt` disappears from assignments on poll 2, api_delete_runtime confirms deletion!
        state["malformed"] = False
        state["unassigned"] = 0
        state["polls_after_unassign"] = 0
        state["drop_on_poll"] = 2
        monkeypatch.setattr(worker, "google_colab", SimpleNamespace(Client=LocalPersonalClient, Prod=lambda: sentinel.prod))
        assert worker.api_delete_runtime({"runtime_name": "runtimes/rt"}) == {"deleted": "runtimes/rt"}
        assert state["polls_after_unassign"] == 2
        assert "rt" not in state["endpoints"]
    finally:
        srv.shutdown()
        srv.server_close()


def test_partial_chunk_redirect_body_and_error_body_abort_before_deadline(
    auth_worker: ModuleType, keyring: Mock, monkeypatch: pytest.MonkeyPatch,
) -> None:
    import socket
    import threading
    import time

    _require_optional("requests")
    google_requests = _require_optional("google.auth.transport.requests")
    google_creds = _require_optional("google.oauth2.credentials")
    google_exc = _require_optional("google.auth.exceptions")

    seen_paths: list[str] = []
    stop_srv = threading.Event()
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", 0))
    srv.listen(16)
    srv.settimeout(0.2)
    port = srv.getsockname()[1]

    def handle_conn(conn: socket.socket) -> None:
        try:
            conn.settimeout(2.0)
            req = conn.recv(4096)
            first = req.split(b"\r\n", 1)[0].decode("latin-1")
            path = first.split(" ")[1] if len(first.split(" ")) >= 2 else "/"
            seen_paths.append(path)
            if path == "/fast-ok":
                conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}")
                return
            if path in ("/partial-chunk-list", "/partial-chunk-refresh"):
                conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n8\r\n")
                for b in b'{"a":1}\n':
                    time.sleep(0.35)
                    conn.sendall(bytes([b]))
                conn.sendall(b"\r\n0\r\n\r\n")
            elif path == "/slow-404":
                conn.sendall(b"HTTP/1.1 404 Not Found\r\nContent-Length: 8\r\n\r\n")
                for b in b"notfound":
                    time.sleep(0.35)
                    conn.sendall(bytes([b]))
            elif path == "/slow-302":
                conn.sendall(b"HTTP/1.1 302 Found\r\nLocation: /fast-ok\r\nContent-Length: 8\r\n\r\n")
                for b in b"redirect":
                    time.sleep(0.35)
                    conn.sendall(bytes([b]))
        except OSError:
            pass
        finally:
            conn.close()

    def serve() -> None:
        while not stop_srv.is_set():
            try:
                c, _ = srv.accept()
            except TimeoutError:
                continue
            except OSError:
                break
            threading.Thread(target=handle_conn, args=(c,), daemon=True).start()

    t_srv = threading.Thread(target=serve, daemon=True)
    t_srv.start()
    base = f"http://127.0.0.1:{port}"
    try:
        # (a) Single partial chunk in AuthorizedSession aborts before 2.0s deadline.
        def fake_client(_env: object, session: object) -> object:
            return SimpleNamespace(list_assignments=lambda: session.get(f"{base}/partial-chunk-list").json())  # type: ignore[attr-defined]

        monkeypatch.setattr(auth_worker, "google_colab", SimpleNamespace(Client=fake_client, Prod=lambda: sentinel.prod))
        monkeypatch.setattr(auth_worker, "Credentials", google_creds.Credentials, raising=False)
        monkeypatch.setattr(auth_worker, "AuthorizedSession", google_requests.AuthorizedSession, raising=False)
        monkeypatch.setattr(auth_worker, "resolve_access_token", Mock(return_value=("tok", {"source": auth_worker.COLAB_CLI_SOURCE})))

        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.0) * 1000)))
        t0 = time.monotonic()
        with pytest.raises(TimeoutError, match="deadline"):
            auth_worker.api_list_runtimes({})
        assert time.monotonic() - t0 < 2.0

        # (b) Single partial chunk in refresh transport aborts before 2.0s and never saves credentials.
        monkeypatch.undo()
        local_creds = google_creds.Credentials(
            token=None, refresh_token="rtok", token_uri=f"{base}/partial-chunk-refresh",
            client_id="cid", client_secret="csec",
        )
        creds_cls = SimpleNamespace(from_authorized_user_info=lambda _info: local_creds)
        monkeypatch.setattr(auth_worker, "google_colab", sentinel.installed_cli)
        monkeypatch.setattr(auth_worker, "keyring", keyring, raising=False)
        monkeypatch.setattr(auth_worker, "NoKeyringError", MissingKeyring, raising=False)
        monkeypatch.setattr(auth_worker, "Credentials", creds_cls, raising=False)
        monkeypatch.setattr(auth_worker, "GoogleRequest", google_requests.Request, raising=False)
        monkeypatch.setattr(auth_worker, "GoogleAuthError", google_exc.GoogleAuthError, raising=False)
        keyring.get_password.return_value = json.dumps({"client_id": "cid", "client_secret": "csec", "refresh_token": "rtok"})
        keyring.set_password.reset_mock()

        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.0) * 1000)))
        t0 = time.monotonic()
        with pytest.raises(TimeoutError, match="deadline"):
            auth_worker._resolve_colab_cli_token()
        assert time.monotonic() - t0 < 2.0
        keyring.set_password.assert_not_called()

        # (c) Slow HTTP 404 error body aborts before 2.0s on both _http_json and _http_bytes.
        monkeypatch.undo()
        for fn in (auth_worker._http_json, auth_worker._http_bytes):
            monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.0) * 1000)))
            t0 = time.monotonic()
            with pytest.raises(TimeoutError, match="deadline"):
                fn("GET", f"{base}/slow-404")
            assert time.monotonic() - t0 < 2.0

        # (d) Slow HTTP 302 redirect body aborts before 2.0s and never follows to /fast-ok.
        seen_paths.clear()
        for fn in (auth_worker._http_json, auth_worker._http_bytes):
            monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.0) * 1000)))
            t0 = time.monotonic()
            with pytest.raises(TimeoutError, match="deadline"):
                fn("GET", f"{base}/slow-302")
            assert time.monotonic() - t0 < 2.0
        assert "/fast-ok" not in seen_paths
    finally:
        stop_srv.set()
        srv.close()
        t_srv.join(timeout=2)


def test_personal_cli_delete_rejects_empty_200_body_malformed_endpoint_and_late_poll(
    worker: ModuleType, monkeypatch: pytest.MonkeyPatch,
) -> None:
    import http.server
    import socketserver
    import threading
    import time

    requests = _require_optional("requests")
    monkeypatch.setattr(worker, "DELETE_POLL_TIMEOUT", 0.4)

    mode = {"post_unassign": "empty", "delay_s": 0.0, "unassigned": 0}

    def _entry(ep: str) -> dict[str, object]:
        return {
            "accelerator": "NONE",
            "endpoint": ep,
            "variant": 0,
            "machineShape": 0,
            "runtimeProxyInfo": {
                "token": "fake-tok",
                "tokenExpiresInSeconds": 3600,
                "url": f"https://{ep.strip() or 'rt'}.invalid",
            },
        }

    class ColabTunnelHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: object) -> None:  # noqa: A002
            return

        def _send(self, code: int, body: bytes, ctype: str = "application/json") -> None:
            try:
                self.send_response(code)
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                if body:
                    self.wfile.write(body)
            except OSError:
                pass

        def do_GET(self) -> None:  # noqa: N802
            path = self.path.split("?", 1)[0]
            if path == "/tun/m/assignments":
                if mode["unassigned"] == 0:
                    self._send(200, b")]}'\n" + json.dumps({"assignments": [_entry("rt")]}).encode("utf-8"))
                    return
                if mode["delay_s"] > 0:
                    time.sleep(mode["delay_s"])
                kind = mode["post_unassign"]
                if kind == "empty":
                    self._send(200, b"")
                elif kind == "xssi_only":
                    self._send(200, b")]}'\n")
                elif kind == "missing_key":
                    self._send(200, b")]}'\n{}")
                elif kind == "malformed_ep":
                    self._send(200, b")]}'\n" + json.dumps({"assignments": [_entry("rt ")]}).encode("utf-8"))
                elif kind == "valid_empty":
                    self._send(200, b")]}'\n" + json.dumps({"assignments": []}).encode("utf-8"))
                return
            if path == "/tun/m/unassign/rt":
                self._send(200, b")]}'\n" + json.dumps({"token": "xsrf-tok"}).encode("utf-8"))
                return
            self._send(404, b"")

        def do_POST(self) -> None:  # noqa: N802
            length = int(self.headers.get("Content-Length") or "0")
            if length > 0:
                self.rfile.read(length)
            if self.path.split("?", 1)[0] == "/tun/m/unassign/rt":
                mode["unassigned"] += 1
                self._send(200, b"")
                return
            self._send(404, b"")

    class _Srv(socketserver.ThreadingMixIn, http.server.HTTPServer):
        daemon_threads = True

    srv = _Srv(("127.0.0.1", 0), ColabTunnelHandler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{srv.server_address[1]}"
    try:
        # Use real colab_cli.client.Client when installed; otherwise mirror its exact empty-body->[] behavior.
        if importlib.util.find_spec("colab_cli") is not None:
            from colab_cli import client as real_colab_cli

            def make_client(_env: object, session: object) -> object:
                env = SimpleNamespace(domain=base, api=base, public_api=base)
                return real_colab_cli.Client(env, session)
        else:
            class ExactColabCliClient:
                def __init__(self, _env: object, session: object) -> None:
                    self._session = session

                def _issue(self, path: str, method: str = "GET") -> object:
                    resp = self._session.request(method, f"{base}{path}")  # type: ignore[attr-defined]
                    assert resp.ok
                    txt = resp.text[5:] if resp.text.startswith(")]}'\n") else resp.text
                    if not txt:
                        return None
                    return json.loads(txt)

                def list_assignments(self) -> list[object]:
                    data = self._issue("/tun/m/assignments")
                    if not data:
                        return []
                    return [_assignment(a["endpoint"]) for a in data.get("assignments", [])]

                def unassign(self, endpoint: str) -> None:
                    self._issue(f"/tun/m/unassign/{endpoint}", "GET")
                    self._issue(f"/tun/m/unassign/{endpoint}", "POST")

            make_client = ExactColabCliClient

        monkeypatch.setattr(worker, "google_colab", SimpleNamespace(Client=make_client, Prod=lambda: sentinel.prod))
        monkeypatch.setattr(worker, "Credentials", Mock(return_value=sentinel.cred), raising=False)
        monkeypatch.setattr(worker, "AuthorizedSession", lambda _cred: requests.Session(), raising=False)

        # 1. Empty HTTP 200 body, XSSI-only body, missing assignments key, and malformed endpoint "rt " MUST ALL fail!
        for bad_kind in ("empty", "xssi_only", "missing_key", "malformed_ep"):
            mode.update({"post_unassign": bad_kind, "delay_s": 0.0, "unassigned": 0})
            with pytest.raises(RuntimeError, match="did not confirm deletion"):
                worker.api_delete_runtime({"runtime_name": "runtimes/rt"})
            assert mode["unassigned"] == 1

        # 2. Delayed assignment response (1.1s > 0.4s poll timeout) aborts within poll timeout instead of confirming late!
        mode.update({"post_unassign": "valid_empty", "delay_s": 1.1, "unassigned": 0})
        t0 = time.monotonic()
        with pytest.raises(RuntimeError, match="did not confirm deletion"):
            worker.api_delete_runtime({"runtime_name": "runtimes/rt"})
        elapsed = time.monotonic() - t0
        assert elapsed < 0.9, f"Deletion poll exceeded 0.4s limit: {elapsed:.2f}s"

        # 3. Late response from a client that ignores HTTP timeout is still rejected by post-response expiration check.
        late_calls = {"n": 0}
        class LateMockClient:
            def __init__(self, _env: object, _sess: object) -> None:
                pass
            def list_assignments(self) -> list[object]:
                late_calls["n"] += 1
                if late_calls["n"] == 1:
                    return [_assignment("rt")]
                time.sleep(0.55)
                return []
            def unassign(self, _ep: str) -> None:
                pass

        monkeypatch.setattr(worker, "google_colab", SimpleNamespace(Client=LateMockClient, Prod=lambda: sentinel.prod))
        monkeypatch.setattr(worker, "AuthorizedSession", Mock(return_value=sentinel.session), raising=False)
        with pytest.raises(RuntimeError, match="did not confirm deletion"):
            worker.api_delete_runtime({"runtime_name": "runtimes/rt"})

        # 4. Valid empty assignments JSON confirms deletion cleanly.
        monkeypatch.setattr(worker, "google_colab", SimpleNamespace(Client=make_client, Prod=lambda: sentinel.prod))
        monkeypatch.setattr(worker, "AuthorizedSession", lambda _cred: requests.Session(), raising=False)
        mode.update({"post_unassign": "valid_empty", "delay_s": 0.0, "unassigned": 0})
        assert worker.api_delete_runtime({"runtime_name": "runtimes/rt"}) == {"deleted": "runtimes/rt"}
    finally:
        srv.shutdown()
        srv.server_close()


def test_slow_chunk_size_trailer_and_gzip_header_abort_before_deadline_all_transports(
    auth_worker: ModuleType, keyring: Mock, monkeypatch: pytest.MonkeyPatch,
) -> None:
    import gzip
    import socket
    import threading
    import time

    _require_optional("requests")
    google_requests = _require_optional("google.auth.transport.requests")
    google_creds = _require_optional("google.oauth2.credentials")
    google_exc = _require_optional("google.auth.exceptions")

    gz_body = gzip.compress(b'{"assignments":[],"access_token":"late"}')
    seen_paths: list[str] = []
    client_ports: list[int] = []
    stop_srv = threading.Event()
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", 0))
    srv.listen(32)
    srv.settimeout(0.2)
    port = srv.getsockname()[1]

    def drip(conn: socket.socket, data: bytes) -> None:
        for b in data:
            time.sleep(0.23)
            conn.sendall(bytes([b]))

    def handle_conn(conn: socket.socket, peer_port: int) -> None:
        try:
            conn.settimeout(3.0)
            req = conn.recv(4096)
            if not req:
                return
            first = req.split(b"\r\n", 1)[0].decode("latin-1")
            path = first.split(" ")[1] if len(first.split(" ")) >= 2 else "/"
            seen_paths.append(path)
            if path == "/fast-ok":
                client_ports.append(peer_port)
                conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 18\r\n\r\n{\"assignments\":[]}")
                return
            if path == "/trunc-zero-sess":
                conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0")
                return
            status_line = b"HTTP/1.1 200 OK\r\n"
            extra_hdr = b""
            if path.startswith("/302-"):
                status_line = b"HTTP/1.1 302 Found\r\n"
                extra_hdr = b"Location: /fast-ok\r\n"
            elif path.startswith("/404-"):
                status_line = b"HTTP/1.1 404 Not Found\r\n"
            kind = path.rsplit("-", 1)[-1]
            if path.startswith("/sess-"):
                client_ports.append(peer_port)
            if kind == "chunksize":
                conn.sendall(status_line + extra_hdr + b"Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n")
                drip(conn, b"00000002\r\n")
                conn.sendall(b"{}\r\n0\r\n\r\n")
            elif kind == "trailer":
                conn.sendall(status_line + extra_hdr + b"Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n")
                drip(conn, b"X-Tr:1234\r\n\r\n")
            elif kind == "gzip":
                conn.sendall(
                    status_line + extra_hdr
                    + b"Content-Type: application/json\r\nContent-Encoding: gzip\r\nContent-Length: "
                    + str(len(gz_body)).encode() + b"\r\n\r\n"
                )
                drip(conn, gz_body[:10])
                conn.sendall(gz_body[10:])
        except OSError:
            pass
        finally:
            conn.close()

    def serve() -> None:
        while not stop_srv.is_set():
            try:
                c, addr = srv.accept()
            except TimeoutError:
                continue
            except OSError:
                break
            threading.Thread(target=handle_conn, args=(c, addr[1]), daemon=True).start()

    t_srv = threading.Thread(target=serve, daemon=True)
    t_srv.start()
    base = f"http://127.0.0.1:{port}"
    kinds = ("chunksize", "trailer", "gzip")
    try:
        # 1. AuthorizedSession: slow chunk-size line, slow trailer, and slow gzip header all abort <= 2.0s;
        #    and aborted pooled connections are closed so a subsequent request uses a fresh socket!
        shared_sess = auth_worker._wrap_deadline_session(
            google_requests.AuthorizedSession(google_creds.Credentials(token="tok")),
        )
        for kind in kinds:
            client_ports.clear()
            monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.0) * 1000)))
            t0 = time.monotonic()
            with pytest.raises(TimeoutError, match="deadline"):
                shared_sess.get(f"{base}/sess-{kind}")
            elapsed = time.monotonic() - t0
            assert elapsed <= 2.0, f"AuthorizedSession {kind} overran 2.0s: {elapsed:.2f}s"
            # Verify pooled connection was closed and NOT reused for the next request.
            monkeypatch.delenv("TB_DEADLINE_EPOCH_MS", raising=False)
            ok = shared_sess.get(f"{base}/fast-ok")
            assert ok.status_code == 200 and ok.json() == {"assignments": []}
            assert len(client_ports) == 2 and client_ports[0] != client_ports[1]

        # Also verify AuthorizedSession rejects truncated `2\r\n{}\r\n0` chunked framing without deadline.
        monkeypatch.delenv("TB_DEADLINE_EPOCH_MS", raising=False)
        with pytest.raises(Exception):
            shared_sess.get(f"{base}/trunc-zero-sess")

        # 2. Credential refresh transport (_resolve_colab_cli_token + _DeadlineTransport): all 3 abort <= 2.0s, no save!
        for kind in kinds:
            local_creds = google_creds.Credentials(
                token=None, refresh_token="rtok", token_uri=f"{base}/refresh-{kind}",
                client_id="cid", client_secret="csec",
            )
            creds_cls = SimpleNamespace(from_authorized_user_info=lambda _info, c=local_creds: c)
            monkeypatch.setattr(auth_worker, "google_colab", sentinel.installed_cli)
            monkeypatch.setattr(auth_worker, "keyring", keyring, raising=False)
            monkeypatch.setattr(auth_worker, "NoKeyringError", MissingKeyring, raising=False)
            monkeypatch.setattr(auth_worker, "Credentials", creds_cls, raising=False)
            monkeypatch.setattr(auth_worker, "GoogleRequest", google_requests.Request, raising=False)
            monkeypatch.setattr(auth_worker, "GoogleAuthError", google_exc.GoogleAuthError, raising=False)
            keyring.get_password.return_value = json.dumps({"client_id": "cid", "client_secret": "csec", "refresh_token": "rtok"})
            keyring.set_password.reset_mock()

            monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.0) * 1000)))
            t0 = time.monotonic()
            with pytest.raises(TimeoutError, match="deadline"):
                auth_worker._resolve_colab_cli_token()
            elapsed = time.monotonic() - t0
            assert elapsed <= 2.0, f"Refresh transport {kind} overran 2.0s: {elapsed:.2f}s"
            keyring.set_password.assert_not_called()

        # 3. HTTP 302 redirect (both urllib _http_json AND AuthorizedSession): all 3 abort <= 2.0s and never follow!
        monkeypatch.undo()
        seen_paths.clear()
        for kind in kinds:
            monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.0) * 1000)))
            t0 = time.monotonic()
            with pytest.raises(TimeoutError, match="deadline"):
                auth_worker._http_json("GET", f"{base}/302-{kind}")
            assert time.monotonic() - t0 <= 2.0, f"urllib 302 {kind} overran 2.0s"

            monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.0) * 1000)))
            t0 = time.monotonic()
            with pytest.raises(TimeoutError, match="deadline"):
                shared_sess.get(f"{base}/302-{kind}")
            assert time.monotonic() - t0 <= 2.0, f"AuthorizedSession 302 {kind} overran 2.0s"
        assert "/fast-ok" not in seen_paths

        # 4. HTTP 404 error body (both urllib _http_json AND AuthorizedSession): all 3 abort <= 2.0s!
        for kind in kinds:
            monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.0) * 1000)))
            t0 = time.monotonic()
            with pytest.raises(TimeoutError, match="deadline"):
                auth_worker._http_json("GET", f"{base}/404-{kind}")
            assert time.monotonic() - t0 <= 2.0, f"urllib 404 {kind} overran 2.0s"

            monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.0) * 1000)))
            t0 = time.monotonic()
            with pytest.raises(TimeoutError, match="deadline"):
                shared_sess.get(f"{base}/404-{kind}")
            assert time.monotonic() - t0 <= 2.0, f"AuthorizedSession 404 {kind} overran 2.0s"
    finally:
        stop_srv.set()
        srv.close()
        t_srv.join(timeout=2)


def test_colab_cli_refresh_clock_rollback_blocks_late_keyring_save(
    auth_worker: ModuleType, keyring: Mock, monkeypatch: pytest.MonkeyPatch,
) -> None:
    clock = {"mono": 800.0, "wall": 1_700_000_000.0}
    monkeypatch.setattr(auth_worker.time, "monotonic", lambda: clock["mono"])
    monkeypatch.setattr(auth_worker.time, "time", lambda: clock["wall"])

    class FakeExpiredCreds:
        valid = False
        token = "stale"
        scopes: list[str] = []
        account = "user@example.com"

        def refresh(self, _transport: object) -> None:
            clock["mono"] += 1.5
            clock["wall"] -= 2.0
            self.token = "late-refreshed-tok"
            self.valid = True

        def to_json(self) -> str:
            return json.dumps({"token": self.token})

    monkeypatch.setattr(auth_worker, "google_colab", sentinel.installed_cli)
    monkeypatch.setattr(auth_worker, "keyring", keyring, raising=False)
    monkeypatch.setattr(auth_worker, "NoKeyringError", MissingKeyring, raising=False)
    monkeypatch.setattr(auth_worker, "Credentials", SimpleNamespace(from_authorized_user_info=lambda _info: FakeExpiredCreds()), raising=False)
    monkeypatch.setattr(auth_worker, "GoogleRequest", Mock(return_value=SimpleNamespace()), raising=False)
    monkeypatch.setattr(auth_worker, "GoogleAuthError", RuntimeError, raising=False)
    keyring.get_password.return_value = json.dumps({"refresh_token": "rtok", "client_id": "cid"})
    keyring.set_password.reset_mock()

    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((clock["wall"] + 2.0) * 1000)))
    with pytest.raises(TimeoutError, match="deadline"):
        auth_worker._resolve_colab_cli_token()
    keyring.set_password.assert_not_called()


def test_slow_response_headers_abort_within_deadline_all_transports_and_zero_stray_timers(
    auth_worker: ModuleType, keyring: Mock, monkeypatch: pytest.MonkeyPatch,
) -> None:
    import socket
    import threading
    import time

    _require_optional("requests")
    google_requests = _require_optional("google.auth.transport.requests")
    google_creds = _require_optional("google.oauth2.credentials")
    google_exc = _require_optional("google.auth.exceptions")

    created_timers: list[threading.Timer] = []
    orig_timer_cls = threading.Timer

    def _track_timer(interval: float, fn: object, *args: object, **kwargs: object) -> threading.Timer:
        t = orig_timer_cls(interval, fn, *args, **kwargs)  # type: ignore[arg-type]
        created_timers.append(t)
        return t

    monkeypatch.undo()
    monkeypatch.setattr(auth_worker.threading, "Timer", _track_timer)

    def assert_zero_stray_timers() -> None:
        live = [t for t in created_timers if t.is_alive()]
        assert live == [], f"Stray deadline timers left alive: {live}"
        all_live = [t for t in threading.enumerate() if isinstance(t, orig_timer_cls) and t.is_alive()]
        assert all_live == [], f"Global stray Timer threads left alive: {all_live}"
        created_timers.clear()

    client_ports: list[int] = []
    stop_srv = threading.Event()
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", 0))
    srv.listen(32)
    srv.settimeout(0.2)
    port = srv.getsockname()[1]

    slow_hdr_bytes = b"X-Slow-Hdr: 0123456789\r\n\r\n"

    def handle_conn(conn: socket.socket, peer_port: int) -> None:
        try:
            conn.settimeout(5.0)
            while True:
                req = conn.recv(4096)
                if not req:
                    return
                first = req.split(b"\r\n", 1)[0].decode("latin-1")
                path = first.split(" ")[1] if len(first.split(" ")) >= 2 else "/"
                if path == "/fast-ok":
                    client_ports.append(peer_port)
                    conn.sendall(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n"
                        b"Content-Length: 18\r\nConnection: keep-alive\r\n\r\n{\"assignments\":[]}"
                    )
                    continue
                if path == "/302-to-slow":
                    conn.sendall(b"HTTP/1.1 302 Found\r\nLocation: /slow-hdr\r\nContent-Length: 0\r\n\r\n")
                    return
                if path.startswith("/sess-"):
                    client_ports.append(peer_port)
                # Send status line then drip 1 response-header byte every 235ms (>2.4s total!).
                conn.sendall(b"HTTP/1.1 200 OK\r\n")
                for b in slow_hdr_bytes:
                    time.sleep(0.235)
                    conn.sendall(bytes([b]))
                conn.sendall(b'{"access_token":"late"}')
                return
        except OSError:
            pass
        finally:
            conn.close()

    def serve() -> None:
        while not stop_srv.is_set():
            try:
                c, addr = srv.accept()
            except TimeoutError:
                continue
            except OSError:
                break
            threading.Thread(target=handle_conn, args=(c, addr[1]), daemon=True).start()

    t_srv = threading.Thread(target=serve, daemon=True)
    t_srv.start()
    base = f"http://127.0.0.1:{port}"
    try:
        # 1. urllib (_http_json, _http_bytes, and 302 -> slow headers) abort <= 1.5s with TimeoutError & 0 stray timers!
        for path, fn in (
            ("/slow-hdr", lambda u: auth_worker._http_json("GET", u)),
            ("/slow-hdr", lambda u: auth_worker._http_bytes("GET", u)),
            ("/302-to-slow", lambda u: auth_worker._http_json("GET", u)),
        ):
            monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 1.5) * 1000)))
            t0 = time.monotonic()
            with pytest.raises(TimeoutError, match="deadline"):
                fn(f"{base}{path}")
            elapsed = time.monotonic() - t0
            assert elapsed <= 1.5, f"urllib slow headers on {path} overran 1.5s: {elapsed:.3f}s"
            assert_zero_stray_timers()

        # Also test direct _with_deadline(now + 1.2) (no reserve subtraction -> tests exact 1.2s < 1.5s deadline!).
        monkeypatch.delenv("TB_DEADLINE_EPOCH_MS", raising=False)
        t0 = time.monotonic()
        with auth_worker._with_deadline(time.monotonic() + 1.2):
            with pytest.raises(TimeoutError, match="deadline"):
                auth_worker._http_json("GET", f"{base}/slow-hdr")
        assert time.monotonic() - t0 <= 1.5
        assert_zero_stray_timers()

        # 2. AuthorizedSession (both fresh AND reused pooled keep-alive connection!) aborts <= 1.5s,
        #    closes expired connection so it is NEVER returned to pool, and leaves 0 stray timers!
        shared_sess = auth_worker._wrap_deadline_session(
            google_requests.AuthorizedSession(google_creds.Credentials(token="tok")),
        )
        # Warm a keep-alive pooled connection first!
        client_ports.clear()
        ok0 = shared_sess.get(f"{base}/fast-ok")
        assert ok0.status_code == 200 and ok0.json() == {"assignments": []}
        assert len(client_ports) == 1
        warm_port = client_ports[0]

        # Reused pooled connection hits slow response headers under 1.5s deadline -> aborts & closes!
        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 1.5) * 1000)))
        t0 = time.monotonic()
        with pytest.raises(TimeoutError, match="deadline"):
            shared_sess.get(f"{base}/sess-slow-hdr")
        elapsed = time.monotonic() - t0
        assert elapsed <= 1.5, f"AuthorizedSession slow headers overran 1.5s: {elapsed:.3f}s"
        assert_zero_stray_timers()

        # Next request MUST open a fresh socket (expired connection NEVER returned to pool!).
        monkeypatch.delenv("TB_DEADLINE_EPOCH_MS", raising=False)
        ok1 = shared_sess.get(f"{base}/fast-ok")
        assert ok1.status_code == 200 and ok1.json() == {"assignments": []}
        assert client_ports[-1] != warm_port, f"Expired pooled socket {warm_port} was reused: {client_ports}"

        # 3. Credential refresh (_resolve_colab_cli_token + _DeadlineTransport AND _refresh_oauth_token)
        #    abort <= 1.5s with TimeoutError, never save credentials, and leave 0 stray timers!
        local_creds = google_creds.Credentials(
            token=None, refresh_token="rtok", token_uri=f"{base}/refresh-slow-hdr",
            client_id="cid", client_secret="csec",
        )
        creds_cls = SimpleNamespace(from_authorized_user_info=lambda _info, c=local_creds: c)
        monkeypatch.setattr(auth_worker, "google_colab", sentinel.installed_cli)
        monkeypatch.setattr(auth_worker, "keyring", keyring, raising=False)
        monkeypatch.setattr(auth_worker, "NoKeyringError", MissingKeyring, raising=False)
        monkeypatch.setattr(auth_worker, "Credentials", creds_cls, raising=False)
        monkeypatch.setattr(auth_worker, "GoogleRequest", google_requests.Request, raising=False)
        monkeypatch.setattr(auth_worker, "GoogleAuthError", google_exc.GoogleAuthError, raising=False)
        keyring.get_password.return_value = json.dumps({"client_id": "cid", "client_secret": "csec", "refresh_token": "rtok"})
        keyring.set_password.reset_mock()

        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 1.5) * 1000)))
        t0 = time.monotonic()
        with pytest.raises(TimeoutError, match="deadline"):
            auth_worker._resolve_colab_cli_token()
        elapsed = time.monotonic() - t0
        assert elapsed <= 1.5, f"Credential refresh slow headers overran 1.5s: {elapsed:.3f}s"
        keyring.set_password.assert_not_called()
        assert_zero_stray_timers()

        # Custom OAuth _refresh_oauth_token (urllib) also aborts <= 1.5s with 0 stray timers!
        monkeypatch.setenv("TURBOBOOK_OAUTH_TOKEN_URL", f"{base}/oauth-slow-hdr")
        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 1.5) * 1000)))
        t0 = time.monotonic()
        with pytest.raises(TimeoutError, match="deadline"):
            auth_worker._refresh_oauth_token("cid", "rtok", "csec")
        assert time.monotonic() - t0 <= 1.5
        assert_zero_stray_timers()
    finally:
        stop_srv.set()
        srv.close()
        t_srv.join(timeout=2)


def test_authorized_session_chunked_trailing_ows_rejects_incomplete_and_decodes_valid(
    auth_worker: ModuleType, monkeypatch: pytest.MonkeyPatch,
) -> None:
    import socket
    import threading
    import time

    _require_optional("requests")
    google_requests = _require_optional("google.auth.transport.requests")
    google_creds = _require_optional("google.oauth2.credentials")

    responses = {
        "/space-trunc": b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked \r\n\r\n2\r\n{}\r\n0",
        "/tab-trunc": b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\t\r\n\r\n2\r\n{}\r\n0",
        "/dup-te": b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked, chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n",
        "/space-ok": b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked \r\n\r\n2\r\n{}\r\n0\r\n\r\n",
        "/tab-ok": b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\t\r\n\r\n2\r\n{}\r\n0\r\n\r\n",
    }
    stop_srv = threading.Event()
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", 0))
    srv.listen(16)
    srv.settimeout(0.2)
    port = srv.getsockname()[1]

    def handle_conn(conn: socket.socket) -> None:
        try:
            conn.settimeout(2.0)
            req = conn.recv(4096)
            first = req.split(b"\r\n", 1)[0].decode("latin-1")
            path = first.split(" ")[1] if len(first.split(" ")) >= 2 else "/"
            conn.sendall(responses.get(path, b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"))
        except OSError:
            pass
        finally:
            conn.close()

    def serve() -> None:
        while not stop_srv.is_set():
            try:
                c, _ = srv.accept()
            except TimeoutError:
                continue
            except OSError:
                break
            threading.Thread(target=handle_conn, args=(c,), daemon=True).start()

    t_srv = threading.Thread(target=serve, daemon=True)
    t_srv.start()
    base = f"http://127.0.0.1:{port}"
    try:
        sess = auth_worker._wrap_deadline_session(
            google_requests.AuthorizedSession(google_creds.Credentials(token="tok")),
        )
        for with_deadline in (True, False):
            if with_deadline:
                monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 10.0) * 1000)))
            else:
                monkeypatch.delenv("TB_DEADLINE_EPOCH_MS", raising=False)
            for bad in ("/space-trunc", "/tab-trunc", "/dup-te"):
                with pytest.raises(Exception):
                    sess.get(f"{base}{bad}")
            for good in ("/space-ok", "/tab-ok"):
                r = sess.get(f"{base}{good}")
                assert r.status_code == 200 and r.content == b"{}" and r.json() == {}
    finally:
        stop_srv.set()
        srv.close()
        t_srv.join(timeout=2)


def test_https_proxy_slow_connect_headers_abort_within_deadline_all_transports(
    auth_worker: ModuleType, keyring: Mock, monkeypatch: pytest.MonkeyPatch,
) -> None:
    import socket
    import threading
    import time

    _require_optional("requests")
    google_requests = _require_optional("google.auth.transport.requests")
    google_creds = _require_optional("google.oauth2.credentials")
    google_exc = _require_optional("google.auth.exceptions")

    created_timers: list[threading.Timer] = []
    orig_timer_cls = threading.Timer

    def _track_timer(interval: float, fn: object, *args: object, **kwargs: object) -> threading.Timer:
        t = orig_timer_cls(interval, fn, *args, **kwargs)  # type: ignore[arg-type]
        created_timers.append(t)
        return t

    monkeypatch.undo()
    monkeypatch.setattr(auth_worker.threading, "Timer", _track_timer)

    def assert_zero_stray_timers() -> None:
        live = [t for t in created_timers if t.is_alive()]
        assert live == [], f"Stray deadline timers left alive: {live}"
        all_live = [t for t in threading.enumerate() if isinstance(t, orig_timer_cls) and t.is_alive()]
        assert all_live == [], f"Global stray Timer threads left alive: {all_live}"
        created_timers.clear()

    connect_hits: list[str] = []
    stop_srv = threading.Event()
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", 0))
    srv.listen(32)
    srv.settimeout(0.2)
    port = srv.getsockname()[1]

    # 20 bytes dripped at 1 byte / 100ms = 2.0s (> 1.2s deadline, reproduces 1.68-1.72s overrun!).
    slow_connect_hdrs = b"X-Proxy-Slow: 012345\r\n\r\n"

    def handle_proxy(conn: socket.socket) -> None:
        try:
            conn.settimeout(5.0)
            req = b""
            while b"\r\n\r\n" not in req:
                chunk = conn.recv(4096)
                if not chunk:
                    return
                req += chunk
            first = req.split(b"\r\n", 1)[0].decode("latin-1")
            connect_hits.append(first)
            conn.sendall(b"HTTP/1.1 200 Connection Established\r\n")
            for b in slow_connect_hdrs:
                if stop_srv.is_set():
                    return
                time.sleep(0.1)
                conn.sendall(bytes([b]))
        except OSError:
            pass
        finally:
            conn.close()

    def serve() -> None:
        while not stop_srv.is_set():
            try:
                c, _ = srv.accept()
            except TimeoutError:
                continue
            except OSError:
                break
            threading.Thread(target=handle_proxy, args=(c,), daemon=True).start()

    t_srv = threading.Thread(target=serve, daemon=True)
    t_srv.start()
    proxy_url = f"http://127.0.0.1:{port}"
    for key in ("NO_PROXY", "no_proxy", "ALL_PROXY", "all_proxy"):
        monkeypatch.delenv(key, raising=False)
    monkeypatch.setenv("HTTPS_PROXY", proxy_url)
    monkeypatch.setenv("https_proxy", proxy_url)
    monkeypatch.setenv("HTTP_PROXY", proxy_url)
    monkeypatch.setenv("http_proxy", proxy_url)

    try:
        # 1. AuthorizedSession (both fresh lazy proxy_manager_for AND pre-populated proxy_manager)
        #    MUST abort <= 1.2s with TimeoutError, leave no aborted conn in pool, and 0 stray timers!
        sess = auth_worker._wrap_deadline_session(
            google_requests.AuthorizedSession(google_creds.Credentials(token="tok")),
        )
        before = len(connect_hits)
        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 1.2) * 1000)))
        t0 = time.monotonic()
        with pytest.raises(TimeoutError, match="deadline"):
            sess.get("https://proxy-target.invalid/v1beta/runtimes")
        elapsed = time.monotonic() - t0
        assert elapsed <= 1.2, f"AuthorizedSession CONNECT headers overran 1.2s: {elapsed:.3f}s"
        assert len(connect_hits) > before and connect_hits[-1].startswith("CONNECT ")
        assert_zero_stray_timers()
        # Aborted connection must NOT be returned to any proxy pool!
        for ad in sess.adapters.values():
            for pm in (getattr(ad, "proxy_manager", None) or {}).values():
                with pm.pools.lock:
                    pools = list(pm.pools._container.values())
                for pool in pools:
                    if pool.pool is not None:
                        while not pool.pool.empty():
                            c = pool.pool.get_nowait()
                            assert c is None, f"Aborted proxy connection leaked back into pool: {c}"

        # Also verify direct _with_deadline(now + 0.8) (no 1.0s reserve subtraction!) aborts <= 1.2s!
        monkeypatch.delenv("TB_DEADLINE_EPOCH_MS", raising=False)
        before = len(connect_hits)
        t0 = time.monotonic()
        with auth_worker._with_deadline(time.monotonic() + 0.8):
            with pytest.raises(TimeoutError, match="deadline"):
                sess.get("https://proxy-target.invalid/v1beta/runtimes")
        elapsed = time.monotonic() - t0
        assert elapsed <= 1.2, f"AuthorizedSession _with_deadline CONNECT overran 1.2s: {elapsed:.3f}s"
        assert len(connect_hits) > before
        assert_zero_stray_timers()

        # 2. Credential refresh (_resolve_colab_cli_token + _DeadlineTransport(GoogleRequest()))
        #    MUST abort <= 1.2s with TimeoutError, never save credentials, and 0 stray timers!
        local_creds = google_creds.Credentials(
            token=None, refresh_token="rtok", token_uri="https://proxy-refresh.invalid/token",
            client_id="cid", client_secret="csec",
        )
        creds_cls = SimpleNamespace(from_authorized_user_info=lambda _info, c=local_creds: c)
        monkeypatch.setattr(auth_worker, "google_colab", sentinel.installed_cli)
        monkeypatch.setattr(auth_worker, "keyring", keyring, raising=False)
        monkeypatch.setattr(auth_worker, "NoKeyringError", MissingKeyring, raising=False)
        monkeypatch.setattr(auth_worker, "Credentials", creds_cls, raising=False)
        monkeypatch.setattr(auth_worker, "GoogleRequest", google_requests.Request, raising=False)
        monkeypatch.setattr(auth_worker, "GoogleAuthError", google_exc.GoogleAuthError, raising=False)
        keyring.get_password.return_value = json.dumps({"client_id": "cid", "client_secret": "csec", "refresh_token": "rtok"})
        keyring.set_password.reset_mock()

        before = len(connect_hits)
        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 1.2) * 1000)))
        t0 = time.monotonic()
        with pytest.raises(TimeoutError, match="deadline"):
            auth_worker._resolve_colab_cli_token()
        elapsed = time.monotonic() - t0
        assert elapsed <= 1.2, f"Credential refresh CONNECT headers overran 1.2s: {elapsed:.3f}s"
        assert len(connect_hits) > before and connect_hits[-1].startswith("CONNECT ")
        keyring.set_password.assert_not_called()
        assert_zero_stray_timers()

        # 3. urllib (_http_json, _http_bytes, _refresh_oauth_token) MUST abort <= 1.2s with
        #    TimeoutError and 0 stray timers!
        monkeypatch.setenv("TURBOBOOK_OAUTH_TOKEN_URL", "https://proxy-oauth.invalid/token")
        for label, fn in (
            ("_http_json", lambda: auth_worker._http_json("GET", "https://proxy-urllib.invalid/v1beta/runtimes")),
            ("_http_bytes", lambda: auth_worker._http_bytes("GET", "https://proxy-urllib.invalid/file")),
            ("_refresh_oauth_token", lambda: auth_worker._refresh_oauth_token("cid", "rtok", "csec")),
        ):
            before = len(connect_hits)
            monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 1.2) * 1000)))
            t0 = time.monotonic()
            with pytest.raises(TimeoutError, match="deadline"):
                fn()
            elapsed = time.monotonic() - t0
            assert elapsed <= 1.2, f"urllib {label} CONNECT headers overran 1.2s: {elapsed:.3f}s"
            assert len(connect_hits) > before and connect_hits[-1].startswith("CONNECT ")
            assert_zero_stray_timers()

        # Also check direct _with_deadline(now + 0.8) on urllib!
        monkeypatch.delenv("TB_DEADLINE_EPOCH_MS", raising=False)
        before = len(connect_hits)
        t0 = time.monotonic()
        with auth_worker._with_deadline(time.monotonic() + 0.8):
            with pytest.raises(TimeoutError, match="deadline"):
                auth_worker._http_json("GET", "https://proxy-urllib.invalid/v1beta/runtimes")
        assert time.monotonic() - t0 <= 1.2
        assert len(connect_hits) > before
        assert_zero_stray_timers()
    finally:
        stop_srv.set()
        srv.close()
        t_srv.join(timeout=2)
