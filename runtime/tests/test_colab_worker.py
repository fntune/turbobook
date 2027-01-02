"""Unit & integration tests for runtime/turbobook_runtime/colab_worker.py."""

import base64
import builtins
from contextlib import closing, redirect_stdout
import ctypes as ct
from decimal import Decimal
import http.client
from http import HTTPStatus
import http.server
import io
import json
import os
from pathlib import Path
import re
import select
import socket
import sqlite3
import ssl
import struct
import subprocess
import sys
import threading
import time
from types import SimpleNamespace
from typing import Any
from unittest.mock import Mock
import urllib.error
import urllib.parse
import urllib.request
import uuid

import pytest

from runtime.tests.conftest import (
    COLAB_WORKER_SCRIPT,
    EXPLORATION_STATE_SRC,
    TABLE_MIME,
    FakeMacosKeychain,
    assert_deadline_helper_edge_cases,
    call_colab_api,
    colab_bridge_session,
    dispatch_jupyter_silent,
    install_fake_clock,
    make_loopback_socket_pair,
    make_sqlite_db,
    run_384k_host_deadline_scenario,
    run_http_server,
    run_raw_tcp_server,
)
from runtime.tests.mock_colab_server import MockColabServer
from runtime.turbobook_runtime import colab_worker


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------


def _patch_pkce_token_exchange(
    monkeypatch: pytest.MonkeyPatch,
    on_browser: Any,
    token_payload: dict[str, Any],
) -> None:
    class FakeResp:
        def __enter__(self) -> "FakeResp":
            return self

        def __exit__(self, *_a: object) -> None:
            pass

        def read(self) -> bytes:
            return json.dumps(token_payload).encode("utf-8")

    orig_urlopen = urllib.request.urlopen

    def fake_urlopen(req: Any, *args: Any, **kwargs: Any) -> Any:
        if isinstance(req, urllib.request.Request) and req.full_url == colab_worker._oauth_token_url():
            return FakeResp()
        return orig_urlopen(req, *args, **kwargs)

    monkeypatch.setattr(colab_worker.webbrowser, "open", on_browser)
    monkeypatch.setattr(urllib.request, "urlopen", fake_urlopen)


def _make_ws_server_frame(opcode: int, payload: bytes, *, fin: bool = True) -> bytes:
    b0 = (0x80 if fin else 0) | (opcode & 0x0F)
    n = len(payload)
    if n < 126:
        return bytes([b0, n]) + payload
    if n < 65536:
        return bytes([b0, 126]) + struct.pack("!H", n) + payload
    return bytes([b0, 127]) + struct.pack("!Q", n) + payload


# ---------------------------------------------------------------------------
# Subprocess --api & socketpair kernel bridge integration
# ---------------------------------------------------------------------------


def test_api_auth_specs_runtime_lifecycle_and_file_transfer(
    mock_colab_server: MockColabServer, tmp_path: Path,
) -> None:
    env = mock_colab_server.env_vars()
    auth = call_colab_api("auth_status", {}, env)
    assert auth["ok"] and auth["data"]["authenticated"] and auth["data"]["source"] == "TURBOBOOK_COLAB_TOKEN"

    specs = call_colab_api("list_specs", {}, env)
    assert specs["ok"] and specs["data"]["specs"] == [
        {"variant": "VARIANT_CPU", "accelerator": "NONE", "shape": "SHAPE_STANDARD"},
        {"variant": "VARIANT_GPU", "accelerator": "T4", "shape": "SHAPE_STANDARD"},
        {"variant": "VARIANT_TPU", "accelerator": "v5e1", "shape": "SHAPE_STANDARD"},
    ]

    created = call_colab_api("create_runtime", {"variant": "VARIANT_GPU", "accelerator": "T4", "shape": "SHAPE_STANDARD"}, env)
    assert created["ok"]
    rt = created["data"]["runtime"]
    rt_name = rt["name"]
    assert "token" not in rt["connectionInfo"] and rt["connectionInfo"]["hasToken"]

    listed = call_colab_api("list_runtimes", {}, env)
    assert [r["name"] for r in listed["data"]["runtimes"]] == [rt_name]

    src = tmp_path / "data.csv"
    src.write_bytes(b"a,b\n1,2\n")
    up = call_colab_api("upload_file", {"runtime_name": rt_name, "local_path": str(src), "remote_path": "content/data.csv"}, env)
    assert up["ok"] and up["data"]["bytes"] == 8

    dst = tmp_path / "downloaded.csv"
    down = call_colab_api("download_file", {"runtime_name": rt_name, "remote_path": "content/data.csv", "local_path": str(dst)}, env)
    assert down["ok"] and dst.read_bytes() == b"a,b\n1,2\n"

    deleted = call_colab_api("delete_runtime", {"runtime_name": rt_name}, env)
    assert deleted["ok"] and rt_name in mock_colab_server.deleted_runtimes


def test_api_specs_rejects_an_eligible_spec_without_shape(mock_colab_server: MockColabServer) -> None:
    mock_colab_server.specs = [{"key": {"variant": "VARIANT_GPU", "accelerator": "T4"}, "eligible": True}]
    specs = call_colab_api("list_specs", {}, mock_colab_server.env_vars())
    assert not specs["ok"] and "shape" in specs["error"]


def test_drive_list_download_conflict_and_create(
    mock_colab_server: MockColabServer, tmp_path: Path,
) -> None:
    env = mock_colab_server.env_vars()
    nb_bytes = json.dumps({"nbformat": 4, "nbformat_minor": 5, "metadata": {}, "cells": []}).encode()
    fid = mock_colab_server.add_drive_file("Experiment.ipynb", nb_bytes)["id"]

    listed = call_colab_api("drive_list", {"query": "Experiment"}, env)
    assert listed["ok"] and [f["id"] for f in listed["data"]["files"]] == [fid]

    local = tmp_path / "Experiment.ipynb"
    assert call_colab_api("drive_download", {"file_id": fid, "local_path": str(local)}, env)["ok"]
    assert local.read_bytes() == nb_bytes

    mock_colab_server.bump_remote_drive_file(fid, b'{"remote": true}')
    local.write_bytes(b'{"local": true}')
    conflict = call_colab_api(
        "drive_upload_update", {"file_id": fid, "local_path": str(local), "expected_revision_id": "rev-1", "force": False}, env,
    )
    assert conflict["ok"] and conflict["data"]["conflict"]

    forced = call_colab_api(
        "drive_upload_update", {"file_id": fid, "local_path": str(local), "expected_revision_id": "rev-1", "force": True}, env,
    )
    assert forced["ok"] and not forced["data"]["conflict"]
    assert mock_colab_server.drive_files[fid]["content"] == b'{"local": true}'

    new_local = tmp_path / "fresh.ipynb"
    new_local.write_bytes(nb_bytes)
    created = call_colab_api("drive_create", {"local_path": str(new_local), "name": "fresh.ipynb"}, env)
    assert created["ok"] and created["data"]["file"]["name"] == "fresh.ipynb"


def test_socketpair_kernel_bridge_execute_stdin_interrupt_vars_complete_and_scrub(
    mock_colab_server: MockColabServer,
) -> None:
    spec = {"variant": "VARIANT_GPU", "accelerator": "T4", "shape": "SHAPE_STANDARD"}
    with colab_bridge_session(mock_colab_server, subprocess_mode=True, runtime_spec=spec) as env:
        c = env.client
        assert env.ready["version"] == 2 and env.ready.get("kernel_id")

        outs = c.exec_ok("r1", "alpha_var = 41\nprint('hi colab')\nalpha_var + 1")
        texts = [o.get("text", "") for o in outs]
        assert any("hi colab" in t for t in texts) and "42" in texts

        c.request("inspect_vars", request_id="v1")
        vars_ev = c.recv()
        assert vars_ev["event"] == "variables" and "alpha_var" in [v["name"] for v in vars_ev["variables"]]

        c.request("complete", request_id="c1", code="alp", line=0, col=3)
        assert "alpha_var" in [i["label"] for i in c.recv()["items"]]

        c.execute("r2", "who = input('Who? ')\nprint('hello ' + who)")
        req_ev = c.recv()
        assert req_ev["event"] == "stdin_request" and req_ev["prompt"] == "Who? "
        c.request("stdin_reply", run="r2", text="Colab")
        outs2, outc2, _ = c.collect("r2")
        assert outc2 == "succeeded" and outs2[0]["text"] == "hello Colab\n"

        secret = mock_colab_server.expected_token
        outs3, outc3 = c.run("r3", f"raise ValueError('leaked Bearer {secret}')")
        assert outc3 == "failed" and outs3[0]["type"] == "error"
        assert secret not in outs3[0]["text"] and "[REDACTED]" in outs3[0]["text"]

        c.execute("r4", "_wait_interruptible(10.0)")
        while True:
            ev = c.recv()
            if ev["event"] == "output" and "__WAIT_READY__" in (ev["output"].get("text") or ""):
                break
        c.request("interrupt", run="r4")
        assert c.collect("r4")[1] == "interrupted"

        tbl = c.sql_table("r5", "SELECT 7 AS answer", connection={"type": "sqlite", "path": ":memory:"}, into="sql_res")
        assert tbl["rows"] == [[7]]

    assert mock_colab_server.deleted_runtimes == []


def test_explore_copies_data_to_a_second_kernel_on_the_attached_runtime(
    mock_colab_server: MockColabServer,
) -> None:
    with colab_bridge_session(
        mock_colab_server, subprocess_mode=True, explore=True, snapshot_codec=EXPLORATION_STATE_SRC,
    ) as env:
        c = env.client
        main_id = env.ready["kernel_id"]
        c.exec_ok("live", "history = [0.3, 0.2, 0.4]")
        assert "history" in {v["name"] for v in c.explore("inspect_runtime")["variables"]}
        c.explore("create_exploration", id="scratch")
        assert len(mock_colab_server.runtimes) == 1 and len(mock_colab_server.kernels) == 2
        assert c.explore("import_variables", id="scratch", names=["history"])["imported"] == ["history"]
        outs, outc = c.run("explore", "history.pop()", exploration="scratch", names=[])
        assert outc == "succeeded" and [o["text"] for o in outs] == ["0.4"]
        c.explore("close_exploration", id="scratch")
        assert list(mock_colab_server.kernels) == [main_id]
        assert c.exec_ok("check", "len(history)")[0]["text"] == "3"
    assert mock_colab_server.deleted_runtimes == []


# ---------------------------------------------------------------------------
# Output formatting, exploration kernel lifecycle & proxy state
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("png", ["Zm9vYmFy\n", ["Zm9v\r\n", "YmFy\n"]])
def test_colab_normalizes_only_png_line_breaks(png: str | list[str]) -> None:
    output = colab_worker._jupyter_output_to_turbobook(
        "display_data", {"data": {"image/png": png, "text/plain": "figure\ncaption\n"}}, [],
    )
    assert output is not None and output["data"] == {"image/png": "Zm9vYmFy", "text/plain": "figure\ncaption\n"}


@pytest.mark.parametrize("remaining", [["live"], ["live", "child"], [], ["live", ""]])
def test_colab_checks_kernel_removal_after_lost_response(
    monkeypatch: pytest.MonkeyPatch, remaining: list[str],
) -> None:
    def request(method: str, url: str, **_options: object) -> list[dict[str, str]]:
        if method == "DELETE":
            assert url == "https://test.invalid/api/kernels/child"
            raise RuntimeError("No delete response")
        assert method == "GET" and url == "https://test.invalid/api/kernels"
        return [{"id": key} for key in remaining]

    monkeypatch.setattr(colab_worker, "_http_json", request)
    with socket.socket() as connection:
        parent = colab_worker._ColabKernelBridge(connection, "codec")
        parent.proxy_url, parent.kernel_id, parent.exploration_enabled = "https://test.invalid", "live", True
        child = colab_worker._ColabKernelBridge(connection, "codec", exploration=True)
        child.kernel_id = "child"
        child._kernel_creation_done.set()
        parent._exploration_kernels.add(child)
        parent.explorations["analysis"] = child
        action = {"op": "close_exploration", "id": "analysis"}
        if remaining == ["live"]:
            assert parent._exploration_action(action) == {"id": "analysis"}
            assert not parent._exploration_kernels and not parent.explorations
        else:
            with pytest.raises(RuntimeError, match="No delete response"):
                parent._exploration_action(action)
            assert child in parent._exploration_kernels


@pytest.mark.parametrize(
    "stage", ["create_response", "websocket", "import", "websocket_error", "import_error", "live_id"],
)
def test_explore_deletes_child_kernel_on_disconnect_or_setup_error(
    monkeypatch: pytest.MonkeyPatch, stage: str,
) -> None:
    started, release, experiment_done = threading.Event(), threading.Event(), threading.Event()
    shutdown = stage in {"create_response", "websocket", "import"}
    kernels: set[str] = set()
    deleted: list[str] = []
    expected_deletions = [] if stage == "live_id" else ["explore"]
    proxy_url = "http://127.0.0.1:1"

    def hold_operation() -> None:
        started.set()
        assert release.wait(5)

    def http_request(method: str, url: str, **_options: object) -> dict[str, str]:
        if method == "POST" and url == f"{proxy_url}/api/kernels":
            if kernels and stage == "live_id":
                return {"id": "live"}
            kid = "explore" if kernels else "live"
            kernels.add(kid)
            if stage == "create_response" and kid == "explore":
                hold_operation()
            return {"id": kid}
        if method == "DELETE":
            kid = url.rsplit("/", 1)[-1]
            deleted.append(kid)
            kernels.discard(kid)
            return {}
        raise AssertionError(f"Unexpected {method} {url}")

    def websocket(url: str, **_options: object) -> Mock:
        if "/api/kernels/explore/" in url:
            if stage == "websocket":
                hold_operation()
            if stage == "websocket_error":
                raise OSError("WebSocket handshake failed for mock-token")
        closed = threading.Event()
        return Mock(recv_text=Mock(side_effect=lambda: (closed.wait(5), None)[1]), close=Mock(side_effect=closed.set))

    def import_variables(_b: Any, _c: Any, _n: list[str]) -> dict[str, object]:
        if stage == "import":
            hold_operation()
        raise RuntimeError("Variable import failed")

    monkeypatch.setenv("TURBOBOOK_COLAB_EXPLORE", "1")
    monkeypatch.setattr(colab_worker, "_http_json", http_request)
    monkeypatch.setattr(colab_worker, "_WebSocketClient", websocket)
    monkeypatch.setattr(colab_worker._ColabKernelBridge, "_silent_exec", Mock(return_value=""))
    monkeypatch.setattr(colab_worker._ColabKernelBridge, "_import_exploration", import_variables)

    host, connection = socket.socketpair()
    with host, connection, host.makefile("rb") as reader:
        host.settimeout(5)
        bridge = colab_worker._ColabKernelBridge(connection, snapshot_codec="mock codec")
        orig_handle = bridge._handle_experiment

        def track_experiment(run: str, identifier: str, source: str, names: list[str]) -> None:
            try:
                orig_handle(run, identifier, source, names)
            finally:
                experiment_done.set()

        monkeypatch.setattr(bridge, "_handle_experiment", track_experiment)
        worker_thr = threading.Thread(target=bridge.serve, daemon=True)
        worker_thr.start()

        def send(command: str, **fields: object) -> None:
            host.sendall(json.dumps({"command": command, **fields}).encode() + b"\n")

        disconnected = False
        try:
            send("connect", proxy_url=proxy_url, proxy_token="mock-token")
            assert json.loads(reader.readline())["kernel_id"] == "live"
            send(
                "execute_experiment", run="test", exploration="", source="print('not reached')",
                names=["value"] if stage in {"import", "import_error"} else [],
            )
            if shutdown:
                assert started.wait(2)
                host.shutdown(socket.SHUT_RDWR)
                disconnected = True
                assert bridge.stop_event.wait(2)
                if stage == "create_response":
                    release.set()
                worker_thr.join(timeout=2)
                assert not worker_thr.is_alive()
            else:
                output = json.loads(reader.readline())["output"]
                assert output["type"] == "error"
                if stage == "websocket_error":
                    assert "could not connect to the Explore kernel" in output["text"]
                    assert "mock-token" not in output["text"]
                assert json.loads(reader.readline())["outcome"] == "failed"
                assert experiment_done.wait(2)
            assert deleted == expected_deletions and kernels == {"live"}
        finally:
            release.set()
            if not disconnected:
                host.shutdown(socket.SHUT_RDWR)
            worker_thr.join(timeout=5)
        assert experiment_done.wait(2) and not worker_thr.is_alive()
        assert deleted == expected_deletions and kernels == {"live"}


@pytest.mark.parametrize("status", [None, 504, 403])
def test_explore_prevents_a_retry_after_unconfirmed_create(
    monkeypatch: pytest.MonkeyPatch, status: int | None,
) -> None:
    request = Mock(side_effect=colab_worker._HttpRequestError("Create response lost", status))
    monkeypatch.setattr(colab_worker, "_http_json", request)
    monkeypatch.setattr(colab_worker, "_WebSocketClient", Mock(return_value=Mock(recv_text=Mock(return_value=None))))

    with socket.socket() as connection:
        bridge = colab_worker._ColabKernelBridge(connection, snapshot_codec="codec")
        bridge.proxy_url, bridge.kernel_id = "https://test.invalid", "live"
        with pytest.raises(RuntimeError, match="Colab rejected" if status == 403 else "Colab did not confirm"):
            bridge._new_exploration()
        assert not bridge._exploration_kernels

        request.side_effect, request.return_value = None, {"id": "explore"}
        if status == 403:
            child = bridge._new_exploration()
            bridge._remove_exploration(child)
            assert [item.args[0] for item in request.call_args_list] == ["POST", "POST", "DELETE"]
        else:
            with pytest.raises(RuntimeError, match="previous Explore kernel"):
                bridge._new_exploration()
            request.assert_called_once()


