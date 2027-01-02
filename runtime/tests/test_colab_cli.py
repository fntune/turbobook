"""Offline tests for the personal Colab CLI runtime adapter and HTTP deadline transports."""

from datetime import datetime, timezone
from enum import Enum
import gzip
import http.server
import importlib
import importlib.util
import json
import os
from pathlib import Path
import socket
import time
from types import ModuleType, SimpleNamespace
from typing import Any
from unittest.mock import ANY, Mock, sentinel

import pytest

from runtime.tests.conftest import (
    TimerTracker,
    install_fake_clock,
    run_http_server,
    run_raw_tcp_server,
)


def _require_optional(name: str) -> ModuleType:
    if os.environ.get("CI"):
        return importlib.import_module(name)
    return pytest.importorskip(name)


def _require_google_http() -> tuple[ModuleType, ModuleType, ModuleType, ModuleType]:
    return (
        _require_optional("requests"),
        _require_optional("google.auth.transport.requests"),
        _require_optional("google.oauth2.credentials"),
        _require_optional("google.auth.exceptions"),
    )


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
    kr = Mock(spec=["get_password", "set_password"])
    monkeypatch.setattr(auth_worker, "google_colab", sentinel.installed_cli)
    monkeypatch.setattr(auth_worker, "keyring", kr, raising=False)
    monkeypatch.setattr(auth_worker, "NoKeyringError", MissingKeyring, raising=False)
    return kr


@pytest.fixture
def cli(worker: ModuleType, monkeypatch: pytest.MonkeyPatch) -> Mock:
    active = [_assignment("session-extra"), _assignment("session")]
    client = Mock(spec=["list_assignments", "assign", "unassign"])
    client.list_assignments.side_effect = lambda: list(active)
    client.unassign.side_effect = lambda ep: (
        active[:]
        if not any(a.endpoint == ep for a in active)
        else active.__setitem__(slice(None), [a for a in active if a.endpoint != ep])
    )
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


def _wire_google_refresh(
    auth_worker: ModuleType,
    keyring: Mock,
    monkeypatch: pytest.MonkeyPatch,
    token_uri: str,
    google_requests: ModuleType,
    google_creds: ModuleType,
    google_exc: ModuleType,
) -> None:
    local_creds = google_creds.Credentials(
        token=None, refresh_token="rtok", token_uri=token_uri, client_id="cid", client_secret="csec",
    )
    monkeypatch.setattr(auth_worker, "google_colab", sentinel.installed_cli)
    monkeypatch.setattr(auth_worker, "keyring", keyring, raising=False)
    monkeypatch.setattr(auth_worker, "NoKeyringError", MissingKeyring, raising=False)
    monkeypatch.setattr(auth_worker, "Credentials", SimpleNamespace(from_authorized_user_info=lambda _info, c=local_creds: c), raising=False)
    monkeypatch.setattr(auth_worker, "GoogleRequest", google_requests.Request, raising=False)
    monkeypatch.setattr(auth_worker, "GoogleAuthError", google_exc.GoogleAuthError, raising=False)
    keyring.get_password.return_value = json.dumps({"client_id": "cid", "client_secret": "csec", "refresh_token": "rtok"})
    keyring.set_password.reset_mock()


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
    assert [r["name"] for r in listed] == ["runtimes/session-extra", "runtimes/session"]
    assert "fake-proxy-token" not in json.dumps(listed)

    selected = worker.api_get_runtime({"runtime_name": "/runtimes/session"})["runtime"]
    assert selected == listed[1]
    assert selected["runtimeSpec"] == {"variant": "VARIANT_CPU", "accelerator": "NONE", "shape": "SHAPE_STANDARD"}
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
    assert created["name"] == "runtimes/t4" and created["runtimeSpec"] == spec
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
    params: dict[str, Any] = {}
    if override_base:
        base = "https://colab-api.invalid"
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", f"{base}/")
    else:
        params = {"token": "fake-access-token"}
        worker.resolve_access_token.return_value = "fake-access-token", {"source": "explicit"}
    worker._http_json.side_effect = None
    worker._http_json.return_value = {"runtimes": [{"name": "runtimes/rest"}]}

    runtimes = worker.api_list_runtimes(params)["runtimes"]
    assert [r["name"] for r in runtimes] == ["runtimes/rest"]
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
    adc_file.write_text(json.dumps({"type": "authorized_user", "client_id": "fake-client", "refresh_token": "fake-refresh"}), encoding="utf-8")
    monkeypatch.setenv("GOOGLE_APPLICATION_CREDENTIALS", str(adc_file))
    auth_worker._refresh_oauth_token.side_effect = None
    auth_worker._refresh_oauth_token.return_value = {"access_token": "fake-adc-token", "expiry": 2_000_000_000}

    token, details = auth_worker.resolve_access_token()
    assert token == "fake-adc-token" and details["source"] == "gcloud ADC"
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
    credentials = Mock()
    credentials.from_authorized_user_info.return_value = SimpleNamespace(
        valid=False, refresh=Mock(side_effect=FailedGoogleRefresh("fake-private-refresh-detail")),
    )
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


