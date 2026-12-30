"""Offline tests for the personal Colab CLI runtime adapter."""

from datetime import datetime, timezone
from enum import Enum
import importlib.util
import json
from pathlib import Path
from types import ModuleType, SimpleNamespace
from unittest.mock import ANY, Mock, sentinel

import pytest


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
    client = Mock(spec=["list_assignments", "assign", "unassign"])
    client.list_assignments.return_value = [_assignment("session-extra"), _assignment("session")]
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