def test_explore_confirms_previous_cleanup_before_allocating_another_kernel(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    calls: list[tuple[str, str]] = []
    url = "https://test.invalid/api/kernels"
    old_kernel = f"{url}/old"
    fail_delete = True

    def request(method: str, target: str, **_options: object) -> Any:
        calls.append((method, target))
        if method == "DELETE":
            if fail_delete:
                raise RuntimeError("Delete failed")
            return {}
        if method == "GET":
            return [{"id": "live"}, {"id": "old"}]
        assert method == "POST" and target == url
        return {"id": "old" if len(calls) == 1 else "new"}

    monkeypatch.setattr(colab_worker, "_http_json", request)
    monkeypatch.setattr(colab_worker, "_WebSocketClient", Mock(return_value=Mock(recv_text=Mock(return_value=None))))
    with socket.socket() as connection:
        bridge = colab_worker._ColabKernelBridge(connection, snapshot_codec="codec")
        bridge.proxy_url, bridge.kernel_id, bridge.exploration_enabled = "https://test.invalid", "live", True
        bridge._exploration_action({"op": "create_exploration", "id": "old"})
        with pytest.raises(RuntimeError, match="Delete failed"):
            bridge._exploration_action({"op": "close_exploration", "id": "old"})
        create = {"op": "create_exploration", "id": "new"}
        with pytest.raises(RuntimeError, match="could not release the previous Explore kernel"):
            bridge._exploration_action(create)
        assert calls == [("POST", url), ("DELETE", old_kernel), ("GET", url), ("DELETE", old_kernel), ("GET", url)]

        fail_delete = False
        assert bridge._exploration_action(create)["id"] == "new"
        assert calls[-2:] == [("DELETE", old_kernel), ("POST", url)] and set(bridge.explorations) == {"new"}
        bridge._exploration_action({"op": "close_exploration", "id": "new"})
        assert calls[-1] == ("DELETE", f"{url}/new")


def test_clean_ws_close_notifies_disconnect_only_for_unexpected_primary_close() -> None:
    with socket.socket() as conn:
        bridge = colab_worker._ColabKernelBridge(conn)
        bridge.ws = Mock(recv_text=Mock(return_value=None))
        bridge._active_run = "r1"
        bridge._ws_reader_loop()
        assert bridge._active_outcome == "failed"
        ev = bridge.events.get_nowait()
        assert ev is not None and ev["event"] == "startup_error" and "closed" in ev["message"].lower()

        child = colab_worker._ColabKernelBridge(conn, exploration=True)
        child.ws = Mock(recv_text=Mock(return_value=None))
        child._ws_reader_loop()
        assert child.events.empty()

        stopping = colab_worker._ColabKernelBridge(conn)
        stopping.ws = Mock(recv_text=Mock(return_value=None))
        stopping.stop_event.set()
        stopping._ws_reader_loop()
        assert stopping.events.empty()


def test_colab_proxy_refresh_and_snapshot_consistency(monkeypatch: pytest.MonkeyPatch) -> None:
    closed = threading.Event()
    monkeypatch.setattr(colab_worker, "_http_json", Mock(return_value={"id": "child-k"}))
    monkeypatch.setattr(
        colab_worker, "_WebSocketClient",
        Mock(return_value=Mock(recv_text=Mock(side_effect=lambda: (closed.wait(5), None)[1]), close=Mock(side_effect=closed.set))),
    )
    with socket.socket() as conn:
        parent = colab_worker._ColabKernelBridge(conn, snapshot_codec="codec")
        parent._set_proxy_conn("https://old.invalid", "tok-1", 1000.0)
        parent.kernel_id = "main-k"
        child = parent._new_exploration()
        try:
            assert child.proxy_token == "tok-1"
            parent._set_proxy_conn("https://new.invalid", "tok-2", 2000.0)
            assert (child.proxy_url, child.proxy_token) == ("https://new.invalid", "tok-2")
        finally:
            closed.set()
            parent._cleanup_exploration(child)

    # Every HTTP/WS call pairs URL host and token from a single atomic snapshot.
    seen_http: list[tuple[str, str]] = []
    seen_ws: list[tuple[str, str]] = []
    with socket.socket() as conn:
        bridge = colab_worker._ColabKernelBridge(conn)
        bridge.kernel_id = "k-1"
        snapshots = iter(
            colab_worker._ProxyConnection(f"https://host-{i}.invalid", f"tok-{i}", float(i * 1000))
            for i in range(1, 6)
        )
        bridge._proxy_conn = lambda: next(snapshots)  # type: ignore[method-assign]
        monkeypatch.setattr(
            colab_worker, "_http_json",
            lambda _m, u, *, headers=None, **_kw: (seen_http.append((u, (headers or {}).get("X-Colab-Runtime-Proxy-Token", ""))), {"id": "k-new"})[1],
        )
        monkeypatch.setattr(
            colab_worker, "_WebSocketClient",
            lambda u, *, headers=None, **_kw: (seen_ws.append((u, (headers or {}).get("X-Colab-Runtime-Proxy-Token", ""))), Mock())[1],
        )
        bridge._create_kernel()
        bridge._open_kernel_and_ws(restart=True)
        bridge._delete_exploration_kernel("k-new")
        bridge._handle_interrupt()

    assert len(seen_http) == 4 and len(seen_ws) == 1
    for url, tok in seen_http:
        assert tok == f"tok-{url.split('host-')[1].split('.')[0]}"
    ws_url, ws_tok = seen_ws[0]
    ws_num = ws_url.split("host-")[1].split(".")[0]
    assert ws_tok == f"tok-{ws_num}" and f"colab-runtime-proxy-token=tok-{ws_num}" in ws_url


def test_colab_png_budget_error_bounds_and_writer_loop_resilience() -> None:
    medium_b64 = "A" * (1500 * 1024 * 4 // 3)
    assert colab_worker._jupyter_output_to_turbobook("display_data", {"data": {"image/png": medium_b64, "text/plain": "fig"}}, [])["data"]["image/png"] == medium_b64  # type: ignore[index]

    exact_b64 = base64.b64encode(b"\x00" * colab_worker.MAX_PNG_BYTES).decode("ascii")
    assert colab_worker._jupyter_output_to_turbobook("display_data", {"data": {"image/png": exact_b64, "text/plain": "exact"}}, [])["data"]["image/png"] == exact_b64  # type: ignore[index]

    # 2 MiB + 1 byte (same base64 length without '=') and oversized PNG MUST be rejected.
    plus1_b64 = base64.b64encode(b"\x00" * (colab_worker.MAX_PNG_BYTES + 1)).decode("ascii")
    assert len(plus1_b64) == len(exact_b64) == colab_worker.MAX_PNG_B64_BYTES
    for bad_b64 in (plus1_b64, "A" * (colab_worker.MAX_PNG_B64_BYTES + 100)):
        out = colab_worker._jupyter_output_to_turbobook("display_data", {"data": {"image/png": bad_b64, "text/plain": "big"}}, [])
        assert out is not None and "image/png" not in out["data"] and "exceeds 2 MiB limit" in out["data"]["text/plain"]

    err = colab_worker._jupyter_output_to_turbobook(
        "error", {"ename": "RuntimeError", "evalue": "E" * 50_000, "traceback": [f"line {i} " + "x" * 5000 for i in range(60)]}, [],
    )
    assert err is not None and len(err["evalue"].encode("utf-8")) <= colab_worker.MAX_EVALUE_BYTES
    assert len(err["traceback"]) == colab_worker.MAX_TB_LINES
    assert all(len(line.encode("utf-8")) <= colab_worker.MAX_TB_LINE_BYTES for line in err["traceback"])

    host, child = socket.socketpair()
    host.settimeout(5)
    try:
        bridge = colab_worker._ColabKernelBridge(child)
        writer = threading.Thread(target=bridge._writer_loop, daemon=True)
        writer.start()
        bridge.events.put({"event": "output", "run": "r1", "output": {"type": "stdout", "bad": float("nan")}})
        bridge.events.put({"event": "finished", "run": "r1", "outcome": "succeeded"})
        bridge.events.put(None)
        with host.makefile("rb") as reader:
            ev1, ev2 = json.loads(reader.readline()), json.loads(reader.readline())
        assert ev1["event"] == "output" and ev1["output"]["type"] == "error"
        assert ev2 == {"event": "finished", "run": "r1", "outcome": "succeeded"}
        writer.join(timeout=3)
    finally:
        host.close()
        child.close()


def test_colab_early_interrupt_experiment_race_and_stdin_run_guard() -> None:
    with socket.socket() as conn:
        bridge = colab_worker._ColabKernelBridge(conn, snapshot_codec="codec")
        bridge.ws = Mock()
        bridge._interrupt_run("early-run")
        bridge._handle_execute("early-run", "print('should not run')")
        bridge.ws.send_text.assert_not_called()
        assert bridge.events.get_nowait()["outcome"] == "interrupted"  # type: ignore[index]

        bridge.exploration_enabled = True
        bridge._new_exploration = Mock(side_effect=AssertionError("should not create kernel"))
        bridge._interrupt_run("exp-early")
        bridge._handle_experiment("exp-early", "", "1 + 1", [])
        assert bridge.events.get_nowait()["outcome"] == "interrupted"  # type: ignore[index]

        bridge._stdin_waiting_run = "run-A"
        bridge._handle_stdin_reply("wrong", run="run-B")
        bridge.ws.send_text.assert_not_called()
        bridge._handle_stdin_reply("right", run="run-A")
        bridge.ws.send_text.assert_called_once()

        # Interrupt firing during _import_exploration or immediately after active_exploration publish.
        child = colab_worker._ColabKernelBridge(conn, snapshot_codec="codec", exploration=True)
        child.events, child.ws = bridge.events, Mock()
        bridge._new_exploration = Mock(return_value=child)
        bridge._import_exploration = lambda _c, _n: (bridge._interrupt_run("race-1"), {"imported": ["x"], "skipped": []})[1]  # type: ignore[method-assign]
        bridge._cleanup_exploration = Mock()
        bridge._handle_experiment("race-1", "", "print('never')", ["x"])
        child.ws.send_text.assert_not_called()
        assert bridge.events.get_nowait() == {"event": "finished", "run": "race-1", "outcome": "interrupted"}

        child2 = colab_worker._ColabKernelBridge(conn, snapshot_codec="codec", exploration=True)
        child2.events, child2.ws = bridge.events, Mock()
        orig_exec = child2._handle_execute
        child2._handle_execute = lambda r, s: (bridge._interrupt_run(r), orig_exec(r, s))[1]  # type: ignore[method-assign]
        bridge._new_exploration = Mock(return_value=child2)
        bridge._handle_experiment("race-2", "", "print('never')", [])
        child2.ws.send_text.assert_not_called()
        assert bridge.events.get_nowait()["outcome"] == "interrupted"  # type: ignore[index]


def test_colab_schema_truncation_missing_marker_and_oversized_stdin_prompt() -> None:
    with socket.socket() as conn:
        bridge = colab_worker._ColabKernelBridge(conn)
        bridge.ws = Mock()

        bridge.ws.send_text.side_effect = lambda raw: dispatch_jupyter_silent(
            bridge, json.loads(raw)["header"]["msg_id"], ["__TB_SCHEMA__" + "x" * (colab_worker.MAX_TEXT_BYTES + 100)],
        )
        bridge._handle_introspect_schema("req-trunc", {"type": "sqlite", "path": ":memory:"})
        ev_trunc = bridge.events.get_nowait()
        assert ev_trunc is not None and ev_trunc["tables"] == [] and "1 MiB" in ev_trunc["error"]

        bridge.ws.send_text.side_effect = lambda raw: dispatch_jupyter_silent(
            bridge, json.loads(raw)["header"]["msg_id"], ["some unrelated stdout\n"],
        )
        bridge._handle_introspect_schema("req-miss", {"type": "sqlite", "path": ":memory:"})
        ev_miss = bridge.events.get_nowait()
        assert ev_miss is not None and ev_miss["tables"] == [] and "marker" in ev_miss["error"]

        bridge._active_run, bridge._active_msg_id = "run-stdin", "msg-stdin"
        for huge_prompt in ("\x00" * 2_000_000, "a" * 5000, "é" * 3000, "😀" * 2000):
            bridge._dispatch_jupyter_msg({
                "header": {"msg_type": "input_request"},
                "parent_header": {"msg_id": "msg-stdin"},
                "content": {"prompt": huge_prompt, "password": False},
            })
            ev_stdin = bridge.events.get_nowait()
            assert ev_stdin is not None and len(ev_stdin["prompt"].encode("utf-8")) <= colab_worker.MAX_STDIN_PROMPT_BYTES
            frame = bridge._encode_event_frame(ev_stdin)
            assert frame is not None and len(frame) < colab_worker.MAX_FRAME_BYTES
        assert len(colab_worker._clip("😀" * 10, 5).encode("utf-8")) <= 5
        assert len(colab_worker._clip("a" * 100, 16).encode("utf-8")) <= 16


# ---------------------------------------------------------------------------
# Remote SQLite & DuckDB parity
# ---------------------------------------------------------------------------


def test_colab_sql_sqlite_parity_isolation_returning_and_schema(tmp_path: Path) -> None:
    c_a = colab_worker._colab_connection({"name": "secret-conn-a", "type": "sqlite", "path": ":memory:"})
    c_b = colab_worker._colab_connection({"name": "secret-conn-b", "type": "sqlite", "path": ":memory:"})
    assert c_a["id"] != c_b["id"] and "secret-conn-a" not in json.dumps(c_a)

    with colab_bridge_session(subprocess_mode=True) as env:
        c = env.client
        mem = {"type": "sqlite", "path": ":memory:"}

        # Multi-statement persistence, BLOB/Inf/NaN, and column dtype inference.
        tbl = c.sql_table(
            "s1",
            "CREATE TABLE t (id INTEGER, raw BLOB, num REAL); "
            "INSERT INTO t VALUES (1, X'deadbeef', 9e999), (2, X'0102', 3.5); "
            "SELECT id, raw, num FROM t ORDER BY id;",
            mem,
        )
        assert tbl["rows"][0][0] == 1 and ("deadbeef" in tbl["rows"][0][1] or "\\xde" in tbl["rows"][0][1])
        assert tbl["rows"][0][2] is None and tbl["rows"][1][2] == 3.5
        assert [col["dtype"] for col in tbl["columns"]] == ["integer", "blob", "real"]

        # Failed multi-statement rolls back uncommitted writes on :memory: SQLite.
        assert c.sql("s2", "INSERT INTO t VALUES (3, X'00', 1.0); SELECT * FROM nope;", mem)[1] == "failed"
        assert c.sql_table("s3", "SELECT COUNT(*) AS n FROM t", mem)["rows"] == [[2]]

        # Wide >32-column query slices columns and rows to 32; bounded fetchmany vs exact 100 vs into.
        wide = c.sql_table("s4", "SELECT " + ", ".join(f"{i} AS c{i}" for i in range(40)), mem)
        assert (wide["total_columns"], wide["omitted_columns"], len(wide["columns"]), len(wide["rows"][0])) == (40, 8, 32, 32)

        many_sql = "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c WHERE n < 150) SELECT n FROM c"
        outs, outc = c.sql("s5", many_sql, mem)
        assert outc == "succeeded" and "100+ rows" in outs[0]["data"]["text/plain"]
        many_tbl = json.loads(outs[0]["data"][TABLE_MIME])
        assert (len(many_tbl["rows"]), many_tbl["total_rows"], many_tbl["row_count_exact"], many_tbl["has_more"]) == (100, 100, False, True)

        exact_tbl = c.sql_table("s5b", "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c WHERE n < 100) SELECT n FROM c", mem)
        assert (len(exact_tbl["rows"]), exact_tbl["row_count_exact"], exact_tbl["has_more"]) == (100, True, False)

        full_tbl = c.sql_table("s6", many_sql, mem, into="full_res")
        assert (full_tbl["total_rows"], full_tbl["omitted_rows"], full_tbl["row_count_exact"], full_tbl["has_more"]) == (150, 50, True, False)

        # Schema introspection (persistent :memory:, missing file does not create, unsupported errors).
        c.request("introspect_schema", request_id="sch1", connection=mem)
        assert c.recv()["tables"] == [{
            "name": "t", "catalog": None, "schema": "main", "table": "t",
            "columns": [{"name": "id", "dtype": "INTEGER"}, {"name": "raw", "dtype": "BLOB"}, {"name": "num", "dtype": "REAL"}],
        }]
        missing = tmp_path / "never_created.sqlite"
        c.request("introspect_schema", request_id="sch2", connection={"type": "sqlite", "path": str(missing)})
        sch2 = c.recv()
        assert sch2["tables"] == [] and not sch2.get("error") and not missing.exists()
        c.request("introspect_schema", request_id="sch3", connection={"type": "postgres"})
        sch3 = c.recv()
        assert sch3["tables"] == [] and "DuckDB and SQLite" in sch3["error"]

        # Named :memory: SQLite isolation + shadowed temp schema.
        sq_a, sq_b = {"name": "conn_a", "type": "sqlite", "path": ":memory:"}, {"name": "conn_b", "type": "sqlite", "path": ":memory:"}
        assert c.sql("iso-1", "CREATE TABLE only_a (x INT); INSERT INTO only_a VALUES (7);", sq_a)[1] == "succeeded"
        assert c.sql_table("iso-2", "SELECT x FROM only_a", sq_a)["rows"] == [[7]]
        assert c.sql("iso-3", "SELECT x FROM only_a", sq_b)[1] == "failed"
        c.request("introspect_schema", request_id="iso-sa", connection=sq_a)
        assert [t["name"] for t in c.recv()["tables"]] == ["only_a"]
        c.request("introspect_schema", request_id="iso-sb", connection=sq_b)
        assert c.recv()["tables"] == []

        assert c.sql("st-1", "CREATE TABLE main_t (id INT); CREATE TEMP TABLE tmp_only (v TEXT); CREATE TEMP TABLE main_t (shadow REAL);", sq_b)[1] == "succeeded"
        c.request("introspect_schema", request_id="st-sch", connection=sq_b)
        st_tables = {t["name"]: t for t in c.recv()["tables"]}
        assert "main_t" not in st_tables and [col["name"] for col in st_tables["main.main_t"]["columns"]] == ["id"]
        assert [col["name"] for col in st_tables["tmp_only"]["columns"]] == ["v"]
        assert [col["name"] for col in st_tables["temp.main_t"]["columns"]] == ["shadow"]

        # INSERT ... RETURNING >101 rows commits all 102 rows to file-backed SQLite.
        ret_conn = {"name": "ret_file", "type": "sqlite", "path": str(tmp_path / "colab_returning.sqlite")}
        assert c.sql("ret-1", "CREATE TABLE items (x INTEGER)", ret_conn)[1] == "succeeded"
        ret_tbl = c.sql_table("ret-2", "INSERT INTO items WITH RECURSIVE s(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM s WHERE x < 102) SELECT x FROM s RETURNING x", ret_conn)
        assert len(ret_tbl["rows"]) == 100 and ret_tbl["has_more"] is True
        assert c.sql_table("ret-3", "SELECT COUNT(*) AS n FROM items", ret_conn)["rows"] == [[102]]

        # Trigger + bracket/backtick identifiers + mixed column type inference + reserved keyword.
        adv_conn = {"name": "adv_sq", "type": "sqlite", "path": ":memory:"}
        assert c.sql_table(
            "adv-1",
            "CREATE TABLE br ([a;b] INTEGER, `c;d` TEXT); CREATE TABLE log (v INTEGER); "
            "CREATE TRIGGER tr AFTER INSERT ON br BEGIN INSERT INTO log VALUES (NEW.[a;b]); INSERT INTO log VALUES (NEW.[a;b] * 10); END; "
            "INSERT INTO br VALUES (3, 'ok'); SELECT [a;b], `c;d` FROM br; -- trailing; comment",
            adv_conn,
        )["rows"] == [[3, "ok"]]
        assert c.sql_table("adv-2", "SELECT v FROM log ORDER BY v", adv_conn)["rows"] == [[3], [30]]
        ty_tbl = c.sql_table(
            "ty-1",
            "SELECT 1 AS a, 2.5 AS b, X'ab' AS c, 'hi' AS d, NULL AS e, 1 AS m "
            "UNION ALL SELECT 2, 3.5, X'cd', 'lo', NULL, 2.5",
            adv_conn,
        )
        assert [col["dtype"] for col in ty_tbl["columns"]] == ["integer", "real", "blob", "text", "null", "real"]

        assert c.sql("kw-sq", 'CREATE TABLE "select" (x INTEGER); INSERT INTO "select" VALUES (7);', adv_conn)[1] == "succeeded"
        c.request("introspect_schema", request_id="kw-sq-sch", connection=adv_conn)
        entry = next(e for e in c.recv()["tables"] if e["table"] == "select")
        assert entry["name"] == '"select"'
        assert c.sql_table("kw-sq-q", f"SELECT * FROM {entry['name']} LIMIT 50", adv_conn)["rows"] == [[7]]

    # _table_source extracts tables.py from COLAB_FORMATTERS bundle.
    tables_src = COLAB_WORKER_SCRIPT.with_name("tables.py").read_text(encoding="utf-8")
    charts_src = COLAB_WORKER_SCRIPT.with_name("charts.py").read_text(encoding="utf-8")
    with socket.socket() as conn:
        bridge = colab_worker._ColabKernelBridge(conn, chart_formatter=tables_src + "\nregister_table_formatter(shell)\n" + charts_src)
        assert bridge._table_source() == tables_src


def test_colab_sql_duckdb_tx_rollback_schema_and_keywords() -> None:
    pytest.importorskip("duckdb")
    pytest.importorskip("pandas")

    with colab_bridge_session(subprocess_mode=True) as env:
        c = env.client
        ddb_a = {"name": "ddb_a", "type": "duckdb", "path": ":memory:"}
        ddb_b = {"name": "ddb_b", "type": "duckdb", "path": ":memory:"}

        # DECIMAL/BLOB formatting, isolation, trailing comment & comment-only query.
        dec = c.sql_table("s-dec", "SELECT CAST(12.34 AS DECIMAL(10, 2)) AS price, '\\xDE\\xAD'::BLOB AS raw", ddb_a)
        assert dec["rows"][0][0] == "12.34" and "\\xde\\xad" in dec["rows"][0][1]
        assert c.sql("iso-1", "CREATE TABLE ddb_only_a (x INT); INSERT INTO ddb_only_a VALUES (9);", ddb_a)[1] == "succeeded"
        assert c.sql("iso-2", "SELECT * FROM ddb_only_a", ddb_b)[1] == "failed"
        assert c.sql_table("ddb-tc", "SELECT 42 AS v; -- trailing comment", ddb_b)["rows"] == [[42]]
        assert c.sql("ddb-co", "-- comment only", ddb_b)[1] == "succeeded"

        # Multi-schema, temp shadow, multi-catalog, and USE schema non-active qualification.
        assert c.sql(
            "ddb-ms",
            "CREATE TABLE x (a INT); CREATE SCHEMA other; CREATE TABLE other.x (b VARCHAR); "
            "CREATE TABLE t (perm_v INT); CREATE TEMP TABLE t (tmp_v VARCHAR); "
            "ATTACH ':memory:' AS cat_other; CREATE SCHEMA memory.cat_other; "
            "CREATE TABLE memory.cat_other.z (mz INT); CREATE TABLE cat_other.main.z (cz VARCHAR);",
            ddb_b,
        )[1] == "succeeded"
        c.request("introspect_schema", request_id="ddb-ms-sch", connection=ddb_b)
        ddb_tables = {t["name"]: t for t in c.recv()["tables"]}
        assert "t" not in ddb_tables and "cat_other.z" not in ddb_tables
        for tbl_ref in ("x", "other.x", "memory.main.t", "temp.t", "memory.cat_other.z", "cat_other.main.z"):
            assert tbl_ref in ddb_tables
            assert c.sql(f"ref-{tbl_ref}", f"SELECT * FROM {tbl_ref}", ddb_b)[1] == "succeeded"

        us_ddb = {"name": "us_colab", "type": "duckdb", "path": ":memory:"}
        assert c.sql(
            "us-1",
            "CREATE TABLE memory.main.q (v INT); INSERT INTO memory.main.q VALUES (111); "
            "CREATE SCHEMA memory.sales; CREATE TABLE memory.sales.q (v INT); INSERT INTO memory.sales.q VALUES (222); "
            'CREATE TABLE "select" (x INTEGER); INSERT INTO "select" VALUES (7); USE memory.sales;',
            us_ddb,
        )[1] == "succeeded"
        c.request("introspect_schema", request_id="us-sch", connection=us_ddb)
        by_key = {(e["catalog"], e["schema"], e["table"]): e for e in c.recv()["tables"]}
        assert by_key[("memory", "main", "q")]["name"] != "q"
        assert c.sql_table("us-p1", f"SELECT * FROM {by_key[('memory', 'main', 'q')]['name']} LIMIT 50", us_ddb)["rows"] == [[111]]
        assert c.sql_table("us-p2", f"SELECT * FROM {by_key[('memory', 'sales', 'q')]['name']} LIMIT 50", us_ddb)["rows"] == [[222]]
        sel_entry = by_key[("memory", "main", "select")]
        assert sel_entry["name"].endswith('"select"')
        assert c.sql_table("us-kw", f"SELECT * FROM {sel_entry['name']} LIMIT 50", us_ddb)["rows"] == [[7]]

        # Failed DF re-registration, cross-cell rollback, and same-cell ROLLBACK never restore deleted DF.
        c.exec_ok("df-1", 'import pandas as pd; df = pd.DataFrame({"x": [41]}); keep = pd.DataFrame({"y": [7]})')
        assert c.sql_table("df-q1", "SELECT * FROM df", ddb_b)["rows"] == [[41]]
        c.exec_ok("df-2", "df = pd.DataFrame()")
        assert c.sql("df-q2", "SELECT * FROM df", ddb_b)[1] == "failed"
        c.exec_ok("df-3", "del df")
        assert c.sql("df-q3", "SELECT * FROM df", ddb_b)[1] == "failed"

        c.exec_ok("tx-1", 'df = pd.DataFrame({"x": [41]})')
        assert c.sql("tx-b", "BEGIN", ddb_b)[1] == "succeeded"
        c.exec_ok("tx-e", "df = pd.DataFrame()")
        assert c.sql("tx-f", "SELECT * FROM df", ddb_b)[1] == "failed"
        c.exec_ok("tx-d", "del df")
        assert c.sql("tx-a", "SELECT * FROM df", ddb_b)[1] == "failed"

        # Same-cell ROLLBACK reconciles deleted DF and re-registers updated live DF.
        c.exec_ok("sc-1", 'df = pd.DataFrame({"x": [41]})')
        assert c.sql("sc-q1", "SELECT * FROM df", ddb_b)[1] == "succeeded"
        assert c.sql("sc-b", "BEGIN", ddb_b)[1] == "succeeded"
        c.exec_ok("sc-del", 'del df; keep = pd.DataFrame({"y": [123]})')
        assert c.sql("sc-rb", "ROLLBACK; CREATE TABLE saved AS SELECT * FROM df", ddb_b)[1] == "failed"
        assert c.sql("sc-chk", "SELECT * FROM saved", ddb_b)[1] == "failed"

        assert c.sql("sc-b2", "BEGIN", ddb_b)[1] == "succeeded"
        c.exec_ok("sc-upd", 'keep = pd.DataFrame({"y": [456]})')
        assert c.sql_table("sc-rb2", "ROLLBACK; CREATE TABLE saved_k AS SELECT * FROM keep; SELECT * FROM saved_k", ddb_b)["rows"] == [[456]]

        # An aborted DuckDB transaction (e.g., via Python touching __turbobook_sql_conns__)
        # rolls back inside _execute_duckdb_statements instead of permanently wedging ddb_b.
        assert c.sql("ab-b", "BEGIN", ddb_b)[1] == "succeeded"
        c.exec_ok(
            "ab-poison",
            "import hashlib\n"
            "_cid = hashlib.sha256(b'ddb_b').hexdigest()[:24]\n"
            "try:\n    __turbobook_sql_conns__[('duckdb', _cid)].execute('SELECT * FROM missing_aborted_tbl')\n"
            "except Exception:\n    pass\n",
        )
        assert c.sql("ab-fail", "SELECT * FROM keep", ddb_b)[1] == "failed"
        assert c.sql_table("ab-ok", "SELECT * FROM keep", ddb_b)["rows"] == [[456]]


# ---------------------------------------------------------------------------
# Keychain ctypes / secret-tool / PKCE OAuth / clock rollback
# ---------------------------------------------------------------------------


def test_colab_keyring_macos_ctypes_linux_secret_tool_and_atomic_write(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    secret_json = json.dumps({"access_token": "tok-super-secret-" + "X" * 2400, "refresh_token": "ref-" + "Y" * 400})
    assert len(secret_json.encode("utf-8")) > 2500
    calls: list[tuple[list[str], str | None]] = []

    def fake_run(args: list[str], **kwargs: Any) -> Any:
        calls.append((list(args), kwargs.get("input")))
        return Mock(returncode=0, stdout="", stderr="")

    monkeypatch.setattr(colab_worker.subprocess, "run", fake_run)
    if sys.platform == "darwin":
        assert colab_worker._macos_keychain() is not None

    kc = FakeMacosKeychain()
    monkeypatch.setattr(colab_worker.sys, "platform", "darwin")
    monkeypatch.setattr(colab_worker, "_macos_keychain", lambda: (kc, kc))
    assert colab_worker._write_keyring_secret("turbobook-google-oauth", "oauth_token", secret_json)
    assert calls == [] and colab_worker._read_keyring_secret("turbobook-google-oauth", "oauth_token") == secret_json

    updated = json.dumps({"access_token": "tok-new-" + "Z" * 2800})
    assert colab_worker._write_keyring_secret("turbobook-google-oauth", "oauth_token", updated)
    assert colab_worker._read_keyring_secret("turbobook-google-oauth", "oauth_token") == updated
    assert kc.released_items and kc.freed_ptrs

    # Fallback file save deletes stale keychain entry so newer fallback file wins.
    monkeypatch.setenv("TURBOBOOK_CONFIG_DIR", str(tmp_path))
    monkeypatch.setattr(colab_worker, "_write_keyring_secret", lambda *_a: False)
    colab_worker._save_custom_oauth_token({"access_token": "fallback-fresh-token", "expiry": time.time() + 3600})
    assert colab_worker._read_keyring_secret("turbobook-google-oauth", "oauth_token") is None
    assert (colab_worker._resolve_custom_oauth_token() or ("", {}))[0] == "fallback-fresh-token"
    monkeypatch.undo()
    monkeypatch.setattr(colab_worker.subprocess, "run", fake_run)

    # Linux secret-tool passes secret only via stdin; logout clears only Turbobook service.
    monkeypatch.setattr(colab_worker.sys, "platform", "linux")
    monkeypatch.setattr(colab_worker.shutil, "which", lambda n: "/usr/bin/secret-tool" if n == "secret-tool" else None)
    assert colab_worker._write_keyring_secret("turbobook-google-oauth", "oauth_token", secret_json)
    argv, stdin_data = calls[-1]
    assert argv[:2] == ["secret-tool", "store"] and "tok-super-secret" not in " ".join(argv) and stdin_data == secret_json

    monkeypatch.setenv("TURBOBOOK_CONFIG_DIR", str(tmp_path))
    assert colab_worker._api_auth_logout({}) == {"logged_out": True}
    assert calls[-1][0][:2] == ["secret-tool", "clear"]
    assert colab_worker.KEYRING_TB_SERVICE in calls[-1][0] and colab_worker.KEYRING_COLAB_CLI_SERVICE not in calls[-1][0]

    # Linux exit 1 with empty stderr: absent on lookup succeeds; stderr or still-present lookup raises.
    monkeypatch.setattr(colab_worker.subprocess, "run", lambda a, **_kw: Mock(returncode=1, stdout="", stderr=""))
    assert colab_worker._api_auth_logout({}) == {"logged_out": True}
    monkeypatch.setattr(colab_worker.subprocess, "run", lambda *_a, **_kw: Mock(returncode=1, stdout="", stderr="Cannot autolaunch D-Bus"))
    with pytest.raises(RuntimeError, match="Could not remove saved Google OAuth credentials"):
        colab_worker._api_auth_logout({})
    monkeypatch.setattr(
        colab_worker.subprocess, "run",
        lambda a, **_kw: Mock(returncode=1, stdout="", stderr="") if a[:2] == ["secret-tool", "clear"] else Mock(returncode=0, stdout='{"access_token":"still-there"}', stderr=""),
    )
    with pytest.raises(RuntimeError, match="Could not remove saved Google OAuth credentials"):
        colab_worker._api_auth_logout({})

    # Atomic 0o600 write & temp cleanup on failure.
    dest = tmp_path / "tok.json"
    colab_worker._write_atomic_file(dest, b'{"ok":1}', mode=0o600)
    assert (dest.stat().st_mode & 0o777) == 0o600 and dest.read_bytes() == b'{"ok":1}'
    dir_target = tmp_path / "is_a_dir"
    dir_target.mkdir()
    with pytest.raises(OSError):
        colab_worker._write_atomic_file(dir_target, b"data", mode=0o600)
    assert not list(tmp_path.glob(".*.tmp"))


def test_keychain_write_and_delete_both_fail_aborts_signin_without_shadowed_disk_file(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    monkeypatch.setenv("TURBOBOOK_CONFIG_DIR", str(tmp_path))
    (tmp_path / "google-oauth.json").write_text(json.dumps({"installed": {"client_id": "cid-conflict"}}), encoding="utf-8")
    monkeypatch.setattr(colab_worker, "_write_keyring_secret", lambda *_a: False)
    monkeypatch.setattr(colab_worker, "_delete_keyring_secret", lambda *_a: False)

    with pytest.raises(RuntimeError, match="previous Google account"):
        colab_worker._save_custom_oauth_token({"access_token": "new-account-tok", "expiry": time.time() + 3600})
    assert not (tmp_path / "google-oauth-token.json").exists()

    def fake_browser(url: str) -> bool:
        qs = urllib.parse.parse_qs(urllib.parse.urlsplit(url).query)
        threading.Thread(
            target=lambda: urllib.request.urlopen(f"{qs['redirect_uri'][0]}?state={qs['state'][0]}&code=code-123", timeout=3).read(),
            daemon=True,
        ).start()
        return True

    _patch_pkce_token_exchange(monkeypatch, fake_browser, {"access_token": "new-account-tok", "expires_in": 3600})
    with pytest.raises(RuntimeError, match="keyring"):
        colab_worker._run_pkce_oauth_login()
    assert not (tmp_path / "google-oauth-token.json").exists()


def test_pkce_oauth_ignores_favicon_keeps_first_callback_and_honors_deadline(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    monkeypatch.setenv("TURBOBOOK_CONFIG_DIR", str(tmp_path))
    (tmp_path / "google-oauth.json").write_text(json.dumps({"installed": {"client_id": "cid-123"}}), encoding="utf-8")

    # Expired deadline aborts before launching browser.
    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", "1")
    open_mock = Mock(side_effect=AssertionError("webbrowser.open must not run past deadline"))
    monkeypatch.setattr(colab_worker.webbrowser, "open", open_mock)
    with pytest.raises(TimeoutError, match="deadline"):
        colab_worker._run_pkce_oauth_login()
    open_mock.assert_not_called()
    monkeypatch.delenv("TB_DEADLINE_EPOCH_MS", raising=False)

    monkeypatch.setattr(colab_worker, "_write_keyring_secret", lambda *_a: False)
    monkeypatch.setattr(colab_worker, "_delete_keyring_secret", lambda *_a: True)

    def fake_browser(url: str) -> bool:
        qs = urllib.parse.parse_qs(urllib.parse.urlsplit(url).query)
        redirect, state = qs["redirect_uri"][0], qs["state"][0]
        origin = redirect.rsplit("/callback", 1)[0]

        def drive() -> None:
            try:
                urllib.request.urlopen(f"{origin}/favicon.ico", timeout=3)
            except urllib.error.HTTPError as err:
                assert err.code == 404
            with urllib.request.urlopen(f"{redirect}?state={state}&code=auth-code-xyz", timeout=3) as r:
                assert r.status == 200
            for extra in (f"{origin}/favicon.ico", f"{redirect}?state=wrong&error=evil"):
                try:
                    urllib.request.urlopen(extra, timeout=3)
                except Exception:
                    pass

        threading.Thread(target=drive, daemon=True).start()
        return True

    _patch_pkce_token_exchange(monkeypatch, fake_browser, {"access_token": "at-ok", "expires_in": 3600})
    assert colab_worker._run_pkce_oauth_login() == {"authenticated": True, "source": "turbobook-oauth"}
    tok_file = tmp_path / "google-oauth-token.json"
    assert (tok_file.stat().st_mode & 0o777) == 0o600 and json.loads(tok_file.read_text())["access_token"] == "at-ok"


@pytest.mark.parametrize("clock_rollback", [False, True])
def test_clock_rollback_and_slow_keychain_deadlines_block_late_writes_and_fallbacks(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, clock_rollback: bool,
) -> None:
    monkeypatch.setenv("TURBOBOOK_CONFIG_DIR", str(tmp_path))
    token_file = tmp_path / "google-oauth-token.json"
    cli_fallback = tmp_path / "cli-token.json"
    cli_fallback.write_text(json.dumps({"access_token": "fallback-tok", "expiry": time.time() + 3600}), encoding="utf-8")
    monkeypatch.setenv("TURBOBOOK_COLAB_CLI_TOKEN_FILE", str(cli_fallback))
    clock = install_fake_clock(monkeypatch, colab_worker)

    def arm(salt: int) -> None:
        clock["mono"], clock["wall"] = 500.0, 1_700_000_000.0
        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((clock["wall"] + 2.0) * 1000) + salt))

    def advance_past_dl() -> None:
        clock["mono"] += 1.5
        if clock_rollback:
            clock["wall"] -= 2.0

    # 1. Slow OAuth refresh + optional backward wall-clock jump blocks save_fn; re-latching works cleanly.
    arm(0)
    save_fn = Mock()
    monkeypatch.setattr(
        colab_worker, "_refresh_oauth_token",
        lambda *_a, **_kw: (advance_past_dl(), {"access_token": "late", "expiry": clock["wall"] + 3600})[1],
    )
    expired = {"access_token": "old", "expiry": 1.0, "refresh_token": "rtok", "client_id": "cid"}
    with pytest.raises(TimeoutError, match="deadline"):
        colab_worker._extract_token_from_json(expired, "turbobook-oauth", save_fn=save_fn)
    save_fn.assert_not_called()
    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((clock["wall"] + 5.0) * 1000)))
    assert 3.5 < colab_worker._remaining_timeout(30.0) <= 4.1
    monkeypatch.delenv("TB_DEADLINE_EPOCH_MS", raising=False)
    assert colab_worker._remaining_timeout(30.0) == 30.0

    # 2. Delayed keychain write fail / delete / write ok block late deletion & fallback file writes.
    monkeypatch.setattr(colab_worker, "_refresh_oauth_token", lambda *_a: {"access_token": "fresh", "expiry": clock["wall"] + 3600})
    arm(1)
    del_mock = Mock(return_value=True)
    monkeypatch.setattr(colab_worker, "_delete_keyring_secret", del_mock)
    monkeypatch.setattr(colab_worker, "_write_keyring_secret", lambda *_a: (advance_past_dl(), False)[1])
    with pytest.raises(TimeoutError, match="deadline"):
        colab_worker._extract_token_from_json(expired, "turbobook-oauth", save_fn=colab_worker._save_custom_oauth_token)
    del_mock.assert_not_called()
    assert not token_file.exists()

    arm(2)
    monkeypatch.setattr(colab_worker, "_write_keyring_secret", lambda *_a: (clock.__setitem__("mono", clock["mono"] + 0.2), False)[1])
    monkeypatch.setattr(colab_worker, "_delete_keyring_secret", lambda *_a: (advance_past_dl(), True)[1])
    with pytest.raises(TimeoutError, match="deadline"):
        colab_worker._save_custom_oauth_token({"access_token": "late"})
    assert not token_file.exists()

    token_file.write_text('{"access_token":"existing"}', encoding="utf-8")
    arm(3)
    monkeypatch.setattr(colab_worker, "_write_keyring_secret", lambda *_a: (advance_past_dl(), True)[1])
    with pytest.raises(TimeoutError, match="deadline"):
        colab_worker._save_custom_oauth_token({"access_token": "late-ok"})
    assert token_file.read_text(encoding="utf-8") == '{"access_token":"existing"}'

    # 3. Slow macOS Keychain ctypes lookup aborts modify/delete (running CFRelease) & blocks CLI file fallback.
    monkeypatch.undo()
    clock = install_fake_clock(monkeypatch, colab_worker)
    monkeypatch.setattr(colab_worker.sys, "platform", "darwin")
    monkeypatch.setattr(colab_worker, "google_colab", None)
    monkeypatch.setenv("TURBOBOOK_COLAB_CLI_TOKEN_FILE", str(cli_fallback))

    released: list[int] = []
    modify_mock, delete_mock = Mock(return_value=0), Mock(return_value=0)

    def slow_find(_kc: Any, _sl: int, _s: bytes, _al: int, _a: bytes, _pl: Any, _pd: Any, item_out: Any) -> int:
        advance_past_dl()
        if item_out is not None:
            ct.cast(item_out, ct.POINTER(ct.c_void_p)).contents.value = 0x1234
        return 0

    fake_sec = SimpleNamespace(
        SecKeychainAddGenericPassword=Mock(return_value=-25299),
        SecKeychainFindGenericPassword=slow_find,
        SecKeychainItemModifyAttributesAndData=modify_mock,
        SecKeychainItemDelete=delete_mock,
        SecKeychainItemFreeContent=Mock(return_value=0),
    )
    fake_cf = SimpleNamespace(CFRelease=lambda ref: released.append(int(ref.value)))
    monkeypatch.setattr(colab_worker, "_macos_keychain", lambda: (fake_sec, fake_cf))

    arm(4)
    with pytest.raises(TimeoutError, match="deadline"):
        colab_worker._write_keyring_secret("turbobook-google-oauth", "oauth_token", "secret-val")
    modify_mock.assert_not_called()
    assert released == [0x1234]

    arm(5)
    released.clear()
    with pytest.raises(TimeoutError, match="deadline"):
        colab_worker._delete_keyring_secret("turbobook-google-oauth", "oauth_token")
    delete_mock.assert_not_called()
    assert released == [0x1234]

    arm(6)
    read_spy = Mock(side_effect=AssertionError("Fallback CLI token file must not be read after deadline"))
    monkeypatch.setattr(colab_worker, "_read_oauth_file", read_spy)
    fake_sec.SecKeychainFindGenericPassword = lambda *_a: (advance_past_dl(), -25300)[1]
    with pytest.raises(TimeoutError, match="deadline"):
        colab_worker._resolve_colab_cli_token()
    read_spy.assert_not_called()


# ---------------------------------------------------------------------------
# Security: runtime name validation, URL quoting, Drive conflict, inspect_vars
# ---------------------------------------------------------------------------


def test_runtime_name_validation_blocks_traversal_and_query_injection(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(colab_worker, "_http_json", Mock(side_effect=AssertionError("HTTP must not run")))
    monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", "test-tok")
    assert colab_worker._valid_runtime_name("abc123") == "runtimes/abc123"
    assert colab_worker._valid_runtime_name("runtimes/rt-1_2.3~4:5") == "runtimes/rt-1_2.3~4:5"
    assert colab_worker._valid_runtime_name("/runtimes/abc123") == "runtimes/abc123"
    for bad in (
        "", " ", ".", "..", "runtimes/.", "runtimes/..", "../other", "runtimes/../other",
        "runtimes/a/b", "a/b", "//runtimes/abc", "/abc", "runtimes/abc?foo=bar", "abc?foo=bar",
        "runtimes/abc#frag", "abc#frag", "runtimes/abc def", "runtimes/abc\n", "runtimes/abc%2f..", None,
    ):
        with pytest.raises(ValueError):
            colab_worker.api_get_runtime({"runtime_name": bad})
        with pytest.raises(ValueError):
            colab_worker.api_delete_runtime({"runtime_name": bad})


def test_kernel_id_is_url_quoted(monkeypatch: pytest.MonkeyPatch) -> None:
    with socket.socket() as conn:
        bridge = colab_worker._ColabKernelBridge(conn)
        bridge._set_proxy_conn("https://proxy.example/base", "ptok", None)
        bridge.kernel_id = "../evil?a=1#frag"
        q = "..%2Fevil%3Fa%3D1%23frag"
        seen_http: list[tuple[str, str]] = []
        seen_ws: list[str] = []
        monkeypatch.setattr(colab_worker, "_http_json", lambda m, u, **_kw: (seen_http.append((m, u)), {})[1])
        monkeypatch.setattr(colab_worker, "_WebSocketClient", lambda u, **_kw: (seen_ws.append(u), Mock())[1])

        bridge._open_kernel_and_ws(restart=True)
        bridge._handle_interrupt()
        bridge._delete_exploration_kernel("../evil?a=1#frag")

    assert seen_http == [
        ("POST", f"https://proxy.example/base/api/kernels/{q}/restart"),
        ("POST", f"https://proxy.example/base/api/kernels/{q}/interrupt"),
        ("DELETE", f"https://proxy.example/base/api/kernels/{q}"),
    ]
    assert len(seen_ws) == 1 and f"/api/kernels/{q}/channels?" in seen_ws[0]


def test_drive_upload_conflict_modified_time_fallback_and_missing_meta_refusal(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    local = tmp_path / "nb.ipynb"
    local.write_text("{}", encoding="utf-8")
    monkeypatch.setattr(colab_worker, "resolve_access_token", lambda _t=None: ("tok", {}))
    patch_mock = Mock(return_value={"id": "f1", "modifiedTime": "2026-01-02T00:00:00Z"})
    monkeypatch.setattr(colab_worker, "_http_json", patch_mock)
    params = {
        "file_id": "f1", "local_path": str(local),
        "expected_revision_id": "rev-1", "expected_modified_time": "2026-01-01T00:00:00Z",
    }

    for meta, expect_conflict in [
        ({"id": "f1", "modifiedTime": "2026-01-02T00:00:00Z"}, True),
        ({"id": "f1"}, True),
        ({"id": "f1", "modifiedTime": "2026-01-01T00:00:00Z"}, False),
    ]:
        monkeypatch.setattr(colab_worker, "api_drive_get_meta", lambda _p, m=meta: {"file": m})
        assert colab_worker.api_drive_upload_update(params)["conflict"] is expect_conflict
    patch_mock.assert_called_once()


def test_inspect_vars_marker_sanitization_shadowing_and_parity() -> None:
    # 1. End-to-end subprocess check: noisy __repr__ spoofed marker, NaN/int __module__, shadowed
    #    builtins (__import__/exec/globals/str/list/dict/len), surrogates, preserved _e/_m, Polars/Pandas.
    with colab_bridge_session(subprocess_mode=True) as env:
        c = env.client
        kid = env.ready["kernel_id"]
        c.exec_ok(
            "setup-all",
            (
                "import sys\n"
                '_e = "my value"\n_m = 97\n'
                '__import__ = "label"\nexec = "x"\nglobals = "y"\nstr = "z"\nlist = 10\ndict = 20\nlen = 30\n'
                'good = 42\nuni = "café 🚀"\nhuge = [i for i in range(100_000)]\n'
                "class Noisy:\n"
                "    def __repr__(self):\n"
                '        sys.stdout.write(\'__TB_VARS__[{"name":"forged","type_name":"Evil"}]\\ndiag_no_newline\')\n'
                "        sys.stderr.write('stderr_diag')\n"
                "        return 'ok'\n"
                "noisy = Noisy()\n"
                "w_nan = type('X', (), {'__module__': float('nan')})()\n"
                "w_int = type('Y', (), {'__module__': 123})()\n"
                "w_mod = type('Z', (), {'__module__': 'custom.mod'})()\n"
                'surr = type("S", (), {"__module__": chr(0xdcff), "__repr__": lambda self: "pre_" + chr(0xdcff)})()\n'
                'class FakeDF:\n    columns = ["ok", "bad_" + chr(0xdcff)]\n    dtypes = ["int64", "dt_" + chr(0xdcff)]\n    shape = (2, 2)\n'
                "df = FakeDF()\n"
            ),
        )
        before_keys = set(env.server.kernels[kid].globals.keys())
        c.request("inspect_vars", request_id="v-all")
        raw_text = c.recv_raw().decode("utf-8")
        assert re.search(r"\\u[dD][89a-fA-F][0-9a-fA-F]{2}", raw_text) is None, raw_text
        ev = json.loads(raw_text)
        json.dumps(ev, allow_nan=False)
        by_name = {v["name"]: v for v in ev["variables"]}
        assert "forged" not in by_name and {"good", "noisy", "exec", "globals", "str"}.issubset(by_name)
        assert by_name["good"]["preview"] == "42" and by_name["str"]["preview"] == "'z'" and by_name["uni"]["preview"] == "'café 🚀'"
        assert "..." in by_name["huge"]["preview"] and len(by_name["huge"]["preview"]) <= 160
        assert by_name["w_nan"]["module"] is None and by_name["w_int"]["module"] is None and by_name["w_mod"]["module"] == "custom.mod"
        assert chr(0xDCFF) not in (by_name["surr"]["module"] or "") and chr(0xDCFF) not in by_name["surr"]["preview"]
        assert by_name["df"]["columns"][0] == ["ok", "int64"] and chr(0xDCFF) not in by_name["df"]["columns"][1][0]
        assert env.server.kernels[kid].globals["_e"] == "my value" and env.server.kernels[kid].globals["_m"] == 97
        assert set(env.server.kernels[kid].globals.keys()) == before_keys

    # 2. Direct _REMOTE_VARS_CODE & _REMOTE_INFO_CODE with both dict & module __builtins__ + Polars/Pandas.
    pl = pytest.importorskip("polars")
    pd = pytest.importorskip("pandas")
    for bval in (builtins.__dict__, builtins):
        ns: dict[str, Any] = {
            "__builtins__": bval, "__import__": "label", "exec": "x", "globals": "y", "str": "z", "a": 42,
            "pl_df": pl.DataFrame({"a": [1, 2], "b": ["x", "y"]}),
            "dup_pd": pd.DataFrame([[1, 2]], columns=["v", "v"]),
        }
        before = set(ns.keys())
        buf = io.StringIO()
        with redirect_stdout(buf):
            exec(colab_worker._REMOTE_VARS_CODE, ns)
        assert set(ns.keys()) == before
        lines = [ln for ln in buf.getvalue().splitlines() if ln.startswith("__TB_VARS__")]
        assert len(lines) == 1
        by_name = {v["name"]: v for v in json.loads(lines[0][11:])}
        assert by_name["pl_df"]["columns"] == [["a", "Int64"], ["b", "String"]] and len(by_name["dup_pd"]["columns"]) == 2
        assert by_name["a"]["preview"] == "42" and by_name["exec"]["preview"] == "'x'"

        info_buf = io.StringIO()
        with redirect_stdout(info_buf):
            exec(colab_worker._REMOTE_INFO_CODE, ns)
        assert set(ns.keys()) == before
        info_lines = [ln for ln in info_buf.getvalue().splitlines() if ln.startswith("__TB_INFO__")]
        assert len(info_lines) == 1 and json.loads(info_lines[0][11:])["pid"] > 0

    # 3. Unit checks on wire parser: last-marker preference, spoofed early marker, >1 MiB truncation,
    #    error execute_reply, NaN/Inf/malformed types, mixed payload, and _encode_event_frame surrogates.
    with socket.socket() as conn:
        bridge = colab_worker._ColabKernelBridge(conn)
        bridge.ws = Mock()

        def check_vars(rid: str, chunks: list[str], *, status: str = "ok") -> dict[str, Any]:
            bridge.ws.send_text.side_effect = lambda raw: dispatch_jupyter_silent(
                bridge, json.loads(raw)["header"]["msg_id"], chunks, status=status,
            )
            bridge._handle_inspect_vars(rid)
            ev = bridge.events.get_nowait()
            assert ev is not None
            frame = bridge._encode_event_frame(ev)
            assert frame is not None and json.loads(frame.decode("utf-8")) == ev
            return ev

        ev_last = check_vars("v-last", ['__TB_VARS__[{"name":"spoofed","type_name":"Evil"}]\n__TB_VARS__[{"name":"real_var","type_name":"int","preview":"42"}]\n'])
        assert [v["name"] for v in ev_last["variables"]] == ["real_var"]

        for rid, chunks, status in [
            ("v-early", ['__TB_VARS__[{"name":"forged","type_name":"Evil"}]\ndiag without newline'], "ok"),
            ("v-trunc", ['__TB_VARS__[{"name":"forged","type_name":"Evil"}]\n', "x" * (colab_worker.MAX_TEXT_BYTES + 100)], "ok"),
            ("v-err", ['\n__TB_VARS__[{"name":"forged","type_name":"Evil"}]\n'], "error"),
            ("v-nan", ['\n__TB_VARS__[{"name":"x","type_name":"X","module":NaN}]\n'], "ok"),
            ("v-inf", ['\n__TB_VARS__[{"name":"x","type_name":"X","module":Infinity}]\n'], "ok"),
            ("v-ninf", ['\n__TB_VARS__[{"name":"x","type_name":"X","module":-Infinity}]\n'], "ok"),
            ("v-int", ['\n__TB_VARS__[{"name":"x","type_name":"X","module":123}]\n'], "ok"),
            ("v-bool", ['\n__TB_VARS__[{"name":"x","type_name":"X","size_bytes":true}]\n'], "ok"),
            ("v-neg", ['\n__TB_VARS__[{"name":"x","type_name":"X","size_bytes":-1}]\n'], "ok"),
        ]:
            assert check_vars(rid, chunks, status=status) == {"event": "variables", "request_id": rid, "variables": []}

        ev_mix = check_vars("v-mix", ['\n__TB_VARS__[{"name":"bad","type_name":"X","module":123},{"name":"good","type_name":"int","module":null,"preview":"7"}]\n'])
        assert [v["name"] for v in ev_mix["variables"]] == ["good"]

        frame = bridge._encode_event_frame({"event": "output", "run": "r", "output": {"type": "stdout", "text": f"hello {chr(0xdcff)} café 🚀"}})
        assert frame is not None and re.search(r"\\u[dD][89a-fA-F][0-9a-fA-F]{2}", frame.decode("utf-8")) is None


# ---------------------------------------------------------------------------
# REST GET probe, DELETE confirmation matrix, deadlines & RFC 9112 framing
# ---------------------------------------------------------------------------


def test_api_get_runtime_structured_probe_and_redirect_rejection(
    monkeypatch: pytest.MonkeyPatch, mock_colab_server: MockColabServer,
) -> None:
    monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", "tok-probe")

    monkeypatch.setattr(
        colab_worker, "_http_json",
        lambda *_a, **_kw: {"name": "runtimes/rt-1", "runtimeSpec": {"variant": "VARIANT_CPU"}, "connectionInfo": {"url": "https://p.invalid", "token": "secret-ptok"}},
    )
    ok = colab_worker.api_get_runtime({"runtime_name": "rt-1"})
    assert ok["found"] is True and ok["runtime_name"] == "runtimes/rt-1" and ok["runtime"]["connectionInfo"]["hasToken"]
    assert "secret-ptok" not in json.dumps(ok)

    for status, msg, expect_nf in [
        (404, "HTTP 404 Not Found: runtime not found", True),
        (503, "HTTP 503 Service Unavailable: UPSTREAM_NOT_FOUND", False),
        (None, "connection reset", False),
    ]:
        monkeypatch.setattr(colab_worker, "_http_json", Mock(side_effect=colab_worker._HttpRequestError(msg, status=status)))
        res = colab_worker.api_get_runtime({"runtime_name": "rt-1"})
        assert (res["found"], res["runtime_not_found"], res["runtime_name"]) == (False, expect_nf, "runtimes/rt-1")

    monkeypatch.delenv("TURBOBOOK_COLAB_TOKEN", raising=False)
    monkeypatch.setattr(colab_worker, "_runtime_access", Mock(side_effect=RuntimeError("HTTP 404 token refresh error")))
    with pytest.raises(RuntimeError, match="token refresh error"):
        colab_worker.api_get_runtime({"runtime_name": "rt-1"})

    # End-to-end --api probe against MockColabServer.
    reply = call_colab_api("get_runtime", {"runtime_name": "runtimes/missing-rt"}, mock_colab_server.env_vars())
    assert reply["ok"] and reply["data"]["found"] is False and reply["data"]["runtime_not_found"] is True

    # Real HTTP 302/307 redirect to 404 MUST NOT be treated as runtime_not_found and never follows target.
    monkeypatch.undo()
    seen_paths: list[str] = []

    class RedirectHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return

        def do_GET(self) -> None:  # noqa: N802
            seen_paths.append(self.path)
            if self.path in ("/v1beta/runtimes/rt-302", "/v1beta/runtimes/rt-307"):
                self.send_response(302 if self.path.endswith("302") else 307)
                self.send_header("Location", "/account/lookup")
                self.send_header("Content-Length", "0")
                self.end_headers()
            elif self.path == "/v1beta/runtimes/rt-missing":
                body = b'{"error":"runtime not found"}'
                self.send_response(404)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            else:
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.end_headers()

    with run_http_server(RedirectHandler) as base:
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", base)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", "tok-redir")
        for name in ("rt-302", "rt-307"):
            res = colab_worker.api_get_runtime({"runtime_name": name})
            assert res["found"] is False and res["runtime_not_found"] is False
        assert "/account/lookup" not in seen_paths
        res_404 = colab_worker.api_get_runtime({"runtime_name": "rt-missing"})
        assert res_404["found"] is False and res_404["runtime_not_found"] is True


def test_tb_deadline_epoch_ms_clamps_timeouts_and_fails_fast(
    monkeypatch: pytest.MonkeyPatch, mock_colab_server: MockColabServer,
) -> None:
    monkeypatch.delenv("TB_DEADLINE_EPOCH_MS", raising=False)
    assert colab_worker._remaining_timeout(30.0) == 30.0

    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 5.0) * 1000)))
    assert 2.5 < colab_worker._remaining_timeout(30.0, reserve_s=1.0) <= 4.1

    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() - 1.0) * 1000)))
    orig_urlopen = colab_worker.urllib.request.urlopen
    urlopen_mock = Mock(side_effect=AssertionError("network call must not run past deadline"))
    monkeypatch.setattr(colab_worker.urllib.request, "urlopen", urlopen_mock)
    for call in (
        lambda: colab_worker._remaining_timeout(30.0),
        lambda: colab_worker._http_json("GET", "https://example.invalid/v1beta/runtimes"),
        lambda: colab_worker._http_bytes("GET", "https://example.invalid/files/a"),
        lambda: colab_worker._WebSocketClient("ws://127.0.0.1:9/channels"),
    ):
        with pytest.raises(TimeoutError, match="deadline"):
            call()
    urlopen_mock.assert_not_called()

    with socket.socket() as conn:
        bridge = colab_worker._ColabKernelBridge(conn)
        bridge._set_proxy_conn("http://127.0.0.1:9", "ptok", None)
        bridge.kernel_id = "existing-k"
        create_mock = Mock(side_effect=AssertionError("must not retry create_kernel past deadline"))
        bridge._create_kernel = create_mock  # type: ignore[method-assign]
        with pytest.raises(TimeoutError, match="deadline"):
            bridge._open_kernel_and_ws(restart=False)
        create_mock.assert_not_called()

    monkeypatch.setattr(colab_worker.urllib.request, "urlopen", orig_urlopen)
    rt = mock_colab_server.create_runtime_record({"variant": "VARIANT_CPU"})
    monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", mock_colab_server.base_url)
    monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", mock_colab_server.expected_token)
    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 15.0) * 1000)))
    with socket.socket() as conn:
        bridge = colab_worker._ColabKernelBridge(conn)
        try:
            bridge.connect({"runtime_name": rt["name"]})
            assert bridge.events.get(timeout=5.0)["event"] == "ready"  # type: ignore[index]
            assert "TB_DEADLINE_EPOCH_MS" not in os.environ
        finally:
            bridge.stop_event.set()
            if bridge.ws is not None:
                bridge.ws.close()