def test_colab_cli_keyring_refresh_writes_iso_expiry_and_normalizes_numeric_expiry(
    auth_worker: ModuleType, keyring: Mock, monkeypatch: pytest.MonkeyPatch,
) -> None:
    _, _, google_creds, _ = _require_google_http()
    future_ts = time.time() + 3600

    # 1. Fallback refresh (when google-colab-cli is not installed) must persist ISO-8601 UTC
    #    expiry and no stray access_token so google.oauth2.credentials parses it cleanly later.
    saved: list[tuple[str, str, str]] = []
    monkeypatch.setattr(auth_worker, "google_colab", None)
    cli_cred_json = json.dumps({
        "token": "expired-token",
        "refresh_token": "fake-refresh",
        "token_uri": "https://oauth2.googleapis.com/token",
        "client_id": "fake-client",
        "client_secret": "fake-secret",
        "expiry": "2020-01-01T00:00:00Z",
    })
    auth_worker._read_keyring_secret.side_effect = (
        lambda svc, usr: cli_cred_json if (svc, usr) == auth_worker._KEYRING_CLI else None
    )
    auth_worker._refresh_oauth_token.side_effect = None
    auth_worker._refresh_oauth_token.return_value = {"access_token": "refreshed-tok", "expiry": future_ts}
    monkeypatch.setattr(auth_worker, "_write_keyring_secret", lambda svc, usr, val: saved.append((svc, usr, val)))

    token, meta = auth_worker.resolve_access_token()
    assert token == "refreshed-tok" and meta["source"] == auth_worker.COLAB_CLI_SOURCE
    assert len(saved) == 1
    written = json.loads(saved[0][2])
    assert "access_token" not in written
    assert isinstance(written["expiry"], str) and written["expiry"].endswith("Z")
    parsed = google_creds.Credentials.from_authorized_user_info(written)
    assert parsed.token == "refreshed-tok" and parsed.valid

    # 2. Existing keyring entries containing a legacy float expiry are normalized and repaired
    #    back to ISO-8601 when google-colab-cli is available, instead of crashing with AttributeError.
    monkeypatch.setattr(auth_worker, "google_colab", SimpleNamespace(Client=Mock(), Prod=Mock()))
    monkeypatch.setattr(auth_worker, "Credentials", google_creds.Credentials, raising=False)
    monkeypatch.setattr(auth_worker, "NoKeyringError", MissingKeyring, raising=False)
    keyring.get_password.return_value = json.dumps({
        "token": "live-tok",
        "access_token": "live-tok",
        "refresh_token": "fake-refresh",
        "token_uri": "https://oauth2.googleapis.com/token",
        "client_id": "fake-client",
        "client_secret": "fake-secret",
        "expiry": future_ts,
    })
    token2, meta2 = auth_worker.resolve_access_token()
    assert token2 == "live-tok" and meta2["source"] == auth_worker.COLAB_CLI_SOURCE
    keyring.set_password.assert_called_once()
    repaired = json.loads(keyring.set_password.call_args.args[2])
    assert isinstance(repaired["expiry"], str) and repaired["expiry"].endswith("Z")

    # 3. Non-finite/out-of-range numeric expiry produces an actionable invalid-credential error.
    keyring.set_password.reset_mock()
    keyring.get_password.return_value = json.dumps({"token": "bad", "expiry": 1e30})
    with pytest.raises(RuntimeError, match="saved Colab CLI credential is invalid"):
        auth_worker.resolve_access_token()
    keyring.set_password.assert_not_called()


def test_invalid_configured_adc_does_not_switch_to_default_file(
    auth_worker: ModuleType, monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    (tmp_path / "application_default_credentials.json").write_text(
        json.dumps({"type": "authorized_user", "token": "fake-default-token"}), encoding="utf-8",
    )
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

    seen_timeouts: list[float] = []
    credentials.from_authorized_user_info.return_value = SimpleNamespace(
        valid=False,
        refresh=lambda transport: transport("https://oauth2.googleapis.com/token", method="POST"),
        token="refreshed-tok", scopes=[], account="u@example.com", to_json=lambda: '{"token":"refreshed-tok"}',
    )
    monkeypatch.setattr(
        auth_worker, "GoogleRequest",
        Mock(return_value=lambda *_a, **kw: seen_timeouts.append(float(kw["timeout"]))),
        raising=False,
    )
    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 5.0) * 1000)))
    assert auth_worker.resolve_access_token()[0] == "refreshed-tok"
    assert len(seen_timeouts) == 1 and 0.5 < seen_timeouts[0] <= 4.5

    seen_calls: list[dict[str, object]] = []

    class FakeSession:
        def request(self, method: str, url: str, **kw: object) -> str:
            seen_calls.append({"method": method, "url": url, "timeout": kw.get("timeout")})
            return "resp"

        def get(self, url: str, **kw: object) -> str:
            return self.request("GET", url, **kw)

    session_obj = FakeSession()
    list_mock = Mock(side_effect=lambda: session_obj.get("https://colab.invalid/assignments"))
    monkeypatch.setattr(auth_worker, "google_colab", SimpleNamespace(Client=Mock(return_value=SimpleNamespace(list_assignments=list_mock)), Prod=Mock(return_value=sentinel.production)))
    monkeypatch.setattr(auth_worker, "Credentials", Mock(return_value=sentinel.credential), raising=False)
    monkeypatch.setattr(auth_worker, "AuthorizedSession", Mock(return_value=session_obj), raising=False)
    monkeypatch.setattr(auth_worker, "resolve_access_token", Mock(return_value=("tok", {"source": auth_worker.COLAB_CLI_SOURCE})))

    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", "1")
    with pytest.raises(TimeoutError, match="deadline"):
        auth_worker.api_list_runtimes({})
    list_mock.assert_not_called()

    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 5.0) * 1000)))
    auth_worker._runtime_access({})
    session_obj.get("https://colab.invalid/assignments")
    session_obj.get("https://colab.invalid/assignments", timeout=(10.0, 20.0))
    session_obj.get("https://colab.invalid/assignments", timeout=(10.0, None))
    assert isinstance(seen_calls[0]["timeout"], float) and 0.5 < seen_calls[0]["timeout"] <= 4.5
    for call in seen_calls[1:]:
        to = call["timeout"]
        assert isinstance(to, tuple) and 0.5 < to[0] <= 4.5 and 0.5 < to[1] <= 4.5

    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", "1")
    with pytest.raises(TimeoutError, match="deadline"):
        session_obj.get("https://colab.invalid/assignments")


def test_personal_cli_redirects_respect_tb_deadline_epoch_ms_mock_session(
    auth_worker: ModuleType, monkeypatch: pytest.MonkeyPatch,
) -> None:
    hops_sent: list[tuple[str, float]] = []

    class FakeRedirectSession:
        def request(self, method: str, url: str, **kwargs: object) -> str:
            return self.send((method, url), **kwargs)

        def send(self, req: tuple[str, str], **kwargs: object) -> str:
            timeout = float(kwargs["timeout"])  # type: ignore[arg-type]
            hops_sent.append((req[1], timeout))
            if 0.92 > timeout:
                time.sleep(timeout)
                raise TimeoutError("hop timed out")
            time.sleep(0.92)
            hop_idx = int(req[1].rsplit("/hop", 1)[1])
            if hop_idx < 3:
                return self.send((req[0], f"https://example.invalid/hop{hop_idx + 1}"), timeout=kwargs["timeout"])
            return "final-ok"

    for use_transport in (False, True):
        hops_sent.clear()
        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.5) * 1000)))
        t0 = time.monotonic()
        if not use_transport:
            sess = auth_worker._wrap_deadline_session(FakeRedirectSession())
            with pytest.raises(TimeoutError):
                sess.request("GET", "https://example.invalid/hop0")
            assert len(hops_sent) == 2 and hops_sent[1][1] < hops_sent[0][1]
        else:
            inner_sess = FakeRedirectSession()
            inner_call: Any = lambda url, **kw: inner_sess.request("POST", url, **kw)
            inner_call.session = inner_sess
            transport = auth_worker._DeadlineTransport(inner_call)
            with pytest.raises(TimeoutError):
                transport("https://example.invalid/hop0")
        assert time.monotonic() - t0 < 2.5
        assert all(url != "https://example.invalid/hop3" for url, _ in hops_sent)


def test_personal_cli_real_http_307_redirects_abort_before_tb_deadline_epoch_ms(
    auth_worker: ModuleType, keyring: Mock, monkeypatch: pytest.MonkeyPatch,
) -> None:
    _, google_requests, google_creds, google_exc = _require_google_http()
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
                try:
                    self.send_response(307)
                    self.send_header("Location", f"/hop{int(self.path[-1]) + 1}")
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

    with run_http_server(Slow307Handler) as base:
        monkeypatch.setattr(auth_worker, "google_colab", SimpleNamespace(Client=lambda _e, s: SimpleNamespace(list_assignments=lambda: s.get(f"{base}/hop0")), Prod=lambda: sentinel.prod))
        monkeypatch.setattr(auth_worker, "Credentials", google_creds.Credentials, raising=False)
        monkeypatch.setattr(auth_worker, "AuthorizedSession", google_requests.AuthorizedSession, raising=False)
        monkeypatch.setattr(auth_worker, "resolve_access_token", Mock(return_value=("tok", {"source": auth_worker.COLAB_CLI_SOURCE})))

        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.5) * 1000)))
        t0 = time.monotonic()
        with pytest.raises(TimeoutError, match="deadline"):
            auth_worker.api_list_runtimes({})
        assert time.monotonic() - t0 < 2.5 and "/hop3" not in seen_paths

        monkeypatch.undo()
        seen_paths.clear()
        _wire_google_refresh(auth_worker, keyring, monkeypatch, f"{base}/hop0", google_requests, google_creds, google_exc)
        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.5) * 1000)))
        t0 = time.monotonic()
        with pytest.raises(TimeoutError, match="deadline"):
            auth_worker._resolve_colab_cli_token()
        assert time.monotonic() - t0 < 2.5 and "/hop0" in seen_paths and "/hop3" not in seen_paths