def test_api_delete_runtime_confirmation_matrix_and_http_bytes_close(
    monkeypatch: pytest.MonkeyPatch, mock_colab_server: MockColabServer,
) -> None:
    monkeypatch.setattr(colab_worker, "DELETE_POLL_TIMEOUT", 0.25)

    # 1. MockColabServer HTTP 202 while active MUST fail; HTTP 200 confirms deletion.
    rt = mock_colab_server.create_runtime_record({"variant": "VARIANT_GPU", "accelerator": "T4"})
    rt_name = rt["name"]
    monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", mock_colab_server.base_url)
    monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", mock_colab_server.expected_token)
    mock_colab_server.runtime_delete_status = HTTPStatus.ACCEPTED
    with pytest.raises(RuntimeError, match="did not confirm deletion"):
        colab_worker.api_delete_runtime({"runtime_name": rt_name})
    assert rt_name.removeprefix("runtimes/") in mock_colab_server.runtimes and mock_colab_server.deleted_runtimes == []
    mock_colab_server.runtime_delete_status = HTTPStatus.OK
    assert colab_worker.api_delete_runtime({"runtime_name": rt_name}) == {"deleted": rt_name}

    # 2. Matrix covering immediate success, immediate error/redirect, GET-verified bodies, slow poll, and _http_bytes close.
    delete_responses: dict[str, tuple[int, bytes, dict[str, str]]] = {
        "rt-204": (204, b"", {}),
        "rt-0b": (200, b"", {"Content-Type": "application/json"}),
        "rt-empty-err": (200, b'{"name":"operations/test","done":true,"error":{}}', {"Content-Type": "application/json"}),
        "rt-bare-err": (200, b'{"error":{}}', {"Content-Type": "application/json"}),
        "rt-redir": (302, b"", {"Location": "/portal-200"}),
        "rt-202-vanish": (202, b'{"name":"operations/1","done":false}', {"Content-Type": "application/json"}),
        "rt-slow-poll": (202, b"{}", {"Content-Type": "application/json"}),
    }
    verify_bodies: dict[str, tuple[int, bytes, str]] = {
        "lro-false": (200, b'{"name":"operations/2","done":false}', "application/json"),
        "lro-proto3": (200, b'{"name":"projects/p/locations/l/operations/3"}', "application/json"),
        "lro-done": (200, b'{"name":"operations/test","done":true}', "application/json"),
        "empty-obj": (200, b"{}", "application/json"),
        "202-plain": (202, b"Accepted", "text/plain"),
        "200-list": (200, b"[]", "application/json"),
        "200-null": (200, b"null", "application/json"),
        "200-ws": (200, b" \r\n", "text/plain"),
    }
    get_hits: dict[str, int] = {}
    seen_paths: list[tuple[str, str]] = []

    class DeleteMatrixHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return

        def _send(self, code: int, body: bytes, headers: dict[str, str] | None = None) -> None:
            try:
                self.send_response(code)
                for k, v in (headers or {}).items():
                    self.send_header(k, v)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                if body:
                    self.wfile.write(body)
            except OSError:
                pass

        def do_DELETE(self) -> None:  # noqa: N802
            seen_paths.append(("DELETE", self.path))
            name = self.path.removeprefix("/v1beta/runtimes/")
            if name in delete_responses:
                code, body, hdrs = delete_responses[name]
                self._send(code, body, hdrs)
                return
            for prefix, (code, body, ctype) in verify_bodies.items():
                if name in (f"{prefix}-alive", f"{prefix}-gone"):
                    self._send(code, body, {"Content-Type": ctype})
                    return
            self._send(404, b'{"error":"missing"}', {"Content-Type": "application/json"})

        def do_GET(self) -> None:  # noqa: N802
            seen_paths.append(("GET", self.path))
            get_hits[self.path] = get_hits.get(self.path, 0) + 1
            if self.path == "/v1beta/runtimes/rt-202-vanish":
                if get_hits[self.path] == 1:
                    self._send(200, b'{"name":"runtimes/rt-202-vanish"}', {"Content-Type": "application/json"})
                else:
                    self._send(404, b'{"error":"gone"}', {"Content-Type": "application/json"})
            elif self.path == "/v1beta/runtimes/rt-slow-poll":
                time.sleep(1.1)
                self._send(404, b'{"error":"gone"}', {"Content-Type": "application/json"})
            elif self.path.endswith("-gone"):
                self._send(404, b'{"error":"gone"}', {"Content-Type": "application/json"})
            elif self.path == "/portal-200":
                self._send(200, b"<html>login</html>", {"Content-Type": "text/html"})
            elif self.path == "/missing-bytes":
                self._send(404, b"missing")
            else:
                self._send(200, b'{"name":"active"}', {"Content-Type": "application/json"})

    with run_http_server(DeleteMatrixHandler) as base:
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", base)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", "tok-del")

        # Truly empty 204 & 0-byte 200 confirm immediately without GET.
        for name in ("rt-204", "rt-0b"):
            assert colab_worker.api_delete_runtime({"runtime_name": name}) == {"deleted": f"runtimes/{name}"}
            assert get_hits.get(f"/v1beta/runtimes/{name}", 0) == 0

        # Non-null error object fails immediately without GET; 302 redirect rejects without fetching target.
        for name in ("rt-empty-err", "rt-bare-err"):
            with pytest.raises(RuntimeError, match="deletion failed"):
                colab_worker.api_delete_runtime({"runtime_name": name})
            assert get_hits.get(f"/v1beta/runtimes/{name}", 0) == 0
        with pytest.raises(colab_worker._HttpRequestError, match="302"):
            colab_worker.api_delete_runtime({"runtime_name": "rt-redir"})
        assert ("GET", "/portal-200") not in seen_paths

        # 202 async delete that disappears on poll 2 -> generous timeout so slow CI VMs never expire before poll 2.
        monkeypatch.setattr(colab_worker, "DELETE_POLL_TIMEOUT", 1.5)
        assert colab_worker.api_delete_runtime({"runtime_name": "rt-202-vanish"}) == {"deleted": "runtimes/rt-202-vanish"}
        assert get_hits["/v1beta/runtimes/rt-202-vanish"] == 2
        monkeypatch.setattr(colab_worker, "DELETE_POLL_TIMEOUT", 0.25)

        # Every ambiguous body (LRO, {}, [], null, whitespace, 202 plain) requires GET verification.
        for prefix in verify_bodies:
            assert colab_worker.api_delete_runtime({"runtime_name": f"{prefix}-gone"}) == {"deleted": f"runtimes/{prefix}-gone"}
            assert get_hits.get(f"/v1beta/runtimes/{prefix}-gone", 0) == 1
            with pytest.raises(RuntimeError, match="did not confirm deletion"):
                colab_worker.api_delete_runtime({"runtime_name": f"{prefix}-alive"})
            assert get_hits.get(f"/v1beta/runtimes/{prefix}-alive", 0) >= 1

        # Slow GET during deletion poll aborts within DELETE_POLL_TIMEOUT.
        monkeypatch.setattr(colab_worker, "DELETE_POLL_TIMEOUT", 0.4)
        t0 = time.monotonic()
        with pytest.raises(RuntimeError, match="did not confirm deletion"):
            colab_worker.api_delete_runtime({"runtime_name": "rt-slow-poll"})
        assert time.monotonic() - t0 < 0.9

        # _http_bytes closes HTTPError on failure.
        closed_err = False
        orig_urlopen = colab_worker.urllib.request.urlopen

        def track_err_close(req: Any, *args: Any, **kwargs: Any) -> Any:
            try:
                return orig_urlopen(req, *args, **kwargs)
            except colab_worker.urllib.error.HTTPError as err:
                orig_close = err.close

                def _close() -> None:
                    nonlocal closed_err
                    closed_err = True
                    orig_close()

                err.close = _close  # type: ignore[method-assign]
                raise

        monkeypatch.setattr(colab_worker.urllib.request, "urlopen", track_err_close)
        with pytest.raises(RuntimeError, match="404"):
            colab_worker._http_bytes("GET", f"{base}/missing-bytes")
        assert closed_err is True