def test_personal_cli_delete_verification_and_edge_cases(
    worker: ModuleType, monkeypatch: pytest.MonkeyPatch,
) -> None:
    requests = _require_optional("requests")
    monkeypatch.setattr(worker, "DELETE_POLL_TIMEOUT", 0.4)

    # 1. Generic client returning 202 empty body: active fails, malformed fails, vanish on poll 2 succeeds.
    state: dict[str, Any] = {"endpoints": ["rt", "other"], "drop_on_poll": None, "polls": 0, "unassigned": 0, "malformed": False}

    class GenericDeleteHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: object) -> None:  # noqa: A002
            return

        def do_GET(self) -> None:  # noqa: N802
            if self.path == "/assignments":
                if state["unassigned"] > 0:
                    state["polls"] += 1
                    if state["drop_on_poll"] is not None and state["polls"] >= state["drop_on_poll"]:
                        state["endpoints"] = [e for e in state["endpoints"] if e != "rt"]
                body = b'{"bad": true}' if state["malformed"] else json.dumps([{"endpoint": ep} for ep in state["endpoints"]]).encode()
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

    with run_http_server(GenericDeleteHandler) as base:
        class LocalClient:
            def __init__(self, _env: object, session: object) -> None:
                self._session = session

            def list_assignments(self) -> object:
                data = self._session.get(f"{base}/assignments").json()  # type: ignore[attr-defined]
                return [_assignment(item["endpoint"]) for item in data] if isinstance(data, list) else data

            def unassign(self, endpoint: str) -> None:
                resp = self._session.post(f"{base}/unassign/{endpoint}")  # type: ignore[attr-defined]
                assert resp.status_code == 202 and resp.content == b""

        monkeypatch.setattr(worker, "google_colab", SimpleNamespace(Client=LocalClient, Prod=lambda: sentinel.prod))
        monkeypatch.setattr(worker, "Credentials", Mock(return_value=sentinel.cred), raising=False)
        monkeypatch.setattr(worker, "AuthorizedSession", lambda _cred: requests.Session(), raising=False)

        with pytest.raises(RuntimeError, match="did not confirm deletion"):
            worker.api_delete_runtime({"runtime_name": "runtimes/rt"})
        assert state["unassigned"] == 1 and state["polls"] >= 1 and "rt" in state["endpoints"]

        state.update({"unassigned": 0, "polls": 0})

        class MalformedClient(LocalClient):
            def unassign(self, endpoint: str) -> None:
                super().unassign(endpoint)
                state["malformed"] = True

        monkeypatch.setattr(worker, "google_colab", SimpleNamespace(Client=MalformedClient, Prod=lambda: sentinel.prod))
        with pytest.raises(RuntimeError, match="did not confirm deletion"):
            worker.api_delete_runtime({"runtime_name": "runtimes/rt"})

        state.update({"malformed": False, "unassigned": 0, "polls": 0, "drop_on_poll": 2})
        monkeypatch.setattr(worker, "DELETE_POLL_TIMEOUT", 1.5)
        monkeypatch.setattr(worker, "google_colab", SimpleNamespace(Client=LocalClient, Prod=lambda: sentinel.prod))
        assert worker.api_delete_runtime({"runtime_name": "runtimes/rt"}) == {"deleted": "runtimes/rt"}
        assert state["polls"] == 2 and "rt" not in state["endpoints"]
        monkeypatch.setattr(worker, "DELETE_POLL_TIMEOUT", 0.4)

    # 2. Real colab_cli.client.Client (when installed): empty 200, XSSI-only, missing key, malformed endpoint, slow/late poll.
    mode: dict[str, Any] = {"post_unassign": "empty", "delay_s": 0.0, "unassigned": 0}

    def _entry(ep: str) -> dict[str, object]:
        return {
            "accelerator": "NONE", "endpoint": ep, "variant": 0, "machineShape": 0,
            "runtimeProxyInfo": {"token": "fake-tok", "tokenExpiresInSeconds": 3600, "url": f"https://{ep.strip() or 'rt'}.invalid"},
        }

    class TunnelHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: object) -> None:  # noqa: A002
            return

        def _send(self, code: int, body: bytes) -> None:
            try:
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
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
                    self._send(200, b")]}'\n" + json.dumps({"assignments": [_entry("rt")]}).encode())
                    return
                if mode["delay_s"] > 0:
                    time.sleep(mode["delay_s"])
                bodies = {
                    "empty": b"",
                    "xssi_only": b")]}'\n",
                    "missing_key": b")]}'\n{}",
                    "malformed_ep": b")]}'\n" + json.dumps({"assignments": [_entry("rt ")]}).encode(),
                    "valid_empty": b")]}'\n" + json.dumps({"assignments": []}).encode(),
                }
                self._send(200, bodies[mode["post_unassign"]])
                return
            if path == "/tun/m/unassign/rt":
                self._send(200, b")]}'\n" + json.dumps({"token": "xsrf-tok"}).encode())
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

    with run_http_server(TunnelHandler) as base:
        if importlib.util.find_spec("colab_cli") is not None:
            from colab_cli import client as real_colab_cli

            def make_client(_env: object, session: object) -> object:
                return real_colab_cli.Client(SimpleNamespace(domain=base, api=base, public_api=base), session)
        else:
            class ExactColabCliClient:
                def __init__(self, _env: object, session: object) -> None:
                    self._session = session

                def _issue(self, path: str, method: str = "GET") -> Any:
                    resp = self._session.request(method, f"{base}{path}")  # type: ignore[attr-defined]
                    assert resp.ok
                    txt = resp.text[5:] if resp.text.startswith(")]}'\n") else resp.text
                    return json.loads(txt) if txt else None

                def list_assignments(self) -> list[object]:
                    data = self._issue("/tun/m/assignments")
                    return [_assignment(a["endpoint"]) for a in data.get("assignments", [])] if data else []

                def unassign(self, endpoint: str) -> None:
                    self._issue(f"/tun/m/unassign/{endpoint}", "GET")
                    self._issue(f"/tun/m/unassign/{endpoint}", "POST")

            make_client = ExactColabCliClient

        monkeypatch.setattr(worker, "google_colab", SimpleNamespace(Client=make_client, Prod=lambda: sentinel.prod))
        monkeypatch.setattr(worker, "AuthorizedSession", lambda _cred: requests.Session(), raising=False)

        for bad_kind in ("empty", "xssi_only", "missing_key", "malformed_ep"):
            mode.update({"post_unassign": bad_kind, "delay_s": 0.0, "unassigned": 0})
            with pytest.raises(RuntimeError, match="did not confirm deletion"):
                worker.api_delete_runtime({"runtime_name": "runtimes/rt"})
            assert mode["unassigned"] == 1

        mode.update({"post_unassign": "valid_empty", "delay_s": 1.1, "unassigned": 0})
        t0 = time.monotonic()
        with pytest.raises(RuntimeError, match="did not confirm deletion"):
            worker.api_delete_runtime({"runtime_name": "runtimes/rt"})
        assert time.monotonic() - t0 < 0.9

        # Late response from a client ignoring HTTP timeout is rejected by post-response expiry check.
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

        monkeypatch.setattr(worker, "google_colab", SimpleNamespace(Client=make_client, Prod=lambda: sentinel.prod))
        monkeypatch.setattr(worker, "AuthorizedSession", lambda _cred: requests.Session(), raising=False)
        mode.update({"post_unassign": "valid_empty", "delay_s": 0.0, "unassigned": 0})
        assert worker.api_delete_runtime({"runtime_name": "runtimes/rt"}) == {"deleted": "runtimes/rt"}


def test_slow_chunked_partial_trailer_gzip_and_redirect_error_bodies_abort_before_deadline(
    auth_worker: ModuleType, keyring: Mock, monkeypatch: pytest.MonkeyPatch,
) -> None:
    _, google_requests, google_creds, google_exc = _require_google_http()
    chunks_payload = [b'{"access_token":', b'"late-tok",', b'"expires_in":', b'3600,', b'"assignments":', b'[]}']
    gz_body = gzip.compress(b'{"assignments":[],"access_token":"late"}')
    seen_paths: list[str] = []
    client_ports: list[int] = []

    def drip(conn: socket.socket, data: bytes, delay: float = 0.23) -> None:
        for b in data:
            time.sleep(delay)
            conn.sendall(bytes([b]))

    def handle_conn(conn: socket.socket, peer_port: int) -> None:
        conn.settimeout(3.0)
        req = conn.recv(4096)
        if not req:
            return
        first = req.split(b"\r\n", 1)[0].decode("latin-1")
        path = first.split(" ")[1] if len(first.split(" ")) >= 2 else "/"
        seen_paths.append(path)
        if path == "/fast-ok":
            client_ports.append(peer_port)
            conn.sendall(b'HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 18\r\nConnection: close\r\n\r\n{"assignments":[]}')
            return
        if path == "/fast-chunks":
            body = b"".join(f"{len(p):x}\r\n".encode() + p + b"\r\n" for p in chunks_payload) + b"0\r\n\r\n"
            conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n" + body)
            return
        if path == "/trunc-zero-sess":
            conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0")
            return
        if path in ("/redir-302", "/redir-307"):
            code = b"302 Found" if path.endswith("302") else b"307 Temporary Redirect"
            conn.sendall(b"HTTP/1.1 " + code + b"\r\nLocation: /slow-chunks\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            return
        if path == "/slow-chunks":
            conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n")
            for part in chunks_payload:
                time.sleep(0.4)
                conn.sendall(f"{len(part):x}\r\n".encode() + part + b"\r\n")
            conn.sendall(b"0\r\n\r\n")
            return
        if path == "/slow-404-plain":
            conn.sendall(b"HTTP/1.1 404 Not Found\r\nContent-Length: 8\r\n\r\n")
            drip(conn, b"notfound", 0.35)
            return
        if path == "/slow-302-plain":
            conn.sendall(b"HTTP/1.1 302 Found\r\nLocation: /fast-ok\r\nContent-Length: 8\r\n\r\n")
            drip(conn, b"redirect", 0.35)
            return

        status_line = b"HTTP/1.1 200 OK\r\n"
        extra_hdr = b""
        if path.startswith("/302-"):
            status_line, extra_hdr = b"HTTP/1.1 302 Found\r\n", b"Location: /fast-ok\r\n"
        elif path.startswith("/404-"):
            status_line = b"HTTP/1.1 404 Not Found\r\n"
        if path.startswith("/sess-"):
            client_ports.append(peer_port)
        kind = path.rsplit("-", 1)[-1]
        if kind == "partial":
            conn.sendall(status_line + extra_hdr + b"Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n8\r\n")
            drip(conn, b'{"a":1}\n', 0.35)
            conn.sendall(b"\r\n0\r\n\r\n")
        elif kind == "chunksize":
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

    with run_raw_tcp_server(handle_conn) as (base, _port):
        shared_sess = auth_worker._wrap_deadline_session(
            google_requests.AuthorizedSession(google_creds.Credentials(token="tok")),
        )
        # 1. AuthorizedSession: fast chunked succeeds; slow chunked after 302, partial chunk, chunksize,
        #    trailer, and gzip abort <= 2.0s and close the pooled connection (never reused).
        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.0) * 1000)))
        assert shared_sess.get(f"{base}/fast-chunks").json()["assignments"] == []

        for path in ("/redir-302", "/sess-partial", "/sess-chunksize", "/sess-trailer", "/sess-gzip"):
            client_ports.clear()
            monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.0) * 1000)))
            t0 = time.monotonic()
            with pytest.raises(TimeoutError, match="deadline"):
                shared_sess.get(f"{base}{path}")
            assert time.monotonic() - t0 <= 2.0, f"AuthorizedSession {path} overran 2.0s"
            if path.startswith("/sess-"):
                monkeypatch.delenv("TB_DEADLINE_EPOCH_MS", raising=False)
                ok = shared_sess.get(f"{base}/fast-ok")
                assert ok.status_code == 200 and len(client_ports) == 2 and client_ports[0] != client_ports[1]

        monkeypatch.delenv("TB_DEADLINE_EPOCH_MS", raising=False)
        with pytest.raises(Exception):
            shared_sess.get(f"{base}/trunc-zero-sess")

        # 2. Credential refresh transport aborts <= 2.0s across all slow modes without saving keyring.
        for path in ("/redir-307", "/refresh-partial", "/refresh-chunksize", "/refresh-trailer", "/refresh-gzip"):
            _wire_google_refresh(auth_worker, keyring, monkeypatch, f"{base}{path}", google_requests, google_creds, google_exc)
            monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.0) * 1000)))
            t0 = time.monotonic()
            with pytest.raises(TimeoutError, match="deadline"):
                auth_worker._resolve_colab_cli_token()
            assert time.monotonic() - t0 <= 2.0, f"Refresh {path} overran 2.0s"
            keyring.set_password.assert_not_called()

        # 3. Direct urllib (_http_json & _http_bytes) and AuthorizedSession abort <= 2.0s on
        #    slow redirect/error bodies and NEVER follow 302 to /fast-ok.
        monkeypatch.undo()
        seen_paths.clear()
        for path in ("/redir-302", "/slow-404-plain", "/slow-302-plain"):
            for fn in (auth_worker._http_json, auth_worker._http_bytes):
                monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.0) * 1000)))
                t0 = time.monotonic()
                with pytest.raises(TimeoutError, match="deadline"):
                    fn("GET", f"{base}{path}")
                assert time.monotonic() - t0 <= 2.0

        for prefix in ("/302-", "/404-"):
            for kind in ("chunksize", "trailer", "gzip"):
                for call in (
                    lambda u: auth_worker._http_json("GET", u),
                    lambda u: shared_sess.get(u),
                ):
                    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 2.0) * 1000)))
                    t0 = time.monotonic()
                    with pytest.raises(TimeoutError, match="deadline"):
                        call(f"{base}{prefix}{kind}")
                    assert time.monotonic() - t0 <= 2.0
        assert "/fast-ok" not in seen_paths