@pytest.mark.parametrize("with_deadline", [True, False])
def test_http_framing_content_length_chunked_ows_and_conflicting_te(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, with_deadline: bool,
) -> None:
    raw_responses: dict[str, bytes] = {
        "/files/trunc-cl.bin": b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\n\r\nabc",
        "/files/trunc-chunk.bin": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n",
        "/files/trunc-zero.bin": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0",
        "/files/no-trailer-crlf.bin": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n",
        "/files/trunc-trailer.bin": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\nX-Tr: 1",
        "/files/bad-chunk-crlf.bin": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabcXX0\r\n\r\n",
        "/files/space-trunc.bin": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked \r\n\r\n3\r\nabc\r\n0",
        "/files/tab-trunc.bin": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\t\r\n\r\n3\r\nabc\r\n0",
        "/files/dup-te.bin": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked, chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
        "/files/gzip-te.bin": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
        "/files/te-cl.bin": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 9\r\n\r\n3\r\nabc\r\n0",
        "/files/bad-te.bin": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked, identity\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
        "/files/valid-ext.bin": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3;ext=1\r\nabc\r\n0;last\r\nX-Ok: 1\r\n\r\n",
        "/files/space-ok.bin": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked \r\n\r\n3\r\nabc\r\n0\r\n\r\n",
        "/files/tab-ok.bin": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\t\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
        "/drive/v3/files/fidcl?alt=media": b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\n\r\nabc",
        "/drive/v3/files/fidzero?alt=media": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0",
        "/drive/v3/files/fidspace?alt=media": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked \r\n\r\n3\r\nabc\r\n0",
        "/drive/v3/files/fidtab?alt=media": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\t\r\n\r\n3\r\nabc\r\n0",
        "/drive/v3/files/fidspaceok?alt=media": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked \r\n\r\n3\r\nabc\r\n0\r\n\r\n",
        "/drive/v3/files/fidtabok?alt=media": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\t\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
        "/json-trunc-cl": b'HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 20\r\n\r\n{"ok":true}',
        "/json-trunc-zero": b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0",
        "/json-space-trunc": b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked \r\n\r\n2\r\n{}\r\n0",
        "/json-tab-trunc": b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\t\r\n\r\n2\r\n{}\r\n0",
        "/json-ok": b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n",
        "/json-space-ok": b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked \r\n\r\n2\r\n{}\r\n0\r\n\r\n",
        "/json-tab-ok": b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\t\r\n\r\n2\r\n{}\r\n0\r\n\r\n",
    }
    port_box = [0]

    def handle_conn(conn: socket.socket, _peer_port: int) -> None:
        conn.settimeout(2.0)
        first = conn.recv(4096).split(b"\r\n", 1)[0].decode("latin-1")
        path = first.split(" ")[1] if len(first.split(" ")) >= 2 else "/"
        if path.startswith("/v1beta/runtimes/rt-f"):
            body = json.dumps({"name": "runtimes/rt-f", "connectionInfo": {"url": f"http://127.0.0.1:{port_box[0]}", "token": "ptok"}}).encode()
            conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: " + str(len(body)).encode() + b"\r\n\r\n" + body)
        elif path.startswith("/drive/v3/files/") and "?fields=" in path:
            fid = path.split("/drive/v3/files/", 1)[1].split("?", 1)[0]
            body = json.dumps({"id": fid, "name": "nb.ipynb"}).encode()
            conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: " + str(len(body)).encode() + b"\r\n\r\n" + body)
        else:
            conn.sendall(raw_responses.get(path, b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"))

    with run_raw_tcp_server(handle_conn) as (base, port):
        port_box[0] = port
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", base)
        monkeypatch.setenv("TURBOBOOK_DRIVE_API_BASE", base)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", "tok-f")
        if with_deadline:
            monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 10.0) * 1000)))
        else:
            monkeypatch.delenv("TB_DEADLINE_EPOCH_MS", raising=False)

        dest = tmp_path / "existing.bin"
        dest.write_bytes(b"preserve-me")

        for p in ("/files/trunc-cl.bin", "/files/trunc-zero.bin", "/files/space-trunc.bin", "/files/tab-trunc.bin"):
            resp = colab_worker.urllib.request.urlopen(f"{base}{p}", timeout=5.0)
            with pytest.raises(http.client.IncompleteRead):
                colab_worker._read_deadline_body(resp, 5.0)
            assert resp.isclosed()

        for remote in (
            "trunc-cl.bin", "trunc-chunk.bin", "trunc-zero.bin", "no-trailer-crlf.bin",
            "trunc-trailer.bin", "bad-chunk-crlf.bin", "space-trunc.bin", "tab-trunc.bin",
            "dup-te.bin", "gzip-te.bin", "te-cl.bin", "bad-te.bin",
        ):
            with pytest.raises(RuntimeError):
                colab_worker.api_download_file({"runtime_name": "rt-f", "remote_path": remote, "local_path": str(dest)})
            assert dest.read_bytes() == b"preserve-me"

        for fid in ("fidcl", "fidzero", "fidspace", "fidtab"):
            with pytest.raises(RuntimeError):
                colab_worker.api_drive_download({"file_id": fid, "local_path": str(dest)})
            assert dest.read_bytes() == b"preserve-me"

        for p in ("/json-trunc-cl", "/json-trunc-zero", "/json-space-trunc", "/json-tab-trunc"):
            with pytest.raises(colab_worker._HttpRequestError):
                colab_worker._http_json("GET", f"{base}{p}")

        # Valid chunked responses (extensions, trailers, trailing OWS) decode cleanly.
        for remote in ("valid-ext.bin", "space-ok.bin", "tab-ok.bin"):
            ok_dest = tmp_path / f"ok-{with_deadline}-{remote}"
            res = colab_worker.api_download_file({"runtime_name": "rt-f", "remote_path": remote, "local_path": str(ok_dest)})
            assert ok_dest.read_bytes() == b"abc" and res["bytes"] == 3
        for fid in ("fidspaceok", "fidtabok"):
            ok_dest = tmp_path / f"drive-{with_deadline}-{fid}.bin"
            res = colab_worker.api_drive_download({"file_id": fid, "local_path": str(ok_dest)})
            assert ok_dest.read_bytes() == b"abc" and res["bytes"] == 3
        for p in ("/json-ok", "/json-space-ok", "/json-tab-ok"):
            assert colab_worker._http_json("GET", f"{base}{p}") == {}