def test_colab_cli_refresh_clock_rollback_blocks_late_keyring_save(
    auth_worker: ModuleType, keyring: Mock, monkeypatch: pytest.MonkeyPatch,
) -> None:
    clock = install_fake_clock(monkeypatch, auth_worker, mono=800.0)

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
    _, google_requests, google_creds, google_exc = _require_google_http()
    monkeypatch.undo()
    timers = TimerTracker(monkeypatch, auth_worker)

    client_ports: list[int] = []
    slow_hdr_bytes = b"X-Slow-Hdr: 0123456789\r\n\r\n"

    def handle_conn(conn: socket.socket, peer_port: int) -> None:
        conn.settimeout(5.0)
        while req := conn.recv(4096):
            first = req.split(b"\r\n", 1)[0].decode("latin-1")
            path = first.split(" ")[1] if len(first.split(" ")) >= 2 else "/"
            if path == "/fast-ok":
                client_ports.append(peer_port)
                conn.sendall(
                    b'HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n'
                    b'Content-Length: 18\r\nConnection: keep-alive\r\n\r\n{"assignments":[]}'
                )
                continue
            if path == "/302-to-slow":
                conn.sendall(b"HTTP/1.1 302 Found\r\nLocation: /slow-hdr\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                return
            if path.startswith("/sess-"):
                client_ports.append(peer_port)
            conn.sendall(b"HTTP/1.1 200 OK\r\n")
            for b in slow_hdr_bytes:
                time.sleep(0.235)
                conn.sendall(bytes([b]))
            conn.sendall(b'{"access_token":"late"}')
            return

    with run_raw_tcp_server(handle_conn) as (base, _port):
        # 1. urllib (_http_json, _http_bytes, 302 -> slow headers, direct _with_deadline).
        for path, fn in (
            ("/slow-hdr", lambda u: auth_worker._http_json("GET", u)),
            ("/slow-hdr", lambda u: auth_worker._http_bytes("GET", u)),
            ("/302-to-slow", lambda u: auth_worker._http_json("GET", u)),
        ):
            monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 1.5) * 1000)))
            t0 = time.monotonic()
            with pytest.raises(TimeoutError, match="deadline"):
                fn(f"{base}{path}")
            assert time.monotonic() - t0 <= 1.5
            timers.assert_zero_stray()

        monkeypatch.delenv("TB_DEADLINE_EPOCH_MS", raising=False)
        t0 = time.monotonic()
        with auth_worker._with_deadline(time.monotonic() + 1.2):
            with pytest.raises(TimeoutError, match="deadline"):
                auth_worker._http_json("GET", f"{base}/slow-hdr")
        assert time.monotonic() - t0 <= 1.5
        timers.assert_zero_stray()

        # 2. AuthorizedSession on warm pooled keep-alive socket closes expired socket and never reuses it.
        shared_sess = auth_worker._wrap_deadline_session(
            google_requests.AuthorizedSession(google_creds.Credentials(token="tok")),
        )
        assert shared_sess.get(f"{base}/fast-ok").json() == {"assignments": []}
        warm_port = client_ports[0]

        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 1.5) * 1000)))
        t0 = time.monotonic()
        with pytest.raises(TimeoutError, match="deadline"):
            shared_sess.get(f"{base}/sess-slow-hdr")
        assert time.monotonic() - t0 <= 1.5
        timers.assert_zero_stray()

        monkeypatch.delenv("TB_DEADLINE_EPOCH_MS", raising=False)
        assert shared_sess.get(f"{base}/fast-ok").json() == {"assignments": []}
        assert client_ports[-1] != warm_port

        # 3. Credential refresh (GoogleRequest + custom OAuth urllib).
        _wire_google_refresh(auth_worker, keyring, monkeypatch, f"{base}/refresh-slow-hdr", google_requests, google_creds, google_exc)
        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 1.5) * 1000)))
        t0 = time.monotonic()
        with pytest.raises(TimeoutError, match="deadline"):
            auth_worker._resolve_colab_cli_token()
        assert time.monotonic() - t0 <= 1.5
        keyring.set_password.assert_not_called()
        timers.assert_zero_stray()

        monkeypatch.setenv("TURBOBOOK_OAUTH_TOKEN_URL", f"{base}/oauth-slow-hdr")
        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 1.5) * 1000)))
        t0 = time.monotonic()
        with pytest.raises(TimeoutError, match="deadline"):
            auth_worker._refresh_oauth_token("cid", "rtok", "csec")
        assert time.monotonic() - t0 <= 1.5
        timers.assert_zero_stray()


@pytest.mark.parametrize("with_deadline", [True, False])
def test_authorized_session_chunked_trailing_ows_rejects_incomplete_and_decodes_valid(
    auth_worker: ModuleType, monkeypatch: pytest.MonkeyPatch, with_deadline: bool,
) -> None:
    _, google_requests, google_creds, _ = _require_google_http()
    responses = {
        "/space-trunc": b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked \r\n\r\n2\r\n{}\r\n0",
        "/tab-trunc": b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\t\r\n\r\n2\r\n{}\r\n0",
        "/dup-te": b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked, chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n",
        "/space-ok": b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked \r\nConnection: close\r\n\r\n2\r\n{}\r\n0\r\n\r\n",
        "/tab-ok": b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\t\r\nConnection: close\r\n\r\n2\r\n{}\r\n0\r\n\r\n",
    }

    def handle_conn(conn: socket.socket, _peer_port: int) -> None:
        conn.settimeout(2.0)
        first = conn.recv(4096).split(b"\r\n", 1)[0].decode("latin-1")
        path = first.split(" ")[1] if len(first.split(" ")) >= 2 else "/"
        conn.sendall(responses.get(path, b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"))

    with run_raw_tcp_server(handle_conn) as (base, _port):
        sess = auth_worker._wrap_deadline_session(
            google_requests.AuthorizedSession(google_creds.Credentials(token="tok")),
        )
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


def test_https_proxy_slow_connect_headers_abort_within_deadline_all_transports(
    auth_worker: ModuleType, keyring: Mock, monkeypatch: pytest.MonkeyPatch,
) -> None:
    _, google_requests, google_creds, google_exc = _require_google_http()
    monkeypatch.undo()
    timers = TimerTracker(monkeypatch, auth_worker)

    connect_hits: list[str] = []
    slow_connect_hdrs = b"X-Proxy-Slow: 012345\r\n\r\n"

    def handle_proxy(conn: socket.socket, _peer_port: int) -> None:
        conn.settimeout(5.0)
        req = b""
        while b"\r\n\r\n" not in req:
            chunk = conn.recv(4096)
            if not chunk:
                return
            req += chunk
        connect_hits.append(req.split(b"\r\n", 1)[0].decode("latin-1"))
        conn.sendall(b"HTTP/1.1 200 Connection Established\r\n")
        for b in slow_connect_hdrs:
            time.sleep(0.1)
            conn.sendall(bytes([b]))

    with run_raw_tcp_server(handle_proxy) as (proxy_url, _port):
        for key in ("NO_PROXY", "no_proxy", "ALL_PROXY", "all_proxy"):
            monkeypatch.delenv(key, raising=False)
        for key in ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"):
            monkeypatch.setenv(key, proxy_url)

        # 1. AuthorizedSession (env deadline + direct _with_deadline) + zero leaked pooled connections.
        sess = auth_worker._wrap_deadline_session(
            google_requests.AuthorizedSession(google_creds.Credentials(token="tok")),
        )
        before = len(connect_hits)
        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 1.2) * 1000)))
        t0 = time.monotonic()
        with pytest.raises(TimeoutError, match="deadline"):
            sess.get("https://proxy-target.invalid/v1beta/runtimes")
        assert time.monotonic() - t0 <= 1.2 and len(connect_hits) > before and connect_hits[-1].startswith("CONNECT ")
        timers.assert_zero_stray()
        for ad in sess.adapters.values():
            for pm in (getattr(ad, "proxy_manager", None) or {}).values():
                with pm.pools.lock:
                    pools = list(pm.pools._container.values())
                for pool in pools:
                    if pool.pool is not None:
                        while not pool.pool.empty():
                            assert pool.pool.get_nowait() is None

        monkeypatch.delenv("TB_DEADLINE_EPOCH_MS", raising=False)
        before = len(connect_hits)
        t0 = time.monotonic()
        with auth_worker._with_deadline(time.monotonic() + 0.8):
            with pytest.raises(TimeoutError, match="deadline"):
                sess.get("https://proxy-target.invalid/v1beta/runtimes")
        assert time.monotonic() - t0 <= 1.2 and len(connect_hits) > before
        timers.assert_zero_stray()

        # 2. Credential refresh transport.
        _wire_google_refresh(auth_worker, keyring, monkeypatch, "https://proxy-refresh.invalid/token", google_requests, google_creds, google_exc)
        before = len(connect_hits)
        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 1.2) * 1000)))
        t0 = time.monotonic()
        with pytest.raises(TimeoutError, match="deadline"):
            auth_worker._resolve_colab_cli_token()
        assert time.monotonic() - t0 <= 1.2 and len(connect_hits) > before and connect_hits[-1].startswith("CONNECT ")
        keyring.set_password.assert_not_called()
        timers.assert_zero_stray()

        # 3. urllib (_http_json, _http_bytes, _refresh_oauth_token, and direct _with_deadline).
        monkeypatch.setenv("TURBOBOOK_OAUTH_TOKEN_URL", "https://proxy-oauth.invalid/token")
        for fn in (
            lambda: auth_worker._http_json("GET", "https://proxy-urllib.invalid/v1beta/runtimes"),
            lambda: auth_worker._http_bytes("GET", "https://proxy-urllib.invalid/file"),
            lambda: auth_worker._refresh_oauth_token("cid", "rtok", "csec"),
        ):
            before = len(connect_hits)
            monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 1.2) * 1000)))
            t0 = time.monotonic()
            with pytest.raises(TimeoutError, match="deadline"):
                fn()
            assert time.monotonic() - t0 <= 1.2 and len(connect_hits) > before and connect_hits[-1].startswith("CONNECT ")
            timers.assert_zero_stray()

        monkeypatch.delenv("TB_DEADLINE_EPOCH_MS", raising=False)
        before = len(connect_hits)
        t0 = time.monotonic()
        with auth_worker._with_deadline(time.monotonic() + 0.8):
            with pytest.raises(TimeoutError, match="deadline"):
                auth_worker._http_json("GET", "https://proxy-urllib.invalid/v1beta/runtimes")
        assert time.monotonic() - t0 <= 1.2 and len(connect_hits) > before
        timers.assert_zero_stray()