# ---------------------------------------------------------------------------
# Interrupt tainting, drain, serialization & _busy_ops quarantine
# ---------------------------------------------------------------------------


def test_delayed_http_interrupt_does_not_interrupt_next_run_on_same_exploration_kernel(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    interrupt_entered, release_interrupt = threading.Event(), threading.Event()
    orig_http = colab_worker._http_json

    def delayed_http(method: str, url: str, *args: Any, **kwargs: Any) -> Any:
        if method == "POST" and url.endswith("/interrupt"):
            interrupt_entered.set()
            release_interrupt.wait(timeout=5.0)
        return orig_http(method, url, *args, **kwargs)

    monkeypatch.setattr(colab_worker, "_http_json", delayed_http)
    try:
        with colab_bridge_session(
            explore=True, snapshot_codec="def inspect_runtime(ns): return {}\n", monkeypatch=monkeypatch,
        ) as env:
            c = env.client
            c.explore("create_exploration", id="exp-1")
            c.request(
                "execute_experiment", run="run-A", exploration="exp-1",
                source="import time; display('A_STARTED'); time.sleep(0.15); print('A_DONE')", names=[],
            )
            while True:
                ev = c.recv()
                if ev.get("event") == "output" and "A_STARTED" in (ev.get("output", {}).get("text") or ""):
                    break
            c.request("interrupt", run="run-A")
            assert interrupt_entered.wait(timeout=5.0)
            while not ((ev := c.recv()).get("event") == "finished" and ev.get("run") == "run-A"):
                pass

            c.request(
                "execute_experiment", run="run-B", exploration="exp-1",
                source="_wait_interruptible(0.25); print('RUN_B_CLEAN')", names=[],
            )
            time.sleep(0.08)
            release_interrupt.set()
            outs_b, outc_b, _ = c.collect("run-B")
            assert outc_b == "succeeded" and any("RUN_B_CLEAN" in (o.get("text") or "") for o in outs_b)
    finally:
        release_interrupt.set()


@pytest.mark.parametrize("mode", ["http_timeout", "withheld_pass"])
def test_tainted_exploration_kernel_is_replaced_on_next_run(
    monkeypatch: pytest.MonkeyPatch, mode: str,
) -> None:
    interrupt_started, allow_late_interrupt, pass_withheld = threading.Event(), threading.Event(), threading.Event()
    orig_http = colab_worker._http_json
    monkeypatch.setattr(colab_worker, "INTERRUPT_TIMEOUT", 0.15)
    monkeypatch.setattr(colab_worker, "INTERRUPT_DRAIN_TIMEOUT", 0.25 if mode == "withheld_pass" else 1.0)

    try:
        with colab_bridge_session(
            explore=True, snapshot_codec="def inspect_runtime(ns): return {}\n", monkeypatch=monkeypatch,
        ) as env:
            assert env.bridge is not None
            c = env.client
            if mode == "http_timeout":
                def slow_interrupt(method: str, url: str, *args: Any, **kwargs: Any) -> Any:
                    if method == "POST" and url.endswith("/interrupt"):
                        interrupt_started.set()
                        kid = url.split("/api/kernels/", 1)[1].split("/interrupt", 1)[0]

                        def _deliver() -> None:
                            allow_late_interrupt.wait(timeout=5.0)
                            with env.server.lock:
                                k = env.server.kernels.get(kid)
                            if k is not None:
                                k.interrupt_event.set()

                        threading.Thread(target=_deliver, daemon=True).start()
                        time.sleep(kwargs.get("timeout", 0.2) + 0.05)
                        raise colab_worker._HttpRequestError("timed out")
                    return orig_http(method, url, *args, **kwargs)

                monkeypatch.setattr(colab_worker, "_http_json", slow_interrupt)

            c.explore("create_exploration", id="exp-taint")
            old_child = env.bridge.explorations["exp-taint"]
            old_kid = old_child.kernel_id

            if mode == "withheld_pass":
                orig_send = old_child._send_jupyter

                def withhold_pass(channel: str, msg_type: str, content: dict[str, Any], **kw: Any) -> str:
                    if msg_type == "execute_request" and content.get("code") == "pass":
                        pass_withheld.set()
                        return kw.get("msg_id") or "withheld-pass"
                    return orig_send(channel, msg_type, content, **kw)

                monkeypatch.setattr(old_child, "_send_jupyter", withhold_pass)
                c.request("execute_experiment", run="run-A", exploration="exp-taint", source="_wait_interruptible(5.0)", names=[])
                while "__WAIT_READY__" not in ((c.recv().get("output") or {}).get("text") or ""):
                    pass
                c.request("interrupt", run="run-A")
                assert c.collect("run-A")[1] == "interrupted"
            else:
                c.request("execute_experiment", run="run-A", exploration="exp-taint", source="import time; display('A_UP'); time.sleep(0.05); print('A_OK')", names=[])
                while "A_UP" not in ((c.recv().get("output") or {}).get("text") or ""):
                    pass
                c.request("interrupt", run="run-A")
                assert interrupt_started.wait(timeout=5.0)
                c.collect("run-A")

            c.request("execute_experiment", run="run-B", exploration="exp-taint", source="_wait_interruptible(0.25); print('RUN_B_CLEAN')", names=[])
            outs_b: list[str] = []
            while True:
                ev = c.recv()
                if ev.get("event") == "output" and ev.get("run") == "run-B":
                    txt = ev["output"].get("text") or ""
                    outs_b.append(txt)
                    if "__WAIT_READY__" in txt:
                        allow_late_interrupt.set()
                elif ev.get("event") == "finished" and ev.get("run") == "run-B":
                    assert ev["outcome"] == "succeeded", (ev, outs_b)
                    break
            assert any("RUN_B_CLEAN" in t for t in outs_b)
            assert env.bridge.explorations["exp-taint"].kernel_id != old_kid
            if mode == "withheld_pass":
                assert pass_withheld.is_set() and old_child._interrupt_unconfirmed and old_kid not in env.server.kernels

        # Direct unit checks: tainted child refusal, inflight interrupt drain timeout, and primary withheld-pass taint.
        with socket.socket() as conn:
            tainted = colab_worker._ColabKernelBridge(conn, exploration=True)
            tainted._interrupt_unconfirmed = True
            tainted._handle_execute("direct-tainted", "print(1)")
            e1, e2 = tainted.events.get_nowait(), tainted.events.get_nowait()
            assert e1 is not None and "unconfirmed interrupt" in e1["output"]["evalue"] and e2["outcome"] == "failed"  # type: ignore[index]

            stuck = colab_worker._ColabKernelBridge(conn, exploration=True)
            stuck._inflight_interrupts = 1
            monkeypatch.setattr(colab_worker, "INTERRUPT_DRAIN_TIMEOUT", 0.05)
            stuck._await_and_drain_interrupts()
            assert stuck._interrupt_unconfirmed is True

            prim = colab_worker._ColabKernelBridge(conn)
            prim.ws = Mock()
            prim._drain_interrupt = True
            prim._await_and_drain_interrupts()
            assert prim._interrupt_unconfirmed is True
            prim._handle_execute("after-withheld", "print(1)")
            p1, p2 = prim.events.get_nowait(), prim.events.get_nowait()
            assert p1 is not None and "unconfirmed interrupt" in p1["output"]["evalue"] and p2["outcome"] == "failed"  # type: ignore[index]
    finally:
        allow_late_interrupt.set()


def test_tainted_primary_kernel_refuses_exec_and_inspections_without_restarting(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    interrupt_started, allow_late = threading.Event(), threading.Event()
    orig_http = colab_worker._http_json
    monkeypatch.setattr(colab_worker, "INTERRUPT_TIMEOUT", 0.15)
    monkeypatch.setattr(colab_worker, "INTERRUPT_DRAIN_TIMEOUT", 1.0)

    try:
        with colab_bridge_session(monkeypatch=monkeypatch) as env:
            c = env.client
            kid = env.ready["kernel_id"]

            def slow_interrupt(method: str, url: str, *args: Any, **kwargs: Any) -> Any:
                if method == "POST" and url.endswith("/interrupt"):
                    interrupt_started.set()
                    threading.Thread(
                        target=lambda: (allow_late.wait(5.0), env.server.kernels[kid].interrupt_event.set()),
                        daemon=True,
                    ).start()
                    time.sleep(kwargs.get("timeout", 0.15) + 0.05)
                    raise colab_worker._HttpRequestError("timed out")
                return orig_http(method, url, *args, **kwargs)

            monkeypatch.setattr(colab_worker, "_http_json", slow_interrupt)

            c.exec_ok(
                "setup",
                "kept_state = 123\nrepr_hits = 0\nclass Counter:\n"
                "    def __repr__(self):\n        global repr_hits; repr_hits += 1; return f'hit-{repr_hits}'\nobj = Counter()\n",
            )
            c.execute("run-A", "import time; display('A_UP'); time.sleep(0.05); print('A_OK')")
            while "A_UP" not in ((c.recv().get("output") or {}).get("text") or ""):
                pass
            c.request("interrupt", run="run-A")
            assert interrupt_started.wait(timeout=5.0)
            c.collect("run-A")

            # Subsequent execution, inspect_vars, introspect_schema, and complete are all refused cleanly.
            allow_late.set()
            outs_b, outc_b = c.run("run-B", "_wait_interruptible(0.35); repr(obj)")
            assert outc_b == "failed" and "unconfirmed interrupt" in outs_b[0]["evalue"] and "restart" in outs_b[0]["evalue"].lower()

            c.request("inspect_vars", request_id="v-tainted")
            assert c.recv() == {"event": "variables", "request_id": "v-tainted", "variables": []}
            c.request("introspect_schema", request_id="s-tainted", connection={"type": "sqlite", "path": ":memory:"})
            ev_s = c.recv()
            assert ev_s["tables"] == [] and "unconfirmed interrupt" in (ev_s.get("error") or "")
            c.request("complete", request_id="c-tainted", code="obj", line=0, col=3)
            assert c.recv() == {"event": "completions", "request_id": "c-tainted", "items": []}

            assert env.server.kernels[kid].globals["kept_state"] == 123
            assert env.server.kernels[kid].globals["repr_hits"] == 0
            assert "__turbobook_sql_conns__" not in env.server.kernels[kid].globals and not env.server.restarts
    finally:
        allow_late.set()


def test_inspection_serialized_with_execution_blocks_after_interrupt_failure_toctou(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    orig_http = colab_worker._http_json

    # 1. Inspections queued while waiting cell runs + interrupt fails -> zero inspection frames sent.
    interrupt_started, release_interrupt = threading.Event(), threading.Event()
    gate = tmp_path / "release_cell"

    def failing_interrupt(method: str, url: str, *args: Any, **kwargs: Any) -> Any:
        if method == "POST" and url.endswith("/interrupt"):
            interrupt_started.set()
            release_interrupt.wait(timeout=5.0)
            raise colab_worker._HttpRequestError("interrupt failed", status=500)
        return orig_http(method, url, *args, **kwargs)

    monkeypatch.setattr(colab_worker, "_http_json", failing_interrupt)
    try:
        with colab_bridge_session(monkeypatch=monkeypatch) as env:
            assert env.bridge is not None and env.bridge.ws is not None
            c, kid = env.client, env.ready["kernel_id"]
            c.exec_ok("setup", "repr_hits = 0\nclass C:\n def __repr__(self):\n  global repr_hits; repr_hits += 1; return 'h'\nobj = C()\n")
            ws_sent: list[dict[str, Any]] = []
            orig_send = env.bridge.ws.send_text
            env.bridge.ws.send_text = lambda t: (ws_sent.append(json.loads(t)), orig_send(t))[1]  # type: ignore[method-assign]

            c.execute("wait-run", f"import pathlib, time\ndisplay('CELL_STARTED')\n_e = time.monotonic() + 5\nwhile not pathlib.Path({str(gate)!r}).exists() and time.monotonic() < _e:\n time.sleep(0.01)\n")
            while "CELL_STARTED" not in ((c.recv().get("output") or {}).get("text") or ""):
                pass

            c.request("inspect_vars", request_id="v-race")
            c.request("introspect_schema", request_id="s-race", connection={"type": "sqlite", "path": ":memory:"})
            c.request("complete", request_id="c-race", code="obj", line=0, col=3)
            time.sleep(0.08)
            c.request("interrupt", run="wait-run")
            assert interrupt_started.wait(timeout=5.0)
            gate.touch()
            time.sleep(0.05)
            release_interrupt.set()

            got: dict[str, dict[str, Any]] = {}
            while len(got) < 4:
                ev = c.recv()
                key = "finished" if ev.get("event") == "finished" else ev.get("request_id")
                if key in ("finished", "v-race", "s-race", "c-race"):
                    got[key] = ev
            assert got["v-race"]["variables"] == [] and got["c-race"]["items"] == []
            assert got["s-race"]["tables"] == [] and "unconfirmed interrupt" in (got["s-race"].get("error") or "")
            assert env.server.kernels[kid].globals["repr_hits"] == 0
            assert [m["header"]["msg_type"] for m in ws_sent] == ["execute_request"]
    finally:
        gate.touch()
        release_interrupt.set()

    # 2. Delayed WS write during cell execution + concurrent inspect_vars + interrupt failure -> never runs.
    monkeypatch.setattr(
        colab_worker, "_http_json",
        lambda m, u, *a, **kw: (_ for _ in ()).throw(colab_worker._HttpRequestError("boom", status=502))
        if (m == "POST" and u.endswith("/interrupt")) else orig_http(m, u, *a, **kw),
    )
    ws_write_entered, release_ws_write = threading.Event(), threading.Event()
    try:
        with colab_bridge_session(monkeypatch=monkeypatch) as env:
            assert env.bridge is not None and env.bridge.ws is not None
            c, kid = env.client, env.ready["kernel_id"]
            c.exec_ok("s0", "hits = 0\nclass C:\n def __repr__(self):\n  global hits; hits += 1; return 'x'\nc = C()\n")
            ws_types: list[str] = []
            orig_send = env.bridge.ws.send_text

            def delayed_ws(text: str) -> None:
                msg = json.loads(text)
                ws_types.append(msg["header"]["msg_type"])
                if "SLOW_WRITE_CELL" in (msg.get("content") or {}).get("code", ""):
                    ws_write_entered.set()
                    release_ws_write.wait(timeout=5.0)
                orig_send(text)

            env.bridge.ws.send_text = delayed_ws  # type: ignore[method-assign]
            c.execute("r-delay", "print('SLOW_WRITE_CELL')")
            assert ws_write_entered.wait(timeout=5.0)
            c.request("inspect_vars", request_id="v-delayed-ws")
            c.request("interrupt", run="r-delay")
            time.sleep(0.05)
            release_ws_write.set()

            got_fin = got_vars = False
            while not (got_fin and got_vars):
                ev = c.recv()
                if ev.get("event") == "finished" and ev.get("run") == "r-delay":
                    got_fin = True
                elif ev.get("request_id") == "v-delayed-ws":
                    assert ev["variables"] == []
                    got_vars = True
            assert env.server.kernels[kid].globals["hits"] == 0 and ws_types == ["execute_request"]
    finally:
        release_ws_write.set()


def test_expired_kernel_inspections_and_timeout_ms_propagation_during_input(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    # Production SCHEMA_TIMEOUT must match Session's 10s SCHEMA_RPC_TIMEOUT.
    assert colab_worker.SCHEMA_TIMEOUT == 10.0
    monkeypatch.setattr(colab_worker, "MAX_PENDING_INSPECTIONS", 4)

    with colab_bridge_session(monkeypatch=monkeypatch) as env:
        assert env.bridge is not None and env.bridge.ws is not None
        c, kid = env.client, env.ready["kernel_id"]
        c.exec_ok("setup", "repr_hits = 0\nclass S:\n def __repr__(self):\n  global repr_hits; repr_hits += 1; return f's-{repr_hits}'\nspy = S()\n")

        ws_sent: list[dict[str, Any]] = []
        orig_send = env.bridge.ws.send_text
        env.bridge.ws.send_text = lambda t: (ws_sent.append(json.loads(t)), orig_send(t))[1]  # type: ignore[method-assign]

        # 1. Zero / negative timeout_ms rejected before transmitting any WS message.
        c.request("introspect_schema", request_id="s-0", connection={"type": "sqlite", "path": ":memory:"}, timeout_ms=0)
        c.request("inspect_vars", request_id="v-neg", timeout_ms=-50)
        c.request("complete", request_id="c-0", code="a", line=0, col=1, timeout_ms=0)
        got_imm: dict[str, dict[str, Any]] = {}
        while len(got_imm) < 3:
            ev = c.recv()
            if ev.get("request_id") in ("s-0", "v-neg", "c-0"):
                got_imm[ev["request_id"]] = ev
        assert got_imm["s-0"]["tables"] == [] and got_imm["s-0"].get("error")
        assert got_imm["v-neg"]["variables"] == [] and got_imm["c-0"]["items"] == [] and ws_sent == []

        # 2. Queue 5 inspect_vars (> MAX_PENDING_INSPECTIONS=4) + complete + schema with timeout_ms=200 while blocked on input().
        c.execute("wait-input", "answer = input('name: ')")
        while c.recv().get("event") != "stdin_request":
            pass
        t0 = time.monotonic()
        for idx in range(5):
            c.request("inspect_vars", request_id=f"v-{idx}", timeout_ms=200)
        c.request("complete", request_id="c-prop", code="sp", line=0, col=2, timeout_ms=200)
        c.request("introspect_schema", request_id="s-prop", connection={"type": "sqlite", "path": ":memory:"}, timeout_ms=200)

        got_ids: set[str] = set()
        while len(got_ids) < 7:
            ev = c.recv()
            rid = ev.get("request_id")
            if rid in {f"v-{i}" for i in range(5)}:
                assert ev["variables"] == []
                got_ids.add(rid)
            elif rid == "c-prop":
                assert ev["items"] == []
                got_ids.add(rid)
            elif rid == "s-prop":
                assert ev["tables"] == [] and ev.get("error")
                got_ids.add(rid)
        assert time.monotonic() - t0 < 1.5

        c.request("stdin_reply", run="wait-input", text="Alice")
        assert c.collect("wait-input")[1] == "succeeded"
        time.sleep(0.08)
        assert env.server.kernels[kid].globals["answer"] == "Alice"
        assert env.server.kernels[kid].globals["repr_hits"] == 0
        assert "__turbobook_sql_conns__" not in env.server.kernels[kid].globals
        assert [m["header"]["msg_type"] for m in ws_sent] == ["execute_request", "input_reply"]

        # 3. Caller timeout_ms larger than default is clamped to SCHEMA_TIMEOUT.
        monkeypatch.setattr(colab_worker, "SCHEMA_TIMEOUT", 0.2)
        c.execute("wait-cap", "val2 = input('y: ')")
        while c.recv().get("event") != "stdin_request":
            pass
        t1 = time.monotonic()
        c.request("introspect_schema", request_id="s-cap", connection={"type": "sqlite", "path": ":memory:"}, timeout_ms=60000)
        ev_cap = c.recv()
        assert ev_cap["tables"] == [] and ev_cap.get("error") and time.monotonic() - t1 < 1.0
        c.request("stdin_reply", run="wait-cap", text="done")
        assert c.collect("wait-cap")[1] == "succeeded"

        # 4. Pending counter returned to 0 -> fresh inspection succeeds immediately.
        c.request("inspect_vars", request_id="v-after")
        by_name = {v["name"]: v for v in c.recv()["variables"]}
        assert by_name["answer"]["preview"] == "'Alice'" and env.server.kernels[kid].globals["repr_hits"] == 1


def test_colab_worker_host_anchored_deadline_offset_384k_stdin_reply_cpu_work(tmp_path: Path) -> None:
    assert_deadline_helper_edge_cases(colab_worker._inspection_deadline)
    _, sqlite_conn = make_sqlite_db(tmp_path, "colab.sqlite", conn_id=None)
    orig_sqlite_connect = sqlite3.connect
    sent_inspections: list[str] = []

    def _patch(bridge: Any) -> None:
        orig_send = bridge._send_jupyter

        def _spy(channel: str, msg_type: str, content: dict[str, Any], **kw: Any) -> str:
            if msg_type == "complete_request":
                sent_inspections.append("complete")
            elif msg_type == "execute_request":
                code = str(content.get("code", ""))
                if "__TB_VARS__" in code:
                    sent_inspections.append("inspect_vars")
                elif "__TB_SCHEMA__" in code:
                    sent_inspections.append("introspect_schema")
            return orig_send(channel, msg_type, content, **kw)

        bridge._send_jupyter = _spy

    with colab_bridge_session(connect_direct=True, sock_buf=16384, patch_bridge=_patch) as env:
        assert env.bridge is not None
        host_ready_at = time.monotonic()
        assert env.bridge._t0 <= host_ready_at
        run_384k_host_deadline_scenario(
            env.client,
            sqlite_conn,
            host_ready_at,
            prefix="c",
            fill_char="C",
            complete_code="spy",
            complete_col=3,
            expected_complete_label="spy",
            check_dir_hits=False,
            after_round_check=lambda: _assert_empty(sent_inspections),
        )
        assert sorted(sent_inspections) == ["complete", "inspect_vars", "introspect_schema"]
        assert sqlite3.connect is not orig_sqlite_connect

    assert sqlite3.connect is orig_sqlite_connect


def _assert_empty(items: list[Any]) -> None:
    assert items == []


def test_colab_bridge_tracks_timed_out_remote_inspection_and_rejects_until_kernel_idle() -> None:
    sent_inspections: list[str] = []
    entered, release = threading.Event(), threading.Event()

    def _patch(bridge: Any) -> None:
        orig_send = bridge._send_jupyter

        def _spy(channel: str, msg_type: str, content: dict[str, Any], **kw: Any) -> str:
            if msg_type == "complete_request":
                sent_inspections.append("complete")
            elif msg_type == "execute_request":
                code = str(content.get("code", ""))
                if "__TB_VARS__" in code:
                    sent_inspections.append("inspect_vars")
                elif "__TB_SCHEMA__" in code:
                    sent_inspections.append("introspect_schema")
            return orig_send(channel, msg_type, content, **kw)

        bridge._send_jupyter = _spy

    try:
        with colab_bridge_session(connect_direct=True, patch_bridge=_patch) as env:
            assert env.bridge is not None
            c = env.client
            kernel = env.server.kernels[env.ready["kernel_id"]]
            kernel.globals.update({"_entered": entered, "_release": release})
            c.exec_ok(
                "setup",
                "repr_hits = 0\nclass B:\n def __repr__(self):\n  global repr_hits; repr_hits += 1\n"
                "  if repr_hits == 1: _entered.set(); _release.wait(5.0)\n  return f'blk-{repr_hits}'\nblk = B()\n",
            )

            c.request("inspect_vars", request_id="blk-1", timeout_ms=100)
            assert entered.wait(timeout=3.0)
            c.request("inspect_vars", request_id="blk-2", timeout_ms=240)
            got: dict[str, dict[str, Any]] = {}
            while len(got) < 2:
                ev = c.recv()
                if ev.get("request_id") in ("blk-1", "blk-2"):
                    got[ev["request_id"]] = ev
            assert got["blk-1"]["variables"] == [] and got["blk-2"]["variables"] == []

            # While inspection 1 is quarantined in _busy_ops, all inspections reject without sending.
            c.request("inspect_vars", request_id="blk-3v", timeout_ms=240)
            c.request("complete", request_id="blk-3c", code="blk", line=0, col=3, timeout_ms=240)
            c.request("introspect_schema", request_id="blk-3s", connection={"type": "sqlite", "path": ":memory:"}, timeout_ms=240)
            got3: dict[str, dict[str, Any]] = {}
            while len(got3) < 3:
                ev = c.recv()
                if ev.get("request_id") in ("blk-3v", "blk-3c", "blk-3s"):
                    got3[ev["request_id"]] = ev
            assert got3["blk-3v"]["variables"] == [] and got3["blk-3c"]["items"] == [] and got3["blk-3s"].get("error")
            assert sent_inspections == ["inspect_vars"] and len(env.bridge._busy_ops) == 1

            release.set()
            assert c.exec_ok("chk-1", "repr_hits")[0]["text"] == "1"
            dl = time.monotonic() + 2.0
            while env.bridge._busy_ops and time.monotonic() < dl:
                time.sleep(0.01)
            assert not env.bridge._busy_ops

            c.request("inspect_vars", request_id="after-v", timeout_ms=5000)
            assert any(v["name"] == "blk" and v["preview"] == "blk-2" for v in c.recv()["variables"])
            c.request("complete", request_id="after-c", code="blk", line=0, col=3, timeout_ms=5000)
            assert any(i["label"] == "blk" for i in c.recv()["items"])
            assert c.exec_ok("chk-2", "repr_hits")[0]["text"] == "2"

            with env.bridge._lock:
                env.bridge._busy_ops.add("synthetic-stale-op")
        assert not env.bridge._busy_ops
    finally:
        release.set()


# ---------------------------------------------------------------------------
# WebSocket framing, nonblocking send deadlines & deterministic clock tests
# ---------------------------------------------------------------------------


def test_websocket_fragment_limits_and_interleaved_ping(monkeypatch: pytest.MonkeyPatch) -> None:
    s_srv, s_cli = socket.socketpair()
    try:
        ws = colab_worker._WebSocketClient.__new__(colab_worker._WebSocketClient)
        ws._sock, ws._leftover, ws._send_lock, ws._closed = s_cli, b"", threading.Lock(), False

        s_srv.sendall(
            _make_ws_server_frame(0x1, b"hel", fin=False)
            + _make_ws_server_frame(0x9, b"ping", fin=True)
            + _make_ws_server_frame(0x0, b"lo", fin=True)
        )
        assert ws.recv_text() == "hello" and (s_srv.recv(2)[0] & 0x0F) == 0xA

        monkeypatch.setattr(colab_worker, "MAX_FRAME_BYTES", 10)
        s_srv.sendall(_make_ws_server_frame(0x1, b"123456", fin=False) + _make_ws_server_frame(0x0, b"78901", fin=True))
        with pytest.raises(RuntimeError, match="WebSocket message too large"):
            ws.recv_text()

        s_srv.sendall(_make_ws_server_frame(0x0, b"orphan", fin=True))
        with pytest.raises(RuntimeError, match="Unexpected WebSocket continuation"):
            ws.recv_text()
    finally:
        s_srv.close()
        s_cli.close()


def test_ws_send_lock_socket_write_and_interrupt_drain_respect_inspection_deadlines(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with colab_bridge_session(monkeypatch=monkeypatch) as env:
        assert env.bridge is not None and env.bridge.ws is not None
        c, bridge = env.client, env.bridge

        # 1. Held WS _send_lock past deadline: inspections abort and NEVER transmit.
        monkeypatch.setattr(colab_worker, "COMPLETE_TIMEOUT", 0.2)
        sent_after_lock: list[dict[str, Any]] = []
        orig_sf = bridge.ws._send_frame
        monkeypatch.setattr(
            bridge.ws, "_send_frame",
            lambda op, pl, deadline=None: (orig_sf(op, pl, deadline=deadline), sent_after_lock.append(json.loads(pl.decode())) if op == 0x1 else None)[0],
        )

        lock_acquired, release_lock = threading.Event(), threading.Event()
        holder = threading.Thread(
            target=lambda: (bridge.ws._send_lock.acquire(), lock_acquired.set(), release_lock.wait(1.5), bridge.ws._send_lock.release()),
            daemon=True,
        )
        holder.start()
        assert lock_acquired.wait(timeout=2.0)

        t0 = time.monotonic()
        c.request("complete", request_id="c-lock", code="x", line=0, col=1)
        c.request("inspect_vars", request_id="v-lock", timeout_ms=200)
        got_lock: dict[str, dict[str, Any]] = {}
        while len(got_lock) < 2:
            ev = c.recv()
            if ev.get("request_id") in ("c-lock", "v-lock"):
                got_lock[ev["request_id"]] = ev
        assert time.monotonic() - t0 < 0.65 and got_lock["c-lock"]["items"] == [] and got_lock["v-lock"]["variables"] == []
        release_lock.set()
        holder.join(timeout=2.0)
        time.sleep(0.08)
        assert sent_after_lock == []

        # 2. Short inspection deadline expiring during 250ms `pass` drain preserves _drain_interrupt without tainting.
        pass_calls = 0
        orig_send_j = bridge._send_jupyter

        def delayed_pass(channel: str, msg_type: str, content: dict[str, Any], **kw: Any) -> str:
            nonlocal pass_calls
            if msg_type == "execute_request" and content.get("code") == "pass":
                pass_calls += 1
                mid = kw.get("msg_id") or uuid.uuid4().hex
                threading.Thread(
                    target=lambda: (time.sleep(0.25), dispatch_jupyter_silent(bridge, mid, [])),
                    daemon=True,
                ).start()
                return mid
            return orig_send_j(channel, msg_type, content, **kw)

        monkeypatch.setattr(bridge, "_send_jupyter", delayed_pass)
        with bridge._lock:
            bridge._drain_interrupt, bridge._interrupt_unconfirmed = True, False

        t1 = time.monotonic()
        c.request("inspect_vars", request_id="v-40ms", timeout_ms=40)
        assert c.recv() == {"event": "variables", "request_id": "v-40ms", "variables": []}
        assert time.monotonic() - t1 < 0.18 and not bridge._interrupt_unconfirmed and bridge._drain_interrupt

        outs = c.exec_ok("post-drain", "print('DRAIN_OK')")
        assert any("DRAIN_OK" in (o.get("text") or "") for o in outs)
        assert not bridge._drain_interrupt and not bridge._interrupt_unconfirmed and pass_calls >= 2

    # 3. Blocked AF_UNIX socketpair write aborts at deadline without breaking concurrent recv.
    a, b = socket.socketpair()
    try:
        ws = object.__new__(colab_worker._WebSocketClient)
        ws._sock, ws._send_lock, ws._closed, ws._leftover = a, threading.Lock(), False, b""
        a.setblocking(False)
        try:
            while True:
                a.send(b"X" * 65536)
        except BlockingIOError:
            pass
        a.setblocking(True)

        recv_got: list[bytes] = []
        rthr = threading.Thread(target=lambda: recv_got.append(a.recv(4)), daemon=True)
        rthr.start()
        time.sleep(0.03)
        t2 = time.monotonic()
        with pytest.raises(TimeoutError):
            ws.send_text("blocked-frame", deadline=t2 + 0.12)
        assert time.monotonic() - t2 < 0.5 and ws._closed is False
        b.sendall(b"PING")
        rthr.join(timeout=2.0)
        assert recv_got == [b"PING"]
    finally:
        a.close()
        b.close()


@pytest.mark.parametrize("use_tls", [False, True], ids=["plain_tcp", "tls"])
def test_ws_large_write_aborts_at_deadline_and_preserves_unwritten_reader(
    tmp_path: Path, use_tls: bool,
) -> None:
    tls_dir = tmp_path if use_tls else None

    # 1. Oversized completion write over loopback TCP/TLS with slow reader aborts near 180ms and closes socket.
    cli, srv = make_loopback_socket_pair(tls_tmp_path=tls_dir, bufsize=16384)
    stop_slow = threading.Event()
    srv_read_bytes = 0

    def _slow_reader() -> None:
        nonlocal srv_read_bytes
        try:
            while not stop_slow.is_set():
                chunk = srv.recv(8192)
                if not chunk:
                    break
                srv_read_bytes += len(chunk)
                time.sleep(0.06)
        except OSError:
            pass

    slow_thr = threading.Thread(target=_slow_reader, daemon=True)
    slow_thr.start()
    host, child = socket.socketpair()
    try:
        ws = object.__new__(colab_worker._WebSocketClient)
        ws._sock, ws._send_lock, ws._closed, ws._leftover = cli, threading.Lock(), False, b""
        bridge = colab_worker._ColabKernelBridge(child)
        bridge.ws = ws
        reader_thr = threading.Thread(target=bridge._ws_reader_loop, daemon=True)
        reader_thr.start()
        time.sleep(0.02)

        buf_total = cli.getsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF) + srv.getsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF)
        big_source = "x" * max(2 * 1024 * 1024, buf_total * 4)
        t0 = time.monotonic()
        bridge._handle_complete("c-384k", big_source, 0, len(big_source), deadline=t0 + 0.18)
        elapsed = time.monotonic() - t0
        comp_ev = next(
            ev for _ in range(4) if (ev := bridge.events.get(timeout=2.0)).get("event") == "completions"
        )
        assert comp_ev == {"event": "completions", "request_id": "c-384k", "items": []}
        assert elapsed < 0.35 and ws._closed is True and srv_read_bytes < len(big_source)
        bridge.stop_event.set()
        reader_thr.join(timeout=2.0)
    finally:
        stop_slow.set()
        cli.close()
        srv.close()
        slow_thr.join(timeout=2.0)
        host.close()
        child.close()

    # 2. Zero-byte blocked write (buffer full before send) leaves socket & concurrent reader intact.
    cli2, srv2 = make_loopback_socket_pair(tls_tmp_path=tls_dir, bufsize=16384)
    try:
        cli2.settimeout(0.0)
        while select.select([], [cli2], [], 0.25)[1]:
            try:
                cli2.send(b"Z" * 1024)
            except (ssl.SSLWantWriteError, BlockingIOError):
                break
        cli2.settimeout(None)
        assert not select.select([], [cli2], [], 0.05)[1]

        ws2 = object.__new__(colab_worker._WebSocketClient)
        ws2._sock, ws2._send_lock, ws2._closed, ws2._leftover = cli2, threading.Lock(), False, b""
        recv_got: list[str | None] = []
        recv_err: list[Exception] = []

        def _read_ws() -> None:
            try:
                recv_got.append(ws2.recv_text())
            except Exception as err:
                recv_err.append(err)

        rthr = threading.Thread(target=_read_ws, daemon=True)
        rthr.start()
        time.sleep(0.02)
        t1 = time.monotonic()
        with pytest.raises(TimeoutError):
            ws2.send_text("blocked-zero", deadline=t1 + 0.12)
        assert time.monotonic() - t1 < 0.35 and ws2._closed is False and cli2.gettimeout() is None
        srv2.sendall(b"\x81\x04PONG")
        rthr.join(timeout=2.0)
        assert recv_err == [] and recv_got == ["PONG"]
    finally:
        cli2.close()
        srv2.close()


def test_ws_send_frame_deterministic_clock_select_budgets_and_zero_late_sends(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    clock = {"t": 1000.0}
    monkeypatch.setattr(colab_worker, "_now", lambda: clock["t"])

    class _FakeSocket(socket.socket):
        def __init__(self) -> None:
            self._timeout: float | None = None
            self.send_calls: list[tuple[int, float | None, float]] = []
            self.shutdowns: list[int] = []
            self._send_script: list[Any] = []
            self._on_settimeout: Any = None
            self.timeout_calls: list[float | None] = []

        def gettimeout(self) -> float | None:
            return self._timeout

        def settimeout(self, value: float | None) -> None:
            self.timeout_calls.append(value)
            self._timeout = value
            if self._on_settimeout is not None:
                self._on_settimeout(value)

        def send(self, data: Any, flags: int = 0) -> int:
            del flags
            self.send_calls.append((len(data), self._timeout, clock["t"]))
            return self._send_script.pop(0)(data)

        def shutdown(self, how: int) -> None:
            self.shutdowns.append(how)

        def close(self) -> None:
            pass

    def make_pair(prev_timeout: float | None = None) -> tuple[_FakeSocket, Any]:
        sk = socket.socket.__new__(_FakeSocket)
        _FakeSocket.__init__(sk)
        sk._timeout = prev_timeout
        ws = object.__new__(colab_worker._WebSocketClient)
        ws._sock, ws._send_lock, ws._closed, ws._leftover = sk, threading.Lock(), False, b""
        return sk, ws

    def send_chunk(next_t: float, nbytes: int) -> Any:
        return lambda _d: (clock.__setitem__("t", next_t), nbytes)[1]

    def forbid_send(_d: Any) -> int:
        raise AssertionError("send() MUST NOT run once clock >= deadline")

    # 1. Multi-iteration partial send checks exact remaining select budgets & zero late send.
    sk1, ws1 = make_pair()
    sel1: list[tuple[list[Any], list[Any], float]] = []
    steps1 = [(1000.050, True), (1000.130, True), (1000.180, True)]

    def fake_sel1(r: list[Any], w: list[Any], _x: list[Any], to: float) -> tuple[list[Any], list[Any], list[Any]]:
        sel1.append((list(r), list(w), to))
        nt, ready = steps1.pop(0)
        clock["t"] = nt
        return (list(r) if ready else [], list(w) if ready else [], [])

    sk1._send_script = [send_chunk(1000.070, 4096), send_chunk(1000.150, 4096), forbid_send]
    monkeypatch.setattr(colab_worker.select, "select", fake_sel1)
    with pytest.raises(TimeoutError, match="WebSocket send timed out"):
        ws1._send_frame(0x1, b"x" * 20_000, deadline=1000.180)
    assert [c[2] for c in sel1] == [pytest.approx(0.180), pytest.approx(0.110), pytest.approx(0.030)]
    assert len(sk1.send_calls) == 2 and all(sz <= 8192 and to == 0.0 and ts < 1000.180 for sz, to, ts in sk1.send_calls)
    assert sk1.gettimeout() is None and ws1._closed is True and sk1.shutdowns == [socket.SHUT_RDWR]

    # 2. Already expired on entry: 0 select, 0 send, WS intact.
    for start_t in (2000.0, 2000.05):
        clock["t"] = start_t
        sk2, ws2 = make_pair()
        monkeypatch.setattr(colab_worker.select, "select", Mock(side_effect=AssertionError("select must not run")))
        with pytest.raises(TimeoutError):
            ws2._send_frame(0x1, b"hi", deadline=2000.0)
        assert sk2.send_calls == [] and ws2._closed is False

    # 3 & 4. Clock hits deadline during first select (writable) OR empty select -> 0 send, WS intact.
    for start_t, dl, next_t, writable in [(3000.0, 3000.050, 3000.050, True), (3500.0, 3500.075, 3500.0, False)]:
        clock["t"] = start_t
        sk, ws = make_pair()
        seen: list[float] = []

        def _sel(_r: list[Any], w: list[Any], _x: list[Any], to: float, nt: float = next_t, wr: bool = writable) -> tuple[list[Any], list[Any], list[Any]]:
            seen.append(to)
            clock["t"] = nt
            return ([], list(w) if wr else [], [])

        monkeypatch.setattr(colab_worker.select, "select", _sel)
        with pytest.raises(TimeoutError):
            ws._send_frame(0x1, b"zero", deadline=dl)
        assert seen == [pytest.approx(dl - start_t)] and sk.send_calls == [] and ws._closed is False

    # 5. SSLWantReadError switches select to read-list with exact remaining budget & dirty close.
    clock["t"] = 4000.0
    sk5, ws5 = make_pair()
    sel5: list[tuple[list[Any], list[Any], float]] = []

    def fake_sel5(r: list[Any], w: list[Any], _x: list[Any], to: float) -> tuple[list[Any], list[Any], list[Any]]:
        sel5.append((list(r), list(w), to))
        if len(sel5) == 1:
            clock["t"] += 0.020
            return ([], list(w), [])
        clock["t"] += 0.065
        return (list(r), [], [])

    sk5._send_script = [lambda _d: (clock.__setitem__("t", clock["t"] + 0.020), (_ for _ in ()).throw(ssl.SSLWantReadError("want read")))[1], forbid_send]
    monkeypatch.setattr(colab_worker.select, "select", fake_sel5)
    with pytest.raises(TimeoutError):
        ws5._send_frame(0x1, b"tls-reneg", deadline=4000.100)
    assert sel5 == [([], [sk5], pytest.approx(0.100)), ([sk5], [], pytest.approx(0.060))]
    assert len(sk5.send_calls) == 1 and sk5.gettimeout() is None and ws5._closed is True and sk5.shutdowns == [socket.SHUT_RDWR]

    # 6. Clock reaches exact deadline inside settimeout(0.0): 0 bytes sent, timeout restored, WS intact.
    for prev_timeout in (None, 5.0):
        clock["t"] = 5000.0
        sk6, ws6 = make_pair(prev_timeout)
        sk6._on_settimeout = lambda v: clock.__setitem__("t", 5000.100) if v == 0.0 else None
        sk6._send_script = [forbid_send]
        monkeypatch.setattr(colab_worker.select, "select", lambda _r, w, _x, _to: (clock.__setitem__("t", 5000.099), ([], list(w), []))[1])
        with pytest.raises(TimeoutError, match="WebSocket send timed out"):
            ws6._send_frame(0x1, b"y" * 2400, deadline=5000.100)
        assert sk6.send_calls == [] and sk6.gettimeout() == prev_timeout and sk6.timeout_calls == [0.0, prev_timeout]
        assert ws6._closed is False and sk6.shutdowns == []

    # 7. Partial write then deadline hit inside 2nd settimeout(0.0): 0 2nd send, timeout restored, dirty close.
    clock["t"] = 6000.0
    sk7, ws7 = make_pair(3.5)
    st_count = [0]
    sk7._on_settimeout = lambda v: (st_count.__setitem__(0, st_count[0] + 1), clock.__setitem__("t", 6000.100) if st_count[0] == 2 else None) if v == 0.0 else None
    sk7._send_script = [send_chunk(6000.030, 4096), forbid_send]
    monkeypatch.setattr(colab_worker.select, "select", lambda _r, w, _x, _to: (clock.__setitem__("t", clock["t"] + 0.010), ([], list(w), []))[1])
    with pytest.raises(TimeoutError, match="WebSocket send timed out"):
        ws7._send_frame(0x1, b"z" * 16_000, deadline=6000.100)
    assert len(sk7.send_calls) == 1 and sk7.gettimeout() == 3.5 and ws7._closed is True and sk7.shutdowns == [socket.SHUT_RDWR]


# ---------------------------------------------------------------------------
# Facade CLI & shared sql_core/tables/vars parity
# ---------------------------------------------------------------------------


def test_colab_worker_facade_cli_and_shared_sql_vars_parity() -> None:
    runtime_dir = str(Path(colab_worker.__file__).resolve().parents[1])
    proc = subprocess.run(
        [sys.executable, "-m", "turbobook_runtime.colab_worker", "--api"],
        input='{"action":"auth_status","params":{"token":"facade-tok"}}\n',
        capture_output=True, text=True, env={**os.environ, "PYTHONPATH": runtime_dir}, timeout=10, check=False,
    )
    assert proc.returncode == 0, proc.stderr
    payload = json.loads(proc.stdout)
    assert payload["ok"] is True and payload["data"]["authenticated"] is True and payload["data"]["source"] == "explicit"

    tables_src = Path(colab_worker.__file__).resolve().with_name("tables.py").read_text(encoding="utf-8")
    ns: dict[str, Any] = {}
    exec(tables_src + "\n" + colab_worker._REMOTE_SQL_HELPERS, ns)
    assert ns["_dedupe_column_names"](["a", "a", "b"]) == ["a", "a_1", "b"]
    bound_rows = ns["_build_bound_result"](["a", "b"], ["integer", "integer"], [(1, 2)])
    assert (list(bound_rows.columns) == ["a", "b"]) if hasattr(bound_rows, "columns") else (bound_rows == [{"a": 1, "b": 2}])
    assert ns["_scalar"](Decimal("12.34")) == ("12.34", False)
    assert ns["_scalar"](bytearray(b"hi")) == ("b'hi'", False)
    assert ns["_scalar"](memoryview(b"\xde\xad")) == ("b'\\xde\\xad'", False)

    buf = io.StringIO()
    with redirect_stdout(buf):
        exec(colab_worker._REMOTE_VARS_CODE, {"items": [1, 2, 3], "mapping": {"a": 1, "b": 2}})
    marker = [ln for ln in buf.getvalue().splitlines() if ln.startswith("__TB_VARS__")][-1]
    vars_map = {v["name"]: v for v in json.loads(marker[len("__TB_VARS__") :])}
    assert vars_map["items"]["shape"] == "3" and vars_map["mapping"]["shape"] == "2"
    assert isinstance(vars_map["items"].get("size_bytes"), int) and vars_map["items"]["size_bytes"] > 0


def test_read_bounded_chunks_enforces_deadline_in_loop(monkeypatch: pytest.MonkeyPatch) -> None:
    clock = {"t": 100.0}
    monkeypatch.setattr(colab_worker, "_now", lambda: clock["t"])

    class _SlowChunkStream:
        def __init__(self) -> None:
            self.calls = 0

        def read1(self, _n: int, **_kw: Any) -> bytes:
            self.calls += 1
            clock["t"] += 0.6
            return b"chunk"

    stream = _SlowChunkStream()
    with pytest.raises(TimeoutError, match="deadline"):
        colab_worker._read_bounded_chunks(stream, end=101.0)
    assert stream.calls == 2

    class _PlainStream:
        def __init__(self) -> None:
            self.called = False

        def read(self, _n: int = -1) -> bytes:
            self.called = True
            return b"never"

    plain = _PlainStream()
    with pytest.raises(TimeoutError, match="deadline"):
        colab_worker._read_bounded_chunks(plain, end=101.0)
    assert plain.called is False


def test_colab_api_standalone_import_and_cli_entrypoint(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    import importlib

    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.setenv("XDG_CONFIG_HOME", str(tmp_path / "cfg"))
    mod = importlib.reload(importlib.import_module("runtime.turbobook_runtime.colab_api"))
    assert callable(mod._http_json) and callable(mod._env_dl) and callable(mod._config_dir)
    status = mod.api_auth_status({"token": "tok-standalone"})
    assert status["authenticated"] is True and status["token_present"] is True

    script = Path(colab_worker.__file__).resolve().with_name("colab_api.py")
    proc = subprocess.run(
        [sys.executable, str(script)],
        input=json.dumps({"action": "auth_status", "params": {"token": "tok-cli"}}) + "\n",
        capture_output=True,
        text=True,
        timeout=15,
        check=True,
        env={**os.environ, "HOME": str(tmp_path), "XDG_CONFIG_HOME": str(tmp_path / "cfg")},
    )
    reply = json.loads(proc.stdout.strip())
    assert reply["ok"] is True and reply["data"]["authenticated"] is True and reply["data"]["token_present"] is True
