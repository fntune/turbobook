"""Unit & integration tests for runtime/turbobook_runtime/colab_worker.py."""

import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from contextlib import ExitStack, closing
from pathlib import Path
from typing import Any
from unittest.mock import Mock

import pytest

from runtime.turbobook_runtime import colab_worker

sys.path.insert(0, str(Path(__file__).resolve().parent))
from mock_colab_server import MockColabServer

WORKER = Path(__file__).resolve().parents[1] / "turbobook_runtime" / "colab_worker.py"


def _call_api(action: str, params: dict, env_extra: dict[str, str]) -> dict:
    env = os.environ.copy()
    env.update(env_extra)
    proc = subprocess.run(
        [sys.executable, "-u", str(WORKER), "--api"],
        input=json.dumps({"action": action, "params": params}),
        capture_output=True,
        text=True,
        env=env,
        timeout=20,
        check=True,
    )
    return json.loads(proc.stdout.strip().splitlines()[-1])


class ColabWorkerTests(unittest.TestCase):
    def setUp(self) -> None:
        self.server = MockColabServer()
        self.env_extra = self.server.env_vars()

    def tearDown(self) -> None:
        self.server.close()

    def test_api_auth_specs_runtime_lifecycle_and_file_transfer(self) -> None:
        auth = _call_api("auth_status", {}, self.env_extra)
        self.assertTrue(auth["ok"])
        self.assertTrue(auth["data"]["authenticated"])
        self.assertEqual(auth["data"]["source"], "TURBOBOOK_COLAB_TOKEN")

        specs = _call_api("list_specs", {}, self.env_extra)
        self.assertTrue(specs["ok"], specs)
        self.assertEqual(
            specs["data"]["specs"],
            [
                {"variant": "VARIANT_CPU", "accelerator": "NONE", "shape": "SHAPE_STANDARD"},
                {"variant": "VARIANT_GPU", "accelerator": "T4", "shape": "SHAPE_STANDARD"},
                {"variant": "VARIANT_TPU", "accelerator": "v5e1", "shape": "SHAPE_STANDARD"},
            ],
        )

        created = _call_api(
            "create_runtime",
            {"variant": "VARIANT_GPU", "accelerator": "T4", "shape": "SHAPE_STANDARD"},
            self.env_extra,
        )
        self.assertTrue(created["ok"])
        rt = created["data"]["runtime"]
        rt_name = rt["name"]
        # Raw proxy token must NEVER be returned in sanitized API replies
        self.assertNotIn("token", rt["connectionInfo"])
        self.assertTrue(rt["connectionInfo"]["hasToken"])

        listed = _call_api("list_runtimes", {}, self.env_extra)
        self.assertEqual(len(listed["data"]["runtimes"]), 1)
        self.assertEqual(listed["data"]["runtimes"][0]["name"], rt_name)

        with tempfile.TemporaryDirectory() as td:
            src = Path(td) / "data.csv"
            src.write_bytes(b"a,b\n1,2\n")
            up = _call_api(
                "upload_file",
                {"runtime_name": rt_name, "local_path": str(src), "remote_path": "content/data.csv"},
                self.env_extra,
            )
            self.assertTrue(up["ok"])
            self.assertEqual(up["data"]["bytes"], 8)

            dst = Path(td) / "downloaded.csv"
            down = _call_api(
                "download_file",
                {"runtime_name": rt_name, "remote_path": "content/data.csv", "local_path": str(dst)},
                self.env_extra,
            )
            self.assertTrue(down["ok"])
            self.assertEqual(dst.read_bytes(), b"a,b\n1,2\n")

        deleted = _call_api("delete_runtime", {"runtime_name": rt_name}, self.env_extra)
        self.assertTrue(deleted["ok"])
        self.assertIn(rt_name, self.server.deleted_runtimes)

    def test_api_specs_rejects_an_eligible_spec_without_shape(self) -> None:
        self.server.specs = [
            {"key": {"variant": "VARIANT_GPU", "accelerator": "T4"}, "eligible": True},
        ]

        specs = _call_api("list_specs", {}, self.env_extra)

        self.assertFalse(specs["ok"], specs)
        self.assertIn("shape", specs["error"])

    def test_drive_list_download_conflict_and_create(self) -> None:
        nb_bytes = json.dumps({"nbformat": 4, "nbformat_minor": 5, "metadata": {}, "cells": []}).encode()
        meta = self.server.add_drive_file("Experiment.ipynb", nb_bytes)
        fid = meta["id"]

        listed = _call_api("drive_list", {"query": "Experiment"}, self.env_extra)
        self.assertTrue(listed["ok"])
        self.assertEqual(len(listed["data"]["files"]), 1)
        self.assertEqual(listed["data"]["files"][0]["id"], fid)

        with tempfile.TemporaryDirectory() as td:
            local = Path(td) / "Experiment.ipynb"
            dl = _call_api(
                "drive_download",
                {"file_id": fid, "local_path": str(local)},
                self.env_extra,
            )
            self.assertTrue(dl["ok"])
            self.assertEqual(local.read_bytes(), nb_bytes)

            # Simulate remote edit -> conflict detection on upload without force
            self.server.bump_remote_drive_file(fid, b'{"remote": true}')
            local.write_bytes(b'{"local": true}')
            conflict = _call_api(
                "drive_upload_update",
                {
                    "file_id": fid,
                    "local_path": str(local),
                    "expected_revision_id": "rev-1",
                    "force": False,
                },
                self.env_extra,
            )
            self.assertTrue(conflict["ok"])
            self.assertTrue(conflict["data"]["conflict"])

            # Force push succeeds and bumps revision
            forced = _call_api(
                "drive_upload_update",
                {
                    "file_id": fid,
                    "local_path": str(local),
                    "expected_revision_id": "rev-1",
                    "force": True,
                },
                self.env_extra,
            )
            self.assertTrue(forced["ok"])
            self.assertFalse(forced["data"]["conflict"])
            self.assertEqual(self.server.drive_files[fid]["content"], b'{"local": true}')

            # Create brand-new Drive file
            new_local = Path(td) / "fresh.ipynb"
            new_local.write_bytes(nb_bytes)
            created = _call_api(
                "drive_create",
                {"local_path": str(new_local), "name": "fresh.ipynb"},
                self.env_extra,
            )
            self.assertTrue(created["ok"])
            self.assertEqual(created["data"]["file"]["name"], "fresh.ipynb")

    def test_socketpair_kernel_bridge_execute_stdin_interrupt_vars_complete_and_scrub(self) -> None:
        rt = self.server.create_runtime_record(
            {"variant": "VARIANT_GPU", "accelerator": "T4", "shape": "SHAPE_STANDARD"}
        )
        rt_name = rt["name"]

        parent_sock, child_sock = socket.socketpair()
        env = os.environ.copy()
        env.update(self.env_extra)
        proc = subprocess.Popen(
            [sys.executable, "-u", str(WORKER), str(child_sock.fileno())],
            pass_fds=(child_sock.fileno(),),
            env=env,
        )
        child_sock.close()
        parent_sock.settimeout(15.0)
        reader = parent_sock.makefile("rb")

        def send(obj: dict) -> None:
            parent_sock.sendall((json.dumps(obj) + "\n").encode("utf-8"))

        def recv() -> dict:
            line = reader.readline()
            self.assertTrue(line, "worker closed socket unexpectedly")
            return json.loads(line.decode("utf-8"))

        try:
            # Credentials stay off argv — connect arrives over private socketpair.
            send({"command": "connect", "runtime_name": rt_name})
            ready = recv()
            self.assertEqual(ready["event"], "ready")
            self.assertEqual(ready["version"], 2)
            self.assertTrue(ready.get("kernel_id"))

            # 1. Execute + stdout + execute_result + globals persistence
            send({"command": "execute", "run": "r1", "source": "alpha_var = 41\nprint('hi colab')\nalpha_var + 1"})
            events = []
            while True:
                ev = recv()
                events.append(ev)
                if ev["event"] == "finished":
                    break
            self.assertEqual(events[-1]["outcome"], "succeeded")
            texts = [e["output"].get("text", "") for e in events if e["event"] == "output"]
            self.assertTrue(any("hi colab" in t for t in texts))
            self.assertTrue(any(t == "42" for t in texts))

            # 2. Variable inspection (silent)
            send({"command": "inspect_vars", "request_id": "v1"})
            vars_ev = recv()
            self.assertEqual(vars_ev["event"], "variables")
            self.assertEqual(vars_ev["request_id"], "v1")
            names = [v["name"] for v in vars_ev["variables"]]
            self.assertIn("alpha_var", names)

            # 3. Completions
            send({"command": "complete", "request_id": "c1", "code": "alp", "line": 0, "col": 3})
            comp_ev = recv()
            self.assertEqual(comp_ev["event"], "completions")
            self.assertIn("alpha_var", [i["label"] for i in comp_ev["items"]])

            # 4. Stdin round-trip
            send({"command": "execute", "run": "r2", "source": "who = input('Who? ')\nprint('hello ' + who)"})
            req_ev = recv()
            self.assertEqual(req_ev["event"], "stdin_request")
            self.assertEqual(req_ev["prompt"], "Who? ")
            send({"command": "stdin_reply", "run": "r2", "text": "Colab"})
            ev_out = recv()
            ev_fin = recv()
            self.assertEqual(ev_out["output"]["text"], "hello Colab\n")
            self.assertEqual(ev_fin["outcome"], "succeeded")

            # 5. Error output scrubs OAuth and proxy tokens
            secret = self.server.expected_token
            send({"command": "execute", "run": "r3", "source": f"raise ValueError('leaked Bearer {secret}')"})
            err_out = recv()
            err_fin = recv()
            self.assertEqual(err_out["output"]["type"], "error")
            self.assertNotIn(secret, err_out["output"]["text"])
            self.assertIn("[REDACTED]", err_out["output"]["text"])
            self.assertEqual(err_fin["outcome"], "failed")

            # 6. Interrupt (wait until remote kernel confirms execution started)
            send({"command": "execute", "run": "r4", "source": "_wait_interruptible(10.0)"})
            while True:
                ev = recv()
                if ev["event"] == "output" and "__WAIT_READY__" in (ev["output"].get("text") or ""):
                    break
            send({"command": "interrupt", "run": "r4"})
            while True:
                ev = recv()
                if ev["event"] == "finished":
                    self.assertEqual(ev["outcome"], "interrupted")
                    break

            # 7. SQLite SQL execution over remote Colab kernel
            send({
                "command": "execute_sql",
                "run": "r5",
                "sql": "SELECT 7 AS answer",
                "connection": {"type": "sqlite", "path": ":memory:"},
                "into": "sql_res",
            })
            sql_events = []
            while True:
                ev = recv()
                sql_events.append(ev)
                if ev["event"] == "finished":
                    break
            self.assertEqual(sql_events[-1]["outcome"], "succeeded")
            self.assertTrue(
                any(
                    "application/vnd.turbobook.table+json" in (e.get("output") or {}).get("data", {})
                    for e in sql_events
                    if e["event"] == "output"
                )
            )
        finally:
            reader.close()
            parent_sock.close()
            proc.wait(timeout=5)

        # Disconnecting local bridge must NOT delete the remote Colab runtime!
        self.assertEqual(self.server.deleted_runtimes, [])

    def test_explore_copies_data_to_a_second_kernel_on_the_attached_runtime(self) -> None:
        runtime = self.server.create_runtime_record({"variant": "VARIANT_CPU"})
        host, worker = socket.socketpair()
        host.settimeout(15)
        reader = host.makefile("rb")
        codec = WORKER.with_name("exploration_state.py").read_text()
        proc = subprocess.Popen(
            [sys.executable, "-u", str(WORKER), str(worker.fileno()), codec],
            pass_fds=(worker.fileno(),),
            env={**os.environ, **self.env_extra, "TURBOBOOK_COLAB_EXPLORE": "1"},
        )
        worker.close()

        def send(command: str, **fields: object) -> None:
            host.sendall(json.dumps({"command": command, **fields}).encode() + b"\n")

        def receive() -> dict:
            return json.loads(reader.readline())

        def explore(op: str, **fields: object) -> dict:
            send("exploration_request", request_id=op, action={"op": op, **fields})
            event = receive()
            self.assertEqual(event["event"], "exploration")
            self.assertNotIn("error", event, event)
            return event["result"]

        def output(run: str) -> list[str]:
            texts = []
            while True:
                event = receive()
                self.assertEqual(event["run"], run)
                if event["event"] == "finished":
                    self.assertEqual(event["outcome"], "succeeded", texts)
                    return texts
                texts.append(event["output"]["text"])

        try:
            send("connect", runtime_name=runtime["name"])
            main_id = receive()["kernel_id"]
            send("execute", run="live", source="history = [0.3, 0.2, 0.4]")
            output("live")
            found = {var["name"] for var in explore("inspect_runtime")["variables"]}
            self.assertIn("history", found)
            explore("create_exploration", id="scratch")
            self.assertEqual(len(self.server.runtimes), 1)
            self.assertEqual(len(self.server.kernels), 2)
            copied = explore("import_variables", id="scratch", names=["history"])
            self.assertEqual(copied["imported"], ["history"])
            send(
                "execute_experiment", run="explore", exploration="scratch", names=[],
                source="history.pop()",
            )
            self.assertEqual(output("explore"), ["0.4"])
            explore("close_exploration", id="scratch")
            self.assertEqual(list(self.server.kernels), [main_id])
            send("execute", run="check", source="len(history)")
            self.assertEqual(output("check"), ["3"])
        finally:
            reader.close()
            host.close()
            proc.wait(timeout=5)
        self.assertEqual(self.server.deleted_runtimes, [])


@pytest.mark.parametrize("png", ["Zm9vYmFy\n", ["Zm9v\r\n", "YmFy\n"]])
def test_colab_normalizes_only_png_line_breaks(png: str | list[str]) -> None:
    data = {"image/png": png, "text/plain": "figure\ncaption\n"}
    output = colab_worker._jupyter_output_to_turbobook("display_data", {"data": data}, [])
    assert output is not None
    assert output["data"] == {"image/png": "Zm9vYmFy", "text/plain": "figure\ncaption\n"}


@pytest.mark.parametrize("remaining", [["live"], ["live", "child"], [], ["live", ""]])
def test_colab_checks_kernel_removal_after_lost_response(
    monkeypatch: pytest.MonkeyPatch, remaining: list[str]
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
        parent.proxy_url = "https://test.invalid"
        parent.kernel_id = "live"
        parent.exploration_enabled = True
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
    "stage", ["create_response", "websocket", "import", "websocket_error", "import_error", "live_id"]
)
def test_explore_deletes_child_kernel_on_disconnect_or_setup_error(
    monkeypatch: pytest.MonkeyPatch, stage: str
) -> None:
    started = threading.Event()
    release = threading.Event()
    experiment_done = threading.Event()
    shutdown = stage in {"create_response", "websocket", "import"}
    kernels: set[str] = set()
    deleted: list[str] = []
    expected_deletions = [] if stage == "live_id" else ["explore"]
    proxy_url = "http://127.0.0.1:1"

    def hold_operation() -> None:
        started.set()
        assert release.wait(5), "Test did not release the remote operation"

    def http_request(method: str, url: str, **_options: object) -> dict[str, str]:
        if method == "POST" and url == f"{proxy_url}/api/kernels":
            if kernels and stage == "live_id":
                return {"id": "live"}
            kernel_id = "explore" if kernels else "live"
            kernels.add(kernel_id)
            if stage == "create_response" and kernel_id == "explore":
                hold_operation()
            return {"id": kernel_id}
        if method == "DELETE":
            kernel_id = url.rsplit("/", 1)[-1]
            deleted.append(kernel_id)
            kernels.discard(kernel_id)
            return {}
        raise AssertionError(f"Unexpected {method} request to {url}")

    def websocket(url: str, **_options: object) -> Mock:
        if "/api/kernels/explore/" in url:
            if stage == "websocket":
                hold_operation()
            if stage == "websocket_error":
                raise OSError("WebSocket handshake failed for mock-token")
        closed = threading.Event()

        def recv_text() -> None:
            closed.wait(5)
            return None

        return Mock(recv_text=Mock(side_effect=recv_text), close=Mock(side_effect=closed.set))

    def import_variables(
        _bridge: colab_worker._ColabKernelBridge,
        _child: colab_worker._ColabKernelBridge,
        _names: list[str],
    ) -> dict[str, object]:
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
        handle_experiment = bridge._handle_experiment

        def track_experiment(run: str, identifier: str, source: str, names: list[str]) -> None:
            try:
                handle_experiment(run, identifier, source, names)
            finally:
                experiment_done.set()

        monkeypatch.setattr(bridge, "_handle_experiment", track_experiment)
        worker = threading.Thread(target=bridge.serve, daemon=True)
        worker.start()

        def send(command: str, **fields: object) -> None:
            host.sendall(json.dumps({"command": command, **fields}).encode() + b"\n")

        disconnected = False
        try:
            send("connect", proxy_url=proxy_url, proxy_token="mock-token")
            assert json.loads(reader.readline())["kernel_id"] == "live"
            send(
                "execute_experiment",
                run="test",
                exploration="",
                source="print('not reached')",
                names=["value"] if stage in {"import", "import_error"} else [],
            )
            if shutdown:
                assert started.wait(2)
                host.shutdown(socket.SHUT_RDWR)
                disconnected = True
                assert bridge.stop_event.wait(2)
                if stage == "create_response":
                    release.set()
                worker.join(timeout=2)
                assert not worker.is_alive(), "Worker waited for remote Explore setup"
            else:
                output = json.loads(reader.readline())["output"]
                assert output["type"] == "error"
                if stage == "websocket_error":
                    assert "could not connect to the Explore kernel" in output["text"]
                    assert "mock-token" not in output["text"]
                assert json.loads(reader.readline())["outcome"] == "failed"
                assert experiment_done.wait(2)
            assert deleted == expected_deletions
            assert kernels == {"live"}
        finally:
            release.set()
            if not disconnected:
                host.shutdown(socket.SHUT_RDWR)
            worker.join(timeout=5)
        assert experiment_done.wait(2)
        assert not worker.is_alive()
        assert deleted == expected_deletions
        assert kernels == {"live"}


@pytest.mark.parametrize("status", [None, 504, 403])
def test_explore_prevents_a_retry_after_unconfirmed_create(
    monkeypatch: pytest.MonkeyPatch, status: int | None,
) -> None:
    request = Mock(side_effect=colab_worker._HttpRequestError("Create response lost", status))
    monkeypatch.setattr(colab_worker, "_http_json", request)
    channel = Mock(recv_text=Mock(return_value=None))
    monkeypatch.setattr(colab_worker, "_WebSocketClient", Mock(return_value=channel))

    with socket.socket() as connection:
        bridge = colab_worker._ColabKernelBridge(connection, snapshot_codec="codec")
        bridge.proxy_url = "https://test.invalid"
        bridge.kernel_id = "live"

        message = "Colab rejected" if status == 403 else "Colab did not confirm"
        with pytest.raises(RuntimeError, match=message):
            bridge._new_exploration()
        assert not bridge._exploration_kernels

        request.side_effect = None
        request.return_value = {"id": "explore"}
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

    def request(
        method: str, target: str, **_options: object,
    ) -> dict[str, str] | list[dict[str, str]]:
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
    channel = Mock(recv_text=Mock(return_value=None))
    monkeypatch.setattr(colab_worker, "_WebSocketClient", Mock(return_value=channel))
    with socket.socket() as connection:
        bridge = colab_worker._ColabKernelBridge(connection, snapshot_codec="codec")
        bridge.proxy_url = "https://test.invalid"
        bridge.kernel_id = "live"
        bridge.exploration_enabled = True
        bridge._exploration_action({"op": "create_exploration", "id": "old"})

        with pytest.raises(RuntimeError, match="Delete failed"):
            bridge._exploration_action({"op": "close_exploration", "id": "old"})
        create = {"op": "create_exploration", "id": "new"}
        with pytest.raises(RuntimeError, match="could not release the previous Explore kernel"):
            bridge._exploration_action(create)
        assert calls == [
            ("POST", url), ("DELETE", old_kernel), ("GET", url), ("DELETE", old_kernel), ("GET", url),
        ]

        fail_delete = False
        assert bridge._exploration_action(create)["id"] == "new"
        assert calls[-2:] == [("DELETE", old_kernel), ("POST", url)]
        assert set(bridge.explorations) == {"new"}
        bridge._exploration_action({"op": "close_exploration", "id": "new"})
        assert calls[-1] == ("DELETE", f"{url}/new")


def test_clean_ws_close_notifies_disconnect_only_for_unexpected_primary_close() -> None:
    # 1. Unexpected clean WS close on primary bridge emits startup_error and fails active run.
    with socket.socket() as conn:
        bridge = colab_worker._ColabKernelBridge(conn)
        bridge.ws = Mock(recv_text=Mock(return_value=None))
        bridge._active_run = "r1"
        bridge._ws_reader_loop()
        assert bridge._active_outcome == "failed"
        ev = bridge.events.get_nowait()
        assert ev is not None and ev["event"] == "startup_error"
        assert "closed" in ev["message"].lower()

    # 2. Child exploration bridge clean close does NOT emit startup_error to main event stream.
    with socket.socket() as conn:
        child = colab_worker._ColabKernelBridge(conn, exploration=True)
        child.ws = Mock(recv_text=Mock(return_value=None))
        child._ws_reader_loop()
        assert child.events.empty()

    # 3. Intentional shutdown (stop_event set) does NOT emit startup_error.
    with socket.socket() as conn:
        bridge = colab_worker._ColabKernelBridge(conn)
        bridge.ws = Mock(recv_text=Mock(return_value=None))
        bridge.stop_event.set()
        bridge._ws_reader_loop()
        assert bridge.events.empty()


def test_colab_sql_parity_and_schema_introspection(tmp_path: Path) -> None:
    with closing(MockColabServer()) as server:
        rt = server.create_runtime_record({"variant": "VARIANT_CPU"})
        host, child = socket.socketpair()
        host.settimeout(15)
        env = {**os.environ, **server.env_vars()}
        proc = subprocess.Popen(
            [sys.executable, "-u", str(WORKER), str(child.fileno())],
            pass_fds=(child.fileno(),),
            env=env,
        )
        child.close()
        reader = host.makefile("rb")

        def send(obj: dict[str, Any]) -> None:
            host.sendall((json.dumps(obj) + "\n").encode("utf-8"))

        def recv() -> dict[str, Any]:
            line = reader.readline()
            assert line, "colab worker disconnected"
            return json.loads(line.decode("utf-8"))

        def run_sql(run: str, sql: str, conn: dict[str, Any], into: str | None = None) -> tuple[list[dict[str, Any]], str]:
            send({"command": "execute_sql", "run": run, "sql": sql, "connection": conn, "into": into})
            outs = []
            while True:
                ev = recv()
                if ev["event"] == "finished":
                    return outs, ev["outcome"]
                if ev["event"] == "output":
                    outs.append(ev["output"])

        try:
            send({"command": "connect", "runtime_name": rt["name"]})
            assert recv()["event"] == "ready"

            mem = {"type": "sqlite", "path": ":memory:"}
            # Multi-statement SQLite persists :memory: table across cells.
            outs, outcome = run_sql(
                "s1",
                "CREATE TABLE t (id INTEGER, raw BLOB, num REAL); "
                "INSERT INTO t VALUES (1, X'deadbeef', 9e999), (2, X'0102', 3.5); "
                "SELECT id, raw, num FROM t ORDER BY id;",
                mem,
            )
            assert outcome == "succeeded", outs
            tbl = json.loads(outs[0]["data"]["application/vnd.turbobook.table+json"])
            assert tbl["rows"][0][0] == 1
            assert "deadbeef" in tbl["rows"][0][1] or "\\xde" in tbl["rows"][0][1]
            # Infinity/NaN serialized safely as null (valid JSON).
            assert tbl["rows"][0][2] is None
            assert tbl["rows"][1][2] == 3.5
            # SQLite column type inference matches local worker (not all "text").
            assert [c["dtype"] for c in tbl["columns"]] == ["integer", "blob", "real"]

            # Failed multi-statement rolls back uncommitted writes on :memory: SQLite.
            _, fail_out = run_sql("s2", "INSERT INTO t VALUES (3, X'00', 1.0); SELECT * FROM nope;", mem)
            assert fail_out == "failed"
            outs, outcome = run_sql("s3", "SELECT COUNT(*) AS n FROM t", mem)
            assert outcome == "succeeded"
            assert json.loads(outs[0]["data"]["application/vnd.turbobook.table+json"])["rows"] == [[2]]

            # Wide >32-column query slices BOTH columns and every row to 32 items.
            wide_sql = "SELECT " + ", ".join(f"{i} AS c{i}" for i in range(40))
            outs, outcome = run_sql("s4", wide_sql, mem)
            assert outcome == "succeeded", outs
            wide_tbl = json.loads(outs[0]["data"]["application/vnd.turbobook.table+json"])
            assert wide_tbl["total_columns"] == 40
            assert wide_tbl["omitted_columns"] == 8
            assert len(wide_tbl["columns"]) == 32
            assert len(wide_tbl["rows"][0]) == 32

            # Bounded fetchmany when into is None vs exact 100 rows vs full rows when into is set.
            many_sql = "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c WHERE n < 150) SELECT n FROM c"
            outs, outcome = run_sql("s5", many_sql, mem)
            assert outcome == "succeeded"
            many_tbl = json.loads(outs[0]["data"]["application/vnd.turbobook.table+json"])
            assert len(many_tbl["rows"]) == 100 and many_tbl["total_rows"] == 100
            assert many_tbl["row_count_exact"] is False and many_tbl["has_more"] is True
            assert "100+ rows" in outs[0]["data"]["text/plain"]

            exact_sql = "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c WHERE n < 100) SELECT n FROM c"
            outs, outcome = run_sql("s5b", exact_sql, mem)
            assert outcome == "succeeded"
            exact_tbl = json.loads(outs[0]["data"]["application/vnd.turbobook.table+json"])
            assert len(exact_tbl["rows"]) == 100 and exact_tbl["total_rows"] == 100
            assert exact_tbl["row_count_exact"] is True and exact_tbl["has_more"] is False

            outs, outcome = run_sql("s6", many_sql, mem, into="full_res")
            assert outcome == "succeeded"
            full_tbl = json.loads(outs[0]["data"]["application/vnd.turbobook.table+json"])
            assert full_tbl["total_rows"] == 150 and full_tbl["omitted_rows"] == 50
            assert full_tbl["row_count_exact"] is True and full_tbl["has_more"] is False

            # introspect_schema returns real :memory: SQLite tables.
            send({"command": "introspect_schema", "request_id": "sch1", "connection": mem})
            sch = recv()
            assert sch["event"] == "schema" and sch["request_id"] == "sch1"
            assert sch["tables"] == [{
                "name": "t",
                "catalog": None,
                "schema": "main",
                "table": "t",
                "columns": [
                    {"name": "id", "dtype": "INTEGER"},
                    {"name": "raw", "dtype": "BLOB"},
                    {"name": "num", "dtype": "REAL"},
                ],
            }]

            # introspect_schema on nonexistent file returns [] without creating the file.
            missing = tmp_path / "never_created.sqlite"
            send({"command": "introspect_schema", "request_id": "sch2", "connection": {"type": "sqlite", "path": str(missing)}})
            sch2 = recv()
            assert sch2["tables"] == [] and not sch2.get("error")
            assert not missing.exists()

            # Unsupported backend returns explicit error.
            send({"command": "introspect_schema", "request_id": "sch3", "connection": {"type": "postgres"}})
            sch3 = recv()
            assert sch3["tables"] == [] and "DuckDB and SQLite" in sch3["error"]

            # DuckDB DECIMAL & BLOB (bytearray/memoryview) format cleanly via shared tables.py.
            ddb_mem = {"type": "duckdb", "path": ":memory:"}
            outs, outcome = run_sql("s-dec", "SELECT CAST(12.34 AS DECIMAL(10, 2)) AS price, '\\xDE\\xAD'::BLOB AS raw", ddb_mem)
            assert outcome == "succeeded", outs
            dec_tbl = json.loads(outs[0]["data"]["application/vnd.turbobook.table+json"])
            assert dec_tbl["rows"][0][0] == "12.34"
            assert "\\xde\\xad" in dec_tbl["rows"][0][1]
        finally:
            reader.close()
            host.close()
            proc.wait(timeout=5)

    # _table_source extracts tables.py when Rust passes COLAB_FORMATTERS (even without disk fallback).
    tables_src = WORKER.with_name("tables.py").read_text(encoding="utf-8")
    charts_src = WORKER.with_name("charts.py").read_text(encoding="utf-8")
    with socket.socket() as conn:
        bridge = colab_worker._ColabKernelBridge(
            conn, chart_formatter=tables_src + "\nregister_table_formatter(shell)\n" + charts_src
        )
        assert bridge._table_source() == tables_src


def test_colab_png_budget_error_bounds_and_writer_loop_resilience() -> None:
    import base64

    # 1.5 MiB raw PNG (~2 MiB base64) stays intact (no base64 truncation).
    medium_b64 = "A" * (1500 * 1024 * 4 // 3)
    out_ok = colab_worker._jupyter_output_to_turbobook(
        "display_data", {"data": {"image/png": medium_b64, "text/plain": "fig"}}, []
    )
    assert out_ok is not None
    assert out_ok["data"]["image/png"] == medium_b64

    # Exact 2 MiB raw PNG (2,097,152 bytes, base64 ends with '=') is accepted.
    exact_b64 = base64.b64encode(b"\x00" * colab_worker.MAX_PNG_BYTES).decode("ascii")
    out_exact = colab_worker._jupyter_output_to_turbobook(
        "display_data", {"data": {"image/png": exact_b64, "text/plain": "exact"}}, []
    )
    assert out_exact is not None
    assert out_exact["data"]["image/png"] == exact_b64

    # 2 MiB + 1 byte raw PNG (2,097,153 bytes, SAME b64 length without '=') MUST be rejected!
    plus1_b64 = base64.b64encode(b"\x00" * (colab_worker.MAX_PNG_BYTES + 1)).decode("ascii")
    assert len(plus1_b64) == len(exact_b64) == colab_worker.MAX_PNG_B64_BYTES
    out_plus1 = colab_worker._jupyter_output_to_turbobook(
        "display_data", {"data": {"image/png": plus1_b64, "text/plain": "plus1"}}, []
    )
    assert out_plus1 is not None
    assert "image/png" not in out_plus1["data"]
    assert "exceeds 2 MiB limit" in out_plus1["data"]["text/plain"]

    # Oversized >2 MiB raw PNG is cleanly omitted with explanation instead of corrupting base64.
    oversized_b64 = "A" * (colab_worker.MAX_PNG_B64_BYTES + 100)
    out_big = colab_worker._jupyter_output_to_turbobook(
        "display_data", {"data": {"image/png": oversized_b64, "text/plain": "bigfig"}}, []
    )
    assert out_big is not None
    assert "image/png" not in out_big["data"]
    assert "exceeds 2 MiB limit" in out_big["data"]["text/plain"]

    # Huge error evalue & traceback are bounded.
    err = colab_worker._jupyter_output_to_turbobook(
        "error",
        {
            "ename": "RuntimeError",
            "evalue": "E" * 50_000,
            "traceback": [f"line {i} " + "x" * 5000 for i in range(60)],
        },
        [],
    )
    assert err is not None
    assert len(err["evalue"].encode("utf-8")) <= colab_worker.MAX_EVALUE_BYTES
    assert len(err["traceback"]) == colab_worker.MAX_TB_LINES
    assert all(len(line.encode("utf-8")) <= colab_worker.MAX_TB_LINE_BYTES for line in err["traceback"])

    # _writer_loop survives NaN / non-serializable events and keeps delivering subsequent events.
    host, child = socket.socketpair()
    host.settimeout(5)
    try:
        bridge = colab_worker._ColabKernelBridge(child)
        writer = threading.Thread(target=bridge._writer_loop, daemon=True)
        writer.start()
        bridge.events.put({"event": "output", "run": "r1", "output": {"type": "stdout", "bad": float("nan")}})
        bridge.events.put({"event": "finished", "run": "r1", "outcome": "succeeded"})
        bridge.events.put(None)
        reader = host.makefile("rb")
        ev1 = json.loads(reader.readline())
        ev2 = json.loads(reader.readline())
        assert ev1["event"] == "output" and ev1["output"]["type"] == "error"
        assert ev2 == {"event": "finished", "run": "r1", "outcome": "succeeded"}
        reader.close()
        writer.join(timeout=3)
    finally:
        host.close()
        child.close()


def test_colab_early_interrupt_and_stdin_run_guard() -> None:
    with socket.socket() as conn:
        bridge = colab_worker._ColabKernelBridge(conn)
        bridge.ws = Mock()
        # Early interrupt before _handle_execute runs skips remote execution completely.
        bridge._interrupt_run("early-run")
        bridge._handle_execute("early-run", "print('should not run')")
        bridge.ws.send_text.assert_not_called()
        fin = bridge.events.get_nowait()
        assert fin is not None and fin["event"] == "finished" and fin["outcome"] == "interrupted"

        # Early interrupt during experiment setup stops before creating exploration kernel.
        bridge.exploration_enabled = True
        bridge._new_exploration = Mock(side_effect=AssertionError("should not create kernel"))
        bridge._interrupt_run("exp-early")
        bridge._handle_experiment("exp-early", "", "1 + 1", [])
        fin2 = bridge.events.get_nowait()
        assert fin2 is not None and fin2["event"] == "finished" and fin2["outcome"] == "interrupted"

        # stdin_reply ignores mismatched run ID and accepts matching run ID.
        bridge._stdin_waiting_run = "run-A"
        bridge._handle_stdin_reply("wrong", run="run-B")
        bridge.ws.send_text.assert_not_called()
        bridge._handle_stdin_reply("right", run="run-A")
        bridge.ws.send_text.assert_called_once()


def test_colab_keyring_no_argv_secret_linux_secret_tool_and_atomic_write(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    import ctypes
    import time

    # >2,500-byte OAuth JSON exceeds `security -i`'s 4 KiB hex-line buffer; Security.framework handles it!
    secret_json = json.dumps({
        "access_token": "tok-super-secret-" + "X" * 2400,
        "refresh_token": "ref-secret-" + "Y" * 400,
    })
    assert len(secret_json.encode("utf-8")) > 2500
    calls: list[tuple[list[str], str | None]] = []

    def fake_run(args: list[str], **kwargs: Any) -> Any:
        calls.append((list(args), kwargs.get("input")))
        return Mock(returncode=0, stdout="", stderr="")

    monkeypatch.setattr(colab_worker.subprocess, "run", fake_run)

    # macOS: uses Security.framework ctypes API directly (ZERO subprocess calls, arbitrary length).
    if sys.platform == "darwin":
        assert colab_worker._macos_keychain() is not None

    store: dict[tuple[bytes, bytes], bytes] = {}
    items_by_id: dict[int, tuple[bytes, bytes]] = {}
    freed_ptrs: list[int] = []
    released_items: list[int] = []
    buffers: dict[int, Any] = {}
    next_id = [100]

    class FakeSec:
        def SecKeychainAddGenericPassword(
            self, _kc: Any, sl: int, svc: bytes, al: int, acct: bytes, dl: int, data: bytes, _out: Any,
        ) -> int:
            key = (svc[:sl], acct[:al])
            if key in store:
                return -25299  # errSecDuplicateItem
            store[key] = data[:dl]
            return 0

        def SecKeychainFindGenericPassword(
            self, _kc: Any, sl: int, svc: bytes, al: int, acct: bytes, plen: Any, pdata: Any, item: Any,
        ) -> int:
            key = (svc[:sl], acct[:al])
            if key not in store:
                return -25300  # errSecItemNotFound
            val = store[key]
            if plen is not None and pdata is not None:
                buf = ctypes.create_string_buffer(val, len(val))
                addr = ctypes.addressof(buf)
                buffers[addr] = buf
                plen._obj.value = len(val)
                pdata._obj.value = addr
            if item is not None:
                next_id[0] += 1
                items_by_id[next_id[0]] = key
                item._obj.value = next_id[0]
            return 0

        def SecKeychainItemModifyAttributesAndData(
            self, item: Any, _attr: Any, dl: int, data: bytes,
        ) -> int:
            key = items_by_id[item.value]
            store[key] = data[:dl]
            return 0

        def SecKeychainItemDelete(self, item: Any) -> int:
            key = items_by_id[item.value]
            store.pop(key, None)
            return 0

        def SecKeychainItemFreeContent(self, _attr: Any, pdata: Any) -> int:
            freed_ptrs.append(pdata.value)
            buffers.pop(pdata.value, None)
            return 0

    class FakeCF:
        def CFRelease(self, item: Any) -> None:
            released_items.append(item.value)

    monkeypatch.setattr(colab_worker.sys, "platform", "darwin")
    monkeypatch.setattr(colab_worker, "_macos_keychain", lambda: (FakeSec(), FakeCF()))
    assert colab_worker._write_keyring_secret("turbobook-google-oauth", "oauth_token", secret_json)
    assert calls == []  # NO subprocess / `security -i` spawned!
    assert colab_worker._read_keyring_secret("turbobook-google-oauth", "oauth_token") == secret_json

    # Duplicate write updates existing entry via SecKeychainItemModifyAttributesAndData.
    updated_json = json.dumps({"access_token": "tok-new-" + "Z" * 2800})
    assert colab_worker._write_keyring_secret("turbobook-google-oauth", "oauth_token", updated_json)
    assert colab_worker._read_keyring_secret("turbobook-google-oauth", "oauth_token") == updated_json
    assert released_items and freed_ptrs

    # Fallback file save deletes any stale keychain entry so the newer fallback file wins on read!
    monkeypatch.setenv("TURBOBOOK_CONFIG_DIR", str(tmp_path))
    monkeypatch.setattr(colab_worker, "_write_keyring_secret", lambda *_a: False)
    colab_worker._save_custom_oauth_token({"access_token": "fallback-fresh-token", "expiry": time.time() + 3600})
    assert colab_worker._read_keyring_secret("turbobook-google-oauth", "oauth_token") is None
    tok, _meta = colab_worker._resolve_custom_oauth_token() or ("", {})
    assert tok == "fallback-fresh-token"
    monkeypatch.undo()
    monkeypatch.setattr(colab_worker.subprocess, "run", fake_run)

    # Linux: secret-tool store via stdin and secret-tool clear on logout.
    monkeypatch.setattr(colab_worker.sys, "platform", "linux")
    monkeypatch.setattr(colab_worker.shutil, "which", lambda name: "/usr/bin/secret-tool" if name == "secret-tool" else None)
    assert colab_worker._write_keyring_secret("turbobook-google-oauth", "oauth_token", secret_json)
    argv, stdin_data = calls[-1]
    assert argv[:2] == ["secret-tool", "store"]
    assert "tok-super-secret" not in " ".join(argv)
    assert stdin_data == secret_json

    monkeypatch.setenv("TURBOBOOK_CONFIG_DIR", str(tmp_path))
    assert colab_worker._api_auth_logout({}) == {"logged_out": True}
    assert calls[-1][0][:2] == ["secret-tool", "clear"]
    assert colab_worker.KEYRING_TB_SERVICE in calls[-1][0]
    assert colab_worker.KEYRING_COLAB_CLI_SERVICE not in calls[-1][0]

    # Linux already-signed-out: `secret-tool clear` exits 1 with empty stderr and `lookup` confirms absent -> succeeds!
    def fake_already_signed_out(args: list[str], **_kw: Any) -> Any:
        if args[:2] == ["secret-tool", "clear"]:
            return Mock(returncode=1, stdout="", stderr="")
        if args[:2] == ["secret-tool", "lookup"]:
            return Mock(returncode=1, stdout="", stderr="")
        raise AssertionError(args)

    monkeypatch.setattr(colab_worker.subprocess, "run", fake_already_signed_out)
    assert colab_worker._api_auth_logout({}) == {"logged_out": True}

    # Linux genuine OS/keyring error (non-empty stderr) still raises RuntimeError!
    monkeypatch.setattr(
        colab_worker.subprocess,
        "run",
        lambda *_a, **_kw: Mock(returncode=1, stdout="", stderr="Cannot autolaunch D-Bus without X11"),
    )
    with pytest.raises(RuntimeError, match="Could not remove saved Google OAuth credentials"):
        colab_worker._api_auth_logout({})

    # Linux clear exits 1 with empty stderr while secret still exists on lookup -> raises RuntimeError!
    def fake_still_present(args: list[str], **_kw: Any) -> Any:
        if args[:2] == ["secret-tool", "clear"]:
            return Mock(returncode=1, stdout="", stderr="")
        return Mock(returncode=0, stdout='{"access_token":"still-there"}', stderr="")

    monkeypatch.setattr(colab_worker.subprocess, "run", fake_still_present)
    with pytest.raises(RuntimeError, match="Could not remove saved Google OAuth credentials"):
        colab_worker._api_auth_logout({})

    # Atomic private write sets 0o600 and cleans up temp file on replace failure.
    dest = tmp_path / "tok.json"
    colab_worker._write_atomic_file(dest, b'{"ok":1}', mode=0o600)
    assert (dest.stat().st_mode & 0o777) == 0o600
    assert dest.read_bytes() == b'{"ok":1}'

    dir_target = tmp_path / "is_a_dir"
    dir_target.mkdir()
    with pytest.raises(OSError):
        colab_worker._write_atomic_file(dir_target, b"data", mode=0o600)
    assert not list(tmp_path.glob(".*.tmp"))


def test_pkce_oauth_ignores_favicon_and_keeps_first_callback(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    import urllib.parse
    import urllib.request

    monkeypatch.setenv("TURBOBOOK_CONFIG_DIR", str(tmp_path))
    (tmp_path / "google-oauth.json").write_text(
        json.dumps({"installed": {"client_id": "cid-123"}}), encoding="utf-8"
    )
    monkeypatch.setattr(colab_worker, "_write_keyring_secret", lambda *_a: False)
    monkeypatch.setattr(colab_worker, "_delete_keyring_secret", lambda *_a: True)

    def fake_browser(url: str) -> bool:
        qs = urllib.parse.parse_qs(urllib.parse.urlsplit(url).query)
        redirect = qs["redirect_uri"][0]
        state = qs["state"][0]
        origin = redirect.rsplit("/callback", 1)[0]

        def drive_requests() -> None:
            # 1. Pre-callback /favicon.ico returns 404 without aborting login.
            try:
                urllib.request.urlopen(f"{origin}/favicon.ico", timeout=3)
            except urllib.error.HTTPError as err:
                assert err.code == 404
            # 2. Legitimate OAuth callback succeeds.
            with urllib.request.urlopen(f"{redirect}?state={state}&code=auth-code-xyz", timeout=3) as r:
                assert r.status == 200
            # 3. Post-callback /favicon.ico and bogus callback cannot overwrite result_box.
            for extra in (f"{origin}/favicon.ico", f"{redirect}?state=wrong&error=evil"):
                try:
                    urllib.request.urlopen(extra, timeout=3)
                except Exception:
                    pass

        threading.Thread(target=drive_requests, daemon=True).start()
        return True

    class FakeResp:
        def __enter__(self) -> "FakeResp":
            return self

        def __exit__(self, *_a: object) -> None:
            pass

        def read(self) -> bytes:
            return json.dumps({"access_token": "at-ok", "expires_in": 3600}).encode("utf-8")

    orig_urlopen = urllib.request.urlopen

    def fake_urlopen(req: Any, *args: Any, **kwargs: Any) -> Any:
        if isinstance(req, urllib.request.Request) and req.full_url == colab_worker._oauth_token_url():
            return FakeResp()
        return orig_urlopen(req, *args, **kwargs)

    monkeypatch.setattr(colab_worker.webbrowser, "open", fake_browser)
    monkeypatch.setattr(urllib.request, "urlopen", fake_urlopen)
    result = colab_worker._run_pkce_oauth_login()
    assert result == {"authenticated": True, "source": "turbobook-oauth"}
    tok_file = tmp_path / "google-oauth-token.json"
    assert (tok_file.stat().st_mode & 0o777) == 0o600
    assert json.loads(tok_file.read_text(encoding="utf-8"))["access_token"] == "at-ok"


def test_websocket_fragment_limits_and_interleaved_ping(monkeypatch: pytest.MonkeyPatch) -> None:
    import struct

    def make_server_frame(opcode: int, payload: bytes, *, fin: bool = True) -> bytes:
        b0 = (0x80 if fin else 0) | (opcode & 0x0F)
        n = len(payload)
        if n < 126:
            return bytes([b0, n]) + payload
        if n < 65536:
            return bytes([b0, 126]) + struct.pack("!H", n) + payload
        return bytes([b0, 127]) + struct.pack("!Q", n) + payload

    # 1. Interleaved Ping inside fragmented text succeeds and responds with Pong.
    s_srv, s_cli = socket.socketpair()
    try:
        ws = colab_worker._WebSocketClient.__new__(colab_worker._WebSocketClient)
        ws._sock = s_cli
        ws._leftover = b""
        ws._send_lock = threading.Lock()
        ws._closed = False

        s_srv.sendall(
            make_server_frame(0x1, b"hel", fin=False)
            + make_server_frame(0x9, b"ping", fin=True)
            + make_server_frame(0x0, b"lo", fin=True)
        )
        assert ws.recv_text() == "hello"
        pong_hdr = s_srv.recv(2)
        assert (pong_hdr[0] & 0x0F) == 0xA

        # 2. Cumulative fragment bytes exceeding MAX_FRAME_BYTES are rejected.
        monkeypatch.setattr(colab_worker, "MAX_FRAME_BYTES", 10)
        s_srv.sendall(
            make_server_frame(0x1, b"123456", fin=False)
            + make_server_frame(0x0, b"78901", fin=True)
        )
        with pytest.raises(RuntimeError, match="WebSocket message too large"):
            ws.recv_text()

        # 3. Unexpected continuation frame without initial data frame is rejected.
        s_srv.sendall(make_server_frame(0x0, b"orphan", fin=True))
        with pytest.raises(RuntimeError, match="Unexpected WebSocket continuation"):
            ws.recv_text()
    finally:
        s_srv.close()
        s_cli.close()


def test_colab_polars_vars_and_bounded_repr() -> None:
    import contextlib
    import io

    pl = pytest.importorskip("polars")
    pd = pytest.importorskip("pandas")
    ns: dict[str, Any] = {
        "pl_df": pl.DataFrame({"a": [1, 2], "b": ["x", "y"]}),
        "dup_pd": pd.DataFrame([[1, 2]], columns=["v", "v"]),
        "huge": list(range(100_000)),
    }
    buf = io.StringIO()
    with contextlib.redirect_stdout(buf):
        exec(colab_worker._REMOTE_VARS_CODE, ns)
    line = next(ln for ln in buf.getvalue().splitlines() if ln.startswith("__TB_VARS__"))
    by_name = {v["name"]: v for v in json.loads(line[len("__TB_VARS__") :])}
    assert by_name["pl_df"]["columns"] == [["a", "Int64"], ["b", "String"]]
    assert len(by_name["dup_pd"]["columns"]) == 2
    assert "..." in by_name["huge"]["preview"] and len(by_name["huge"]["preview"]) <= 160


def test_colab_proxy_refresh_propagates_to_exploration_children(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(colab_worker, "_http_json", Mock(return_value={"id": "child-k"}))
    closed = threading.Event()
    monkeypatch.setattr(
        colab_worker,
        "_WebSocketClient",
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
            assert child.proxy_url == "https://new.invalid"
            assert child.proxy_token == "tok-2"
        finally:
            closed.set()
            parent._cleanup_exploration(child)


def test_drive_upload_conflict_modified_time_fallback_and_missing_meta_refusal(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    local = tmp_path / "nb.ipynb"
    local.write_text("{}", encoding="utf-8")
    monkeypatch.setattr(colab_worker, "resolve_access_token", lambda _t=None: ("tok", {}))
    patch_mock = Mock(return_value={"id": "f1", "modifiedTime": "2026-01-02T00:00:00Z"})
    monkeypatch.setattr(colab_worker, "_http_json", patch_mock)

    # Remote omits headRevisionId but modifiedTime changed -> must detect conflict!
    monkeypatch.setattr(
        colab_worker,
        "api_drive_get_meta",
        lambda _p: {"file": {"id": "f1", "modifiedTime": "2026-01-02T00:00:00Z"}},
    )
    res = colab_worker.api_drive_upload_update({
        "file_id": "f1",
        "local_path": str(local),
        "expected_revision_id": "rev-1",
        "expected_modified_time": "2026-01-01T00:00:00Z",
    })
    assert res["conflict"] is True
    patch_mock.assert_not_called()

    # Remote omits BOTH headRevisionId and modifiedTime -> refuse overwrite!
    monkeypatch.setattr(colab_worker, "api_drive_get_meta", lambda _p: {"file": {"id": "f1"}})
    res2 = colab_worker.api_drive_upload_update({
        "file_id": "f1",
        "local_path": str(local),
        "expected_revision_id": "rev-1",
        "expected_modified_time": "2026-01-01T00:00:00Z",
    })
    assert res2["conflict"] is True
    patch_mock.assert_not_called()

    # Remote omits headRevisionId and modifiedTime matches -> allow upload.
    monkeypatch.setattr(
        colab_worker,
        "api_drive_get_meta",
        lambda _p: {"file": {"id": "f1", "modifiedTime": "2026-01-01T00:00:00Z"}},
    )
    res3 = colab_worker.api_drive_upload_update({
        "file_id": "f1",
        "local_path": str(local),
        "expected_revision_id": "rev-1",
        "expected_modified_time": "2026-01-01T00:00:00Z",
    })
    assert res3["conflict"] is False
    patch_mock.assert_called_once()


def test_colab_named_memory_isolation_returning_commit_splitter_duckdb_and_schemas(tmp_path: Path) -> None:
    pytest.importorskip("duckdb")
    pytest.importorskip("pandas")

    # Connection names are hashed to opaque IDs and never forwarded verbatim to remote kernels.
    c_a = colab_worker._colab_connection({"name": "secret-conn-a", "type": "sqlite", "path": ":memory:"})
    c_b = colab_worker._colab_connection({"name": "secret-conn-b", "type": "sqlite", "path": ":memory:"})
    assert c_a["id"] != c_b["id"]
    assert "secret-conn-a" not in json.dumps(c_a)

    with closing(MockColabServer()) as server:
        rt = server.create_runtime_record({"variant": "VARIANT_CPU"})
        host, child = socket.socketpair()
        host.settimeout(15)
        env = {**os.environ, **server.env_vars()}
        proc = subprocess.Popen(
            [sys.executable, "-u", str(WORKER), str(child.fileno())],
            pass_fds=(child.fileno(),),
            env=env,
        )
        child.close()
        reader = host.makefile("rb")

        def send(obj: dict[str, Any]) -> None:
            host.sendall((json.dumps(obj) + "\n").encode("utf-8"))

        def recv() -> dict[str, Any]:
            line = reader.readline()
            assert line, "colab worker disconnected"
            return json.loads(line.decode("utf-8"))

        def run_py(run: str, source: str) -> tuple[list[dict[str, Any]], str]:
            send({"command": "execute", "run": run, "source": source})
            outs = []
            while True:
                ev = recv()
                if ev["event"] == "finished":
                    return outs, ev["outcome"]
                if ev["event"] == "output":
                    outs.append(ev["output"])

        def run_sql(run: str, sql: str, conn: dict[str, Any], into: str | None = None) -> tuple[list[dict[str, Any]], str]:
            send({"command": "execute_sql", "run": run, "sql": sql, "connection": conn, "into": into})
            outs = []
            while True:
                ev = recv()
                if ev["event"] == "finished":
                    return outs, ev["outcome"]
                if ev["event"] == "output":
                    outs.append(ev["output"])

        try:
            send({"command": "connect", "runtime_name": rt["name"]})
            assert recv()["event"] == "ready"

            # 1. Named :memory: SQLite AND DuckDB connections are strictly isolated.
            sq_a = {"name": "conn_a", "type": "sqlite", "path": ":memory:"}
            sq_b = {"name": "conn_b", "type": "sqlite", "path": ":memory:"}
            _, out_a = run_sql("iso-sq-1", "CREATE TABLE only_a (x INT); INSERT INTO only_a VALUES (7);", sq_a)
            assert out_a == "succeeded"
            outs_a, out_a2 = run_sql("iso-sq-2", "SELECT x FROM only_a", sq_a)
            assert out_a2 == "succeeded"
            assert json.loads(outs_a[0]["data"]["application/vnd.turbobook.table+json"])["rows"] == [[7]]
            _, out_b = run_sql("iso-sq-3", "SELECT x FROM only_a", sq_b)
            assert out_b == "failed"

            send({"command": "introspect_schema", "request_id": "iso-sch-a", "connection": sq_a})
            assert [t["name"] for t in recv()["tables"]] == ["only_a"]
            send({"command": "introspect_schema", "request_id": "iso-sch-b", "connection": sq_b})
            assert recv()["tables"] == []

            ddb_a = {"name": "ddb_a", "type": "duckdb", "path": ":memory:"}
            ddb_b = {"name": "ddb_b", "type": "duckdb", "path": ":memory:"}
            _, out_da = run_sql("iso-ddb-1", "CREATE TABLE ddb_only_a (x INT); INSERT INTO ddb_only_a VALUES (9);", ddb_a)
            assert out_da == "succeeded"
            _, out_db = run_sql("iso-ddb-2", "SELECT * FROM ddb_only_a", ddb_b)
            assert out_db == "failed"

            # 2. SQLite INSERT ... RETURNING >101 rows commits ALL 102 rows (file-backed).
            ret_db = tmp_path / "colab_returning.sqlite"
            ret_conn = {"name": "ret_file", "type": "sqlite", "path": str(ret_db)}
            _, out_rc = run_sql("ret-1", "CREATE TABLE items (x INTEGER)", ret_conn)
            assert out_rc == "succeeded"
            outs_ri, out_ri = run_sql(
                "ret-2",
                "INSERT INTO items WITH RECURSIVE s(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM s WHERE x < 102) "
                "SELECT x FROM s RETURNING x",
                ret_conn,
            )
            assert out_ri == "succeeded", outs_ri
            ret_tbl = json.loads(outs_ri[0]["data"]["application/vnd.turbobook.table+json"])
            assert len(ret_tbl["rows"]) == 100 and ret_tbl["row_count_exact"] is False and ret_tbl["has_more"] is True
            outs_cnt, out_cnt = run_sql("ret-3", "SELECT COUNT(*) AS n FROM items", ret_conn)
            assert out_cnt == "succeeded"
            assert json.loads(outs_cnt[0]["data"]["application/vnd.turbobook.table+json"])["rows"] == [[102]]

            # 3. SQLite splitter handles [a;b], `a;b`, and CREATE TRIGGER ... BEGIN ...; END;.
            adv_conn = {"name": "adv_sq", "type": "sqlite", "path": ":memory:"}
            outs_adv, out_adv = run_sql(
                "adv-1",
                "CREATE TABLE br ([a;b] INTEGER, `c;d` TEXT); "
                "CREATE TABLE log (v INTEGER); "
                "CREATE TRIGGER tr AFTER INSERT ON br BEGIN INSERT INTO log VALUES (NEW.[a;b]); INSERT INTO log VALUES (NEW.[a;b] * 10); END; "
                "INSERT INTO br VALUES (3, 'ok'); "
                "SELECT [a;b], `c;d` FROM br; -- trailing; comment",
                adv_conn,
            )
            assert out_adv == "succeeded", outs_adv
            assert json.loads(outs_adv[0]["data"]["application/vnd.turbobook.table+json"])["rows"] == [[3, "ok"]]
            outs_log, out_log = run_sql("adv-2", "SELECT v FROM log ORDER BY v", adv_conn)
            assert out_log == "succeeded"
            assert json.loads(outs_log[0]["data"]["application/vnd.turbobook.table+json"])["rows"] == [[3], [30]]

            # 4. SQLite type inference for int/real/blob/text/null/mixed.
            outs_ty, out_ty = run_sql(
                "ty-1",
                "SELECT 1 AS a, 2.5 AS b, X'ab' AS c, 'hi' AS d, NULL AS e, 1 AS m "
                "UNION ALL SELECT 2, 3.5, X'cd', 'lo', NULL, 2.5",
                adv_conn,
            )
            assert out_ty == "succeeded", outs_ty
            ty_tbl = json.loads(outs_ty[0]["data"]["application/vnd.turbobook.table+json"])
            assert [c["dtype"] for c in ty_tbl["columns"]] == ["integer", "real", "blob", "text", "null", "real"]

            # 5. SQLite persistent schema qualifies both main.main_t and temp.main_t when shadowed.
            _, out_st = run_sql(
                "st-1",
                "CREATE TABLE main_t (id INT); CREATE TEMP TABLE tmp_only (v TEXT); CREATE TEMP TABLE main_t (shadow REAL);",
                sq_b,
            )
            assert out_st == "succeeded"
            send({"command": "introspect_schema", "request_id": "st-sch", "connection": sq_b})
            st_tables = {t["name"]: t for t in recv()["tables"]}
            assert "main_t" not in st_tables
            assert [c["name"] for c in st_tables["main.main_t"]["columns"]] == ["id"]
            assert st_tables["main.main_t"]["schema"] == "main" and st_tables["main.main_t"]["table"] == "main_t"
            assert [c["name"] for c in st_tables["tmp_only"]["columns"]] == ["v"]
            assert [c["name"] for c in st_tables["temp.main_t"]["columns"]] == ["shadow"]
            assert st_tables["temp.main_t"]["schema"] == "temp" and st_tables["temp.main_t"]["table"] == "main_t"

            # 6. DuckDB trailing SQL comment & comment-only query do not crash.
            outs_tc, out_tc = run_sql("ddb-tc", "SELECT 42 AS v; -- trailing comment", ddb_b)
            assert out_tc == "succeeded", outs_tc
            assert json.loads(outs_tc[0]["data"]["application/vnd.turbobook.table+json"])["rows"] == [[42]]
            _, out_co = run_sql("ddb-co", "-- comment only", ddb_b)
            assert out_co == "succeeded"

            # 7. DuckDB schema inspection separates schemas, temp shadows, and multi-catalog ambiguity.
            _, out_ms = run_sql(
                "ddb-ms",
                "CREATE TABLE x (a INT); CREATE SCHEMA other; CREATE TABLE other.x (b VARCHAR); "
                "CREATE TABLE t (perm_v INT); CREATE TEMP TABLE t (tmp_v VARCHAR); "
                "ATTACH ':memory:' AS cat_other; CREATE SCHEMA memory.cat_other; "
                "CREATE TABLE memory.cat_other.z (mz INT); CREATE TABLE cat_other.main.z (cz VARCHAR);",
                ddb_b,
            )
            assert out_ms == "succeeded"
            send({"command": "introspect_schema", "request_id": "ddb-ms-sch", "connection": ddb_b})
            ddb_tables = {t["name"]: t for t in recv()["tables"]}
            assert [c["name"] for c in ddb_tables["x"]["columns"]] == ["a"]
            assert [c["name"] for c in ddb_tables["other.x"]["columns"]] == ["b"]
            assert "t" not in ddb_tables and "cat_other.z" not in ddb_tables
            assert [c["name"] for c in ddb_tables["memory.main.t"]["columns"]] == ["perm_v"]
            assert [c["name"] for c in ddb_tables["temp.t"]["columns"]] == ["tmp_v"]
            assert [c["name"] for c in ddb_tables["memory.cat_other.z"]["columns"]] == ["mz"]
            assert [c["name"] for c in ddb_tables["cat_other.main.z"]["columns"]] == ["cz"]
            assert ddb_tables["cat_other.main.z"]["catalog"] == "cat_other"
            assert ddb_tables["cat_other.main.z"]["schema"] == "main"
            assert ddb_tables["cat_other.main.z"]["table"] == "z"
            for rid, tbl_ref in [("ddb-ref-1", "memory.main.t"), ("ddb-ref-2", "temp.t"), ("ddb-ref-3", "memory.cat_other.z"), ("ddb-ref-4", "cat_other.main.z")]:
                _, ref_out = run_sql(rid, f"SELECT * FROM {tbl_ref}", ddb_b)
                assert ref_out == "succeeded", tbl_ref

            # 8. DuckDB failed DF re-registration & rollback NEVER restores deleted DF!
            _, out_df1 = run_py("df-1", 'import pandas as pd; df = pd.DataFrame({"x": [41]})')
            assert out_df1 == "succeeded"
            outs_dfq1, out_dfq1 = run_sql("df-q1", "SELECT * FROM df", ddb_b)
            assert out_dfq1 == "succeeded", outs_dfq1
            assert json.loads(outs_dfq1[0]["data"]["application/vnd.turbobook.table+json"])["rows"] == [[41]]

            _, out_df2 = run_py("df-2", "df = pd.DataFrame()")
            assert out_df2 == "succeeded"
            _, out_dfq2 = run_sql("df-q2", "SELECT * FROM df", ddb_b)
            assert out_dfq2 == "failed"

            _, out_df3 = run_py("df-3", "del df")
            assert out_df3 == "succeeded"
            _, out_dfq3 = run_sql("df-q3", "SELECT * FROM df", ddb_b)
            assert out_dfq3 == "failed"

            # 9. Exact P1 #1 repro on Colab: [41] -> BEGIN -> empty DF -> fail + rollback -> del df -> SELECT + reset.
            _, out_tx1 = run_py("tx-1", 'df = pd.DataFrame({"x": [41]})')
            assert out_tx1 == "succeeded"
            outs_txq1, out_txq1 = run_sql("tx-q1", "SELECT * FROM df", ddb_b)
            assert out_txq1 == "succeeded", outs_txq1
            assert json.loads(outs_txq1[0]["data"]["application/vnd.turbobook.table+json"])["rows"] == [[41]]
            _, out_txb = run_sql("tx-b", "BEGIN", ddb_b)
            assert out_txb == "succeeded"
            _, out_txe = run_py("tx-e", "df = pd.DataFrame()")
            assert out_txe == "succeeded"
            _, out_txf = run_sql("tx-f", "SELECT * FROM df", ddb_b)
            assert out_txf == "failed"
            _, out_txd = run_py("tx-d", "del df")
            assert out_txd == "succeeded"
            _, out_txa = run_sql("tx-a", "SELECT * FROM df", ddb_b)
            assert out_txa == "failed"
            # Explicit BEGIN -> del df -> ROLLBACK also cannot resurrect deleted DF.
            _, out_tx2i = run_py("tx2-i", 'df2 = pd.DataFrame({"x": [88]})')
            assert out_tx2i == "succeeded"
            _, out_tx2q = run_sql("tx2-q", "SELECT * FROM df2", ddb_b)
            assert out_tx2q == "succeeded"
            _, out_tx2b = run_sql("tx2-b", "BEGIN", ddb_b)
            assert out_tx2b == "succeeded"
            _, out_tx2d = run_py("tx2-d", "del df2")
            assert out_tx2d == "succeeded"
            _, out_tx2r = run_sql("tx2-r", "SELECT 1; ROLLBACK;", ddb_b)
            assert out_tx2r == "succeeded"
            _, out_tx2a = run_sql("tx2-a", "SELECT * FROM df2", ddb_b)
            assert out_tx2a == "failed"
        finally:
            reader.close()
            host.close()
            proc.wait(timeout=5)


def test_colab_experiment_interrupt_atomic_with_active_publish() -> None:
    with socket.socket() as conn:
        parent = colab_worker._ColabKernelBridge(conn, snapshot_codec="codec")
        parent.exploration_enabled = True
        child = colab_worker._ColabKernelBridge(conn, snapshot_codec="codec", exploration=True)
        child.events = parent.events
        child.ws = Mock()

        # Case 1: interrupt fires inside _import_exploration right before active_exploration publish.
        def import_then_interrupt(_child: Any, _names: list[str]) -> dict[str, Any]:
            parent._interrupt_run("race-1")
            return {"imported": ["x"], "skipped": []}

        parent._new_exploration = Mock(return_value=child)
        parent._import_exploration = import_then_interrupt  # type: ignore[method-assign]
        parent._cleanup_exploration = Mock()
        parent._handle_experiment("race-1", "", "print('never')", ["x"])
        child.ws.send_text.assert_not_called()
        ev = parent.events.get_nowait()
        assert ev == {"event": "finished", "run": "race-1", "outcome": "interrupted"}

        # Case 2: interrupt fires immediately after active_exploration is published, before child._handle_execute sends.
        child2 = colab_worker._ColabKernelBridge(conn, snapshot_codec="codec", exploration=True)
        child2.events = parent.events
        child2.ws = Mock()
        orig_exec = child2._handle_execute

        def exec_after_interrupt(run: str, source: str) -> None:
            parent._interrupt_run(run)
            orig_exec(run, source)

        child2._handle_execute = exec_after_interrupt  # type: ignore[method-assign]
        parent._new_exploration = Mock(return_value=child2)
        parent._handle_experiment("race-2", "", "print('never')", [])
        child2.ws.send_text.assert_not_called()
        ev2 = parent.events.get_nowait()
        assert ev2 is not None and ev2["event"] == "finished" and ev2["outcome"] == "interrupted"


def test_colab_proxy_snapshot_consistency_across_concurrent_refresh(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    seen_http: list[tuple[str, str]] = []
    seen_ws: list[tuple[str, str]] = []

    with socket.socket() as conn:
        bridge = colab_worker._ColabKernelBridge(conn)
        bridge.kernel_id = "k-1"
        snapshots = iter([
            colab_worker._ProxyConnection("https://host-1.invalid", "tok-1", 1000.0),
            colab_worker._ProxyConnection("https://host-2.invalid", "tok-2", 2000.0),
            colab_worker._ProxyConnection("https://host-3.invalid", "tok-3", 3000.0),
            colab_worker._ProxyConnection("https://host-4.invalid", "tok-4", 4000.0),
            colab_worker._ProxyConnection("https://host-5.invalid", "tok-5", 5000.0),
        ])
        bridge._proxy_conn = lambda: next(snapshots)  # type: ignore[method-assign]

        def fake_http(_method: str, url: str, *, headers: dict[str, str] | None = None, **_kw: Any) -> Any:
            seen_http.append((url, (headers or {}).get("X-Colab-Runtime-Proxy-Token", "")))
            return {"id": "k-new"}

        def fake_ws(url: str, *, headers: dict[str, str] | None = None, **_kw: Any) -> Any:
            seen_ws.append((url, (headers or {}).get("X-Colab-Runtime-Proxy-Token", "")))
            return Mock()

        monkeypatch.setattr(colab_worker, "_http_json", fake_http)
        monkeypatch.setattr(colab_worker, "_WebSocketClient", fake_ws)

        bridge._create_kernel()
        bridge._open_kernel_and_ws(restart=True)
        bridge._delete_exploration_kernel("k-new")
        bridge._handle_interrupt()

        # Every HTTP call paired its URL host number with the exact matching token number!
        assert len(seen_http) == 4
        for url, tok in seen_http:
            host_num = url.split("host-")[1].split(".")[0]
            assert tok == f"tok-{host_num}", (url, tok)
        # WS call paired host, query token, and header token from ONE snapshot!
        assert len(seen_ws) == 1
        ws_url, ws_hdr_tok = seen_ws[0]
        ws_num = ws_url.split("host-")[1].split(".")[0]
        assert ws_hdr_tok == f"tok-{ws_num}"
        assert f"colab-runtime-proxy-token=tok-{ws_num}" in ws_url


def test_colab_schema_truncation_missing_marker_and_oversized_stdin_prompt() -> None:
    with socket.socket() as conn:
        bridge = colab_worker._ColabKernelBridge(conn)
        bridge.ws = Mock()

        # 1. >1 MiB schema stream marks RPC truncated and emits explicit error (NOT tables: []).
        def send_huge_schema(raw_msg: str) -> None:
            mid = json.loads(raw_msg)["header"]["msg_id"]
            bridge._dispatch_jupyter_msg({
                "header": {"msg_type": "stream"},
                "parent_header": {"msg_id": mid},
                "content": {"text": "__TB_SCHEMA__" + "x" * (colab_worker.MAX_TEXT_BYTES + 100)},
            })
            bridge._dispatch_jupyter_msg({
                "header": {"msg_type": "execute_reply"},
                "parent_header": {"msg_id": mid},
                "content": {"status": "ok"},
            })
            bridge._dispatch_jupyter_msg({
                "header": {"msg_type": "status"},
                "parent_header": {"msg_id": mid},
                "content": {"execution_state": "idle"},
            })

        bridge.ws.send_text.side_effect = send_huge_schema
        bridge._handle_introspect_schema("req-trunc", {"type": "sqlite", "path": ":memory:"})
        ev_trunc = bridge.events.get_nowait()
        assert ev_trunc is not None and ev_trunc["event"] == "schema"
        assert ev_trunc["tables"] == [] and "1 MiB" in ev_trunc["error"]

        # 2. Missing __TB_SCHEMA__ marker emits explicit error (NOT silent tables: []).
        def send_no_marker(raw_msg: str) -> None:
            mid = json.loads(raw_msg)["header"]["msg_id"]
            bridge._dispatch_jupyter_msg({
                "header": {"msg_type": "stream"},
                "parent_header": {"msg_id": mid},
                "content": {"text": "some unrelated stdout\n"},
            })
            bridge._dispatch_jupyter_msg({
                "header": {"msg_type": "execute_reply"},
                "parent_header": {"msg_id": mid},
                "content": {"status": "ok"},
            })
            bridge._dispatch_jupyter_msg({
                "header": {"msg_type": "status"},
                "parent_header": {"msg_id": mid},
                "content": {"execution_state": "idle"},
            })

        bridge.ws.send_text.side_effect = send_no_marker
        bridge._handle_introspect_schema("req-miss", {"type": "sqlite", "path": ":memory:"})
        ev_miss = bridge.events.get_nowait()
        assert ev_miss is not None and ev_miss["event"] == "schema"
        assert ev_miss["tables"] == [] and "marker" in ev_miss["error"]

        # 3. Oversized stdin prompt (>8 MiB when JSON-escaped) is strictly <= 4096 UTF-8 bytes and NEVER dropped!
        bridge._active_run = "run-stdin"
        bridge._active_msg_id = "msg-stdin"
        for huge_prompt in ("\x00" * 2_000_000, "a" * 5000, "é" * 3000, "😀" * 2000):
            bridge._dispatch_jupyter_msg({
                "header": {"msg_type": "input_request"},
                "parent_header": {"msg_id": "msg-stdin"},
                "content": {"prompt": huge_prompt, "password": False},
            })
            ev_stdin = bridge.events.get_nowait()
            assert ev_stdin is not None and ev_stdin["event"] == "stdin_request"
            assert len(ev_stdin["prompt"].encode("utf-8")) <= colab_worker.MAX_STDIN_PROMPT_BYTES
            frame = bridge._encode_event_frame(ev_stdin)
            assert frame is not None and len(frame) < colab_worker.MAX_FRAME_BYTES
        assert len(colab_worker._clip("😀" * 10, 5).encode("utf-8")) <= 5
        assert len(colab_worker._clip("a" * 100, 16).encode("utf-8")) <= 16


def test_runtime_name_validation_blocks_traversal_and_query_injection(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    http_called: list[str] = []

    def fail_http(*args: Any, **kwargs: Any) -> Any:
        http_called.append(str(args))
        raise AssertionError(f"HTTP request must not be issued for invalid runtime_name: {args}")

    monkeypatch.setattr(colab_worker, "_http_json", fail_http)
    monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", "test-tok")

    assert colab_worker._valid_runtime_name("abc123") == "runtimes/abc123"
    assert colab_worker._valid_runtime_name("runtimes/rt-1_2.3~4:5") == "runtimes/rt-1_2.3~4:5"
    assert colab_worker._valid_runtime_name("/runtimes/abc123") == "runtimes/abc123"

    for bad in [
        "",
        " ",
        ".",
        "..",
        "runtimes/.",
        "runtimes/..",
        "../other",
        "runtimes/../other",
        "runtimes/a/b",
        "a/b",
        "//runtimes/abc",
        "/abc",
        "runtimes/abc?foo=bar",
        "abc?foo=bar",
        "runtimes/abc#frag",
        "abc#frag",
        "runtimes/abc def",
        "runtimes/abc\n",
        "runtimes/abc%2f..",
        None,
    ]:
        with pytest.raises(ValueError):
            colab_worker.api_get_runtime({"runtime_name": bad})
        with pytest.raises(ValueError):
            colab_worker.api_delete_runtime({"runtime_name": bad})
    assert http_called == []


def test_inspect_vars_uses_last_marker_and_kernel_id_is_url_quoted(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with socket.socket() as conn:
        bridge = colab_worker._ColabKernelBridge(conn)
        bridge.ws = Mock()

        # 1. Spoofed __TB_VARS__ printed by a hostile __repr__ before the real trailing line.
        def send_spoofed_vars(raw_msg: str) -> None:
            mid = json.loads(raw_msg)["header"]["msg_id"]
            spoof = '__TB_VARS__[{"name":"spoofed","type_name":"Evil"}]\n'
            real = '__TB_VARS__[{"name":"real_var","type_name":"int","preview":"42"}]\n'
            bridge._dispatch_jupyter_msg({
                "header": {"msg_type": "stream"},
                "parent_header": {"msg_id": mid},
                "content": {"text": spoof + real},
            })
            bridge._dispatch_jupyter_msg({
                "header": {"msg_type": "execute_reply"},
                "parent_header": {"msg_id": mid},
                "content": {"status": "ok"},
            })
            bridge._dispatch_jupyter_msg({
                "header": {"msg_type": "status"},
                "parent_header": {"msg_id": mid},
                "content": {"execution_state": "idle"},
            })

        bridge.ws.send_text.side_effect = send_spoofed_vars
        bridge._handle_inspect_vars("vars-1")
        ev = bridge.events.get_nowait()
        assert ev is not None and ev["event"] == "variables"
        assert [v["name"] for v in ev["variables"]] == ["real_var"]

        # 2. Special characters in kernel_id are percent-encoded in restart, channels, interrupt, delete URLs.
        bridge._set_proxy_conn("https://proxy.example/base", "ptok", None)
        bridge.kernel_id = "../evil?a=1#frag"
        expected_quoted = "..%2Fevil%3Fa%3D1%23frag"

        seen_http: list[tuple[str, str]] = []
        seen_ws: list[str] = []

        def fake_http(method: str, url: str, **kwargs: Any) -> dict[str, Any]:
            seen_http.append((method, url))
            return {}

        class FakeWS:
            def __init__(self, url: str, **kwargs: Any) -> None:
                seen_ws.append(url)

            def close(self) -> None:
                pass

        monkeypatch.setattr(colab_worker, "_http_json", fake_http)
        monkeypatch.setattr(colab_worker, "_WebSocketClient", FakeWS)

        bridge._open_kernel_and_ws(restart=True)
        bridge._handle_interrupt()
        bridge._delete_exploration_kernel("../evil?a=1#frag")

        assert seen_http == [
            ("POST", f"https://proxy.example/base/api/kernels/{expected_quoted}/restart"),
            ("POST", f"https://proxy.example/base/api/kernels/{expected_quoted}/interrupt"),
            ("DELETE", f"https://proxy.example/base/api/kernels/{expected_quoted}"),
        ]
        assert len(seen_ws) == 1
        assert f"/api/kernels/{expected_quoted}/channels?" in seen_ws[0]


def test_keychain_write_and_delete_both_fail_aborts_signin_without_shadowed_disk_file(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    import urllib.parse
    import urllib.request

    monkeypatch.setenv("TURBOBOOK_CONFIG_DIR", str(tmp_path))
    (tmp_path / "google-oauth.json").write_text(
        json.dumps({"installed": {"client_id": "cid-conflict"}}), encoding="utf-8"
    )
    monkeypatch.setattr(colab_worker, "_write_keyring_secret", lambda *_a: False)
    monkeypatch.setattr(colab_worker, "_delete_keyring_secret", lambda *_a: False)

    # Direct call raises actionable error and does NOT write a shadowed fallback disk token.
    with pytest.raises(RuntimeError, match="previous Google account"):
        colab_worker._save_custom_oauth_token({"access_token": "new-account-tok", "expiry": time.time() + 3600})
    assert not (tmp_path / "google-oauth-token.json").exists()

    # End-to-end PKCE sign-in fails cleanly rather than confirming sign-in.
    def fake_browser(url: str) -> bool:
        qs = urllib.parse.parse_qs(urllib.parse.urlsplit(url).query)
        redirect, state = qs["redirect_uri"][0], qs["state"][0]
        threading.Thread(
            target=lambda: urllib.request.urlopen(f"{redirect}?state={state}&code=code-123", timeout=3).read(),
            daemon=True,
        ).start()
        return True

    class FakeResp:
        def __enter__(self) -> "FakeResp":
            return self

        def __exit__(self, *_a: object) -> None:
            pass

        def read(self) -> bytes:
            return json.dumps({"access_token": "new-account-tok", "expires_in": 3600}).encode("utf-8")

    orig_urlopen = urllib.request.urlopen

    def fake_urlopen(req: Any, *args: Any, **kwargs: Any) -> Any:
        if isinstance(req, urllib.request.Request) and req.full_url == colab_worker._oauth_token_url():
            return FakeResp()
        return orig_urlopen(req, *args, **kwargs)

    monkeypatch.setattr(colab_worker.webbrowser, "open", fake_browser)
    monkeypatch.setattr(urllib.request, "urlopen", fake_urlopen)
    with pytest.raises(RuntimeError, match="keyring"):
        colab_worker._run_pkce_oauth_login()
    assert not (tmp_path / "google-oauth-token.json").exists()


def test_api_get_runtime_structured_runtime_not_found_probe(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", "tok-probe")

    # 1. Direct GET 200 -> found: True, runtime_name, sanitized runtime.
    monkeypatch.setattr(
        colab_worker,
        "_http_json",
        lambda *_a, **_kw: {
            "name": "runtimes/rt-1",
            "runtimeSpec": {"variant": "VARIANT_CPU"},
            "connectionInfo": {"url": "https://p.invalid", "token": "secret-ptok"},
        },
    )
    ok = colab_worker.api_get_runtime({"runtime_name": "rt-1"})
    assert ok["found"] is True
    assert ok["runtime_name"] == "runtimes/rt-1"
    assert ok["runtime"]["connectionInfo"]["hasToken"] is True
    assert "secret-ptok" not in json.dumps(ok)

    # 2. Direct GET 404 -> found: False, runtime_not_found: True, runtime_name.
    def raise_404(*_a: Any, **_kw: Any) -> Any:
        raise colab_worker._HttpRequestError("HTTP 404 Not Found: runtime not found", status=404)

    monkeypatch.setattr(colab_worker, "_http_json", raise_404)
    nf = colab_worker.api_get_runtime({"runtime_name": "rt-1"})
    assert nf["found"] is False
    assert nf["runtime_not_found"] is True
    assert nf["runtime_name"] == "runtimes/rt-1"
    assert "404" in nf["error"]

    # 3. Direct GET 503 (even with UPSTREAM_NOT_FOUND body!) -> runtime_not_found: False!
    def raise_503(*_a: Any, **_kw: Any) -> Any:
        raise colab_worker._HttpRequestError("HTTP 503 Service Unavailable: UPSTREAM_NOT_FOUND", status=503)

    monkeypatch.setattr(colab_worker, "_http_json", raise_503)
    s503 = colab_worker.api_get_runtime({"runtime_name": "rt-1"})
    assert s503["found"] is False
    assert s503["runtime_not_found"] is False
    assert s503["runtime_name"] == "runtimes/rt-1"

    # 4. Network error (status=None) or HTTP 401 -> runtime_not_found: False.
    def raise_net(*_a: Any, **_kw: Any) -> Any:
        raise colab_worker._HttpRequestError("connection reset", status=None)

    monkeypatch.setattr(colab_worker, "_http_json", raise_net)
    net = colab_worker.api_get_runtime({"runtime_name": "rt-1"})
    assert net["found"] is False and net["runtime_not_found"] is False

    # 5. OAuth/auth error BEFORE direct GET raises (never returns runtime_not_found: True).
    monkeypatch.delenv("TURBOBOOK_COLAB_TOKEN", raising=False)
    monkeypatch.setattr(
        colab_worker,
        "_runtime_access",
        Mock(side_effect=RuntimeError("HTTP 404 token refresh error")),
    )
    with pytest.raises(RuntimeError, match="token refresh error"):
        colab_worker.api_get_runtime({"runtime_name": "rt-1"})

    # 6. End-to-end --api probe against MockColabServer confirms exact JSON envelope.
    with closing(MockColabServer()) as server:
        env = {**os.environ, **server.env_vars()}
        proc = subprocess.run(
            [sys.executable, "-u", str(WORKER), "--api"],
            input=json.dumps({"action": "get_runtime", "params": {"runtime_name": "runtimes/missing-rt"}}),
            capture_output=True, text=True, env=env, timeout=10, check=True,
        )
        reply = json.loads(proc.stdout.strip())
        assert reply["ok"] is True
        assert reply["data"]["found"] is False
        assert reply["data"]["runtime_not_found"] is True
        assert reply["data"]["runtime_name"] == "runtimes/missing-rt"


def test_tb_deadline_epoch_ms_clamps_timeouts_and_fails_fast(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.delenv("TB_DEADLINE_EPOCH_MS", raising=False)
    assert colab_worker._remaining_timeout(30.0) == 30.0

    # Future deadline clamps default timeout by remaining time minus reserve.
    future_ms = int((time.time() + 5.0) * 1000)
    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(future_ms))
    clamped = colab_worker._remaining_timeout(30.0, reserve_s=1.0)
    assert 2.5 < clamped <= 4.1

    # Expired (or within reserve) deadline fails fast before any network call!
    expired_ms = int((time.time() - 1.0) * 1000)
    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(expired_ms))
    orig_urlopen = colab_worker.urllib.request.urlopen
    urlopen_mock = Mock(side_effect=AssertionError("network call must not run past deadline"))
    monkeypatch.setattr(colab_worker.urllib.request, "urlopen", urlopen_mock)
    with pytest.raises(TimeoutError, match="deadline"):
        colab_worker._remaining_timeout(30.0)
    with pytest.raises(TimeoutError, match="deadline"):
        colab_worker._http_json("GET", "https://example.invalid/v1beta/runtimes")
    with pytest.raises(TimeoutError, match="deadline"):
        colab_worker._http_bytes("GET", "https://example.invalid/files/a")
    with pytest.raises(TimeoutError, match="deadline"):
        colab_worker._WebSocketClient("ws://127.0.0.1:9/channels")
    urlopen_mock.assert_not_called()

    # _open_kernel_and_ws does NOT retry _create_kernel() when WS dial hits deadline expiry.
    with socket.socket() as conn:
        bridge = colab_worker._ColabKernelBridge(conn)
        bridge._set_proxy_conn("http://127.0.0.1:9", "ptok", None)
        bridge.kernel_id = "existing-k"
        create_mock = Mock(side_effect=AssertionError("must not retry create_kernel past deadline"))
        bridge._create_kernel = create_mock  # type: ignore[method-assign]
        with pytest.raises(TimeoutError, match="deadline"):
            bridge._open_kernel_and_ws(restart=False)
        create_mock.assert_not_called()

    # connect() honors TB_DEADLINE_EPOCH_MS during startup and clears it once ready.
    monkeypatch.setattr(colab_worker.urllib.request, "urlopen", orig_urlopen)
    with closing(MockColabServer()) as server:
        rt = server.create_runtime_record({"variant": "VARIANT_CPU"})
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", server.base_url)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", server.expected_token)
        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 15.0) * 1000)))
        with socket.socket() as conn:
            bridge = colab_worker._ColabKernelBridge(conn)
            try:
                bridge.connect({"runtime_name": rt["name"]})
                ev = bridge.events.get(timeout=5.0)
                assert ev is not None and ev["event"] == "ready"
                assert "TB_DEADLINE_EPOCH_MS" not in os.environ
            finally:
                bridge.stop_event.set()
                if bridge.ws is not None:
                    bridge.ws.close()


def test_delayed_http_interrupt_does_not_interrupt_next_run_on_same_exploration_kernel(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with closing(MockColabServer()) as server:
        rt = server.create_runtime_record({"variant": "VARIANT_CPU"})
        host, child_sock = socket.socketpair()
        host.settimeout(15)
        try:
            bridge = colab_worker._ColabKernelBridge(child_sock, snapshot_codec="def inspect_runtime(ns): return {}\n")
            bridge.exploration_enabled = True
            monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", server.base_url)
            monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", server.expected_token)
            monkeypatch.setenv("TURBOBOOK_COLAB_EXPLORE", "1")

            interrupt_entered = threading.Event()
            release_interrupt = threading.Event()
            orig_http_json = colab_worker._http_json

            def delayed_http_json(method: str, url: str, *args: Any, **kwargs: Any) -> Any:
                if method == "POST" and url.endswith("/interrupt"):
                    interrupt_entered.set()
                    release_interrupt.wait(timeout=5.0)
                return orig_http_json(method, url, *args, **kwargs)

            monkeypatch.setattr(colab_worker, "_http_json", delayed_http_json)

            serve_thread = threading.Thread(target=bridge.serve, daemon=True)
            serve_thread.start()
            reader = host.makefile("rb")

            def send(obj: dict[str, Any]) -> None:
                host.sendall((json.dumps(obj) + "\n").encode("utf-8"))

            def recv() -> dict[str, Any]:
                line = reader.readline()
                assert line, "bridge disconnected"
                return json.loads(line.decode("utf-8"))

            send({"command": "connect", "runtime_name": rt["name"]})
            assert recv()["event"] == "ready"

            # Create a named exploration kernel.
            send({"command": "exploration_request", "request_id": "mk-exp", "action": {"op": "create_exploration", "id": "exp-1"}})
            ev = recv()
            assert ev["event"] == "exploration" and not ev.get("error"), ev

            # Start Run A on exp-1 which signals readiness via display() then finishes on its own shortly after.
            send({
                "command": "execute_experiment",
                "run": "run-A",
                "exploration": "exp-1",
                "source": "import time; display('A_STARTED'); time.sleep(0.15); print('A_DONE')",
                "names": [],
            })
            # Wait until Run A is actively executing on the exploration kernel.
            while True:
                ev = recv()
                if ev.get("event") == "output" and "A_STARTED" in (ev.get("output", {}).get("text") or ""):
                    break
            # Issue interrupt for Run A -> delayed HTTP POST starts while Run A is active.
            send({"command": "interrupt", "run": "run-A"})
            assert interrupt_entered.wait(timeout=5.0)

            # Wait for Run A to finish naturally BEFORE releasing the delayed HTTP interrupt!
            while True:
                ev = recv()
                if ev.get("event") == "finished" and ev.get("run") == "run-A":
                    break

            # Immediately queue Run B on the SAME exploration kernel, then release Run A's delayed interrupt!
            send({
                "command": "execute_experiment",
                "run": "run-B",
                "exploration": "exp-1",
                "source": "_wait_interruptible(0.25); print('RUN_B_CLEAN')",
                "names": [],
            })
            time.sleep(0.08)
            release_interrupt.set()

            outs_b: list[str] = []
            while True:
                ev = recv()
                if ev.get("event") == "output" and ev.get("run") == "run-B":
                    outs_b.append(ev["output"].get("text") or "")
                elif ev.get("event") == "finished" and ev.get("run") == "run-B":
                    assert ev["outcome"] == "succeeded", (ev, outs_b)
                    break
            assert any("RUN_B_CLEAN" in text for text in outs_b), outs_b
            reader.close()
        finally:
            release_interrupt.set()
            host.close()
            serve_thread.join(timeout=5)
            child_sock.close()


def test_mock_colab_kernel_uses_single_persistent_execution_thread_for_sqlite() -> None:
    with closing(MockColabServer()) as server:
        rt = server.create_runtime_record({"variant": "VARIANT_CPU"})
        host, child = socket.socketpair()
        host.settimeout(15)
        env = {**os.environ, **server.env_vars()}
        proc = subprocess.Popen(
            [sys.executable, "-u", str(WORKER), str(child.fileno())],
            pass_fds=(child.fileno(),),
            env=env,
        )
        child.close()
        reader = host.makefile("rb")
        try:
            def send(obj: dict[str, Any]) -> None:
                host.sendall((json.dumps(obj) + "\n").encode("utf-8"))

            def recv() -> dict[str, Any]:
                line = reader.readline()
                assert line
                return json.loads(line.decode("utf-8"))

            def run_py(run: str, source: str) -> tuple[list[dict[str, Any]], str]:
                send({"command": "execute", "run": run, "source": source})
                outs = []
                while True:
                    ev = recv()
                    if ev["event"] == "finished":
                        return outs, ev["outcome"]
                    if ev["event"] == "output":
                        outs.append(ev["output"])

            send({"command": "connect", "runtime_name": rt["name"]})
            assert recv()["event"] == "ready"

            # Create SQLite connection and record thread ID; spawn dummy threads in between to defeat TID reuse!
            outs1, o1 = run_py("t1", "import sqlite3, threading; _c = sqlite3.connect(':memory:'); _c.executescript('CREATE TABLE k (v INT); INSERT INTO k VALUES (7);'); print(threading.get_ident())")
            assert o1 == "succeeded", outs1
            tid1 = outs1[0]["text"].strip()

            dummies = [threading.Thread(target=lambda: time.sleep(0.2)) for _ in range(8)]
            for d in dummies:
                d.start()
            outs2, o2 = run_py("t2", "print(threading.get_ident(), _c.execute('SELECT v FROM k').fetchall())")
            for d in dummies:
                d.join(timeout=2)
            assert o2 == "succeeded", outs2
            assert outs2[0]["text"].strip() == f"{tid1} [(7,)]"
        finally:
            reader.close()
            host.close()
            proc.wait(timeout=5)


def test_colab_remote_sqlite_splitter_linear_time_and_sync_ddb_error_on_double_failure() -> None:
    ns: dict[str, Any] = {}
    exec(colab_worker._REMOTE_SQL_HELPERS, ns)
    split_sq = ns["_split_sq"]
    sync_ddb = ns["_sync_ddb"]

    huge = "SELECT '" + ";" * 32000 + "'; SELECT \"" + ";" * 1000 + "\"; SELECT `" + ";" * 1000 + "`; SELECT [" + ";" * 1000 + "] FROM t;"
    t0 = time.perf_counter()
    stmts = split_sq(huge)
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    assert len(stmts) == 4
    assert elapsed_ms < 50.0, f"Colab _split_sq took {elapsed_ms:.1f} ms"

    # Trigger + quoted semicolons + trailing comment.
    trig = "CREATE TRIGGER t1 AFTER INSERT ON x BEGIN INSERT INTO y VALUES ('a;b'); INSERT INTO y VALUES (NEW.[c;d]); END; SELECT 1; -- end;"
    assert len(split_sq(trig)) == 2

    # _sync_ddb raises if BOTH unregister and re-register fail (never silently runs against stale view).
    class FlakyConn:
        def __init__(self) -> None:
            self.fail_unreg = False
            self.fail_reg = False

        def register(self, _k: str, _v: Any) -> None:
            if self.fail_reg:
                raise RuntimeError("empty df")

        def unregister(self, _k: str) -> None:
            if self.fail_unreg:
                raise RuntimeError("unreg boom")

    class FakeDF:
        pass

    fake_pd = type(sys)("pandas")
    fake_pd.DataFrame = FakeDF  # type: ignore[attr-defined]
    prev_pd = sys.modules.get("pandas")
    sys.modules["pandas"] = fake_pd
    try:
        c = FlakyConn()
        user_ns: dict[str, Any] = {"df": FakeDF()}
        sync_ddb(c, user_ns, track=True)
        assert "df" in user_ns["__turbobook_duckdb_reg__"][id(c)]
        c.fail_unreg = True
        c.fail_reg = True
        with pytest.raises(RuntimeError, match="Failed to synchronize DuckDB DataFrame view 'df'"):
            sync_ddb(c, user_ns, track=True)
        assert "df" in user_ns["__turbobook_duckdb_reg__"][id(c)]
    finally:
        if prev_pd is None:
            sys.modules.pop("pandas", None)
        else:
            sys.modules["pandas"] = prev_pd


def test_colab_same_cell_duckdb_rollback_use_schema_and_reserved_keywords() -> None:
    pytest.importorskip("duckdb")
    pytest.importorskip("pandas")

    with closing(MockColabServer()) as server:
        rt = server.create_runtime_record({"variant": "VARIANT_CPU"})
        host, child = socket.socketpair()
        host.settimeout(15)
        proc = subprocess.Popen(
            [sys.executable, "-u", str(WORKER), str(child.fileno())],
            pass_fds=(child.fileno(),),
            env={**os.environ, **server.env_vars()},
        )
        child.close()
        reader = host.makefile("rb")
        try:
            def send(obj: dict[str, Any]) -> None:
                host.sendall((json.dumps(obj) + "\n").encode("utf-8"))

            def recv() -> dict[str, Any]:
                line = reader.readline()
                assert line
                return json.loads(line.decode("utf-8"))

            def run_py(run: str, source: str) -> tuple[list[dict[str, Any]], str]:
                send({"command": "execute", "run": run, "source": source})
                outs = []
                while True:
                    ev = recv()
                    if ev["event"] == "finished":
                        return outs, ev["outcome"]
                    if ev["event"] == "output":
                        outs.append(ev["output"])

            def run_sql(run: str, sql: str, conn: dict[str, Any]) -> tuple[list[dict[str, Any]], str]:
                send({"command": "execute_sql", "run": run, "sql": sql, "connection": conn})
                outs = []
                while True:
                    ev = recv()
                    if ev["event"] == "finished":
                        return outs, ev["outcome"]
                    if ev["event"] == "output":
                        outs.append(ev["output"])

            send({"command": "connect", "runtime_name": rt["name"]})
            assert recv()["event"] == "ready"

            # 1. Exact 5-step P1 #1 repro on Colab: df=[41] -> BEGIN -> del df -> ROLLBACK; CREATE TABLE saved AS SELECT * FROM df -> SELECT * FROM saved fails!
            ddb = {"name": "sc_ddb", "type": "duckdb", "path": ":memory:"}
            assert run_py("c-rb-1", 'import pandas as pd; df = pd.DataFrame({"x": [41]}); keep = pd.DataFrame({"y": [7]})')[1] == "succeeded"
            outs, outc = run_sql("c-rb-1q", "SELECT * FROM df", ddb)
            assert outc == "succeeded" and json.loads(outs[0]["data"]["application/vnd.turbobook.table+json"])["rows"] == [[41]]
            assert run_sql("c-rb-2", "BEGIN", ddb)[1] == "succeeded"
            assert run_py("c-rb-3", 'del df; keep = pd.DataFrame({"y": [88]})')[1] == "succeeded"
            assert run_sql("c-rb-4", "ROLLBACK; CREATE TABLE saved AS SELECT * FROM df", ddb)[1] == "failed"
            assert run_sql("c-rb-5", "SELECT * FROM saved", ddb)[1] == "failed"

            # Re-registered live DF reflects updated value right after same-cell ROLLBACK.
            assert run_sql("c-rb-6", "BEGIN", ddb)[1] == "succeeded"
            assert run_py("c-rb-7", 'keep = pd.DataFrame({"y": [123]})')[1] == "succeeded"
            outs, outc = run_sql("c-rb-8", "ROLLBACK; CREATE TABLE saved_keep AS SELECT * FROM keep; SELECT * FROM saved_keep", ddb)
            assert outc == "succeeded" and json.loads(outs[0]["data"]["application/vnd.turbobook.table+json"])["rows"] == [[123]]

            # 2. P2 #3 repro on Colab: memory.main.q (111) + memory.sales.q (222) + USE memory.sales!
            us_ddb = {"name": "us_colab", "type": "duckdb", "path": ":memory:"}
            assert run_sql(
                "c-us-1",
                "CREATE TABLE memory.main.q (v INT); INSERT INTO memory.main.q VALUES (111); "
                "CREATE SCHEMA memory.sales; CREATE TABLE memory.sales.q (v INT); INSERT INTO memory.sales.q VALUES (222); "
                "USE memory.sales;",
                us_ddb,
            )[1] == "succeeded"
            send({"command": "introspect_schema", "request_id": "c-us-sch", "connection": us_ddb})
            by_key = {(e["catalog"], e["schema"], e["table"]): e for e in recv()["tables"]}
            assert by_key[("memory", "main", "q")]["name"] != "q"
            for rid, key, expected in [
                ("c-us-p1", ("memory", "main", "q"), [[111]]),
                ("c-us-p2", ("memory", "sales", "q"), [[222]]),
            ]:
                entry = by_key[key]
                outs, outc = run_sql(rid, f"SELECT * FROM {entry['name']} LIMIT 50", us_ddb)
                assert outc == "succeeded" and json.loads(outs[0]["data"]["application/vnd.turbobook.table+json"])["rows"] == expected

            # 3. P3 #8 repro on Colab: CREATE TABLE "select" (x INTEGER) in DuckDB & SQLite!
            for label, conn in [
                ("ddb", {"name": "kw_c_ddb", "type": "duckdb", "path": ":memory:"}),
                ("sq", {"name": "kw_c_sq", "type": "sqlite", "path": ":memory:"}),
            ]:
                assert run_sql(f"c-kw-{label}-mk", 'CREATE TABLE "select" (x INTEGER); INSERT INTO "select" VALUES (7);', conn)[1] == "succeeded"
                send({"command": "introspect_schema", "request_id": f"c-kw-{label}-sch", "connection": conn})
                entry = next(e for e in recv()["tables"] if e["table"] == "select")
                assert entry["name"] == '"select"'
                outs, outc = run_sql(f"c-kw-{label}-n", f"SELECT * FROM {entry['name']} LIMIT 50", conn)
                assert outc == "succeeded" and json.loads(outs[0]["data"]["application/vnd.turbobook.table+json"])["rows"] == [[7]]
        finally:
            reader.close()
            host.close()
            proc.wait(timeout=5)


def test_api_get_runtime_redirect_302_to_404_is_not_runtime_not_found(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import http.server
    import socketserver

    seen_paths: list[str] = []

    class RedirectHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return

        def do_GET(self) -> None:  # noqa: N802
            seen_paths.append(self.path)
            if self.path == "/v1beta/runtimes/rt-redirect":
                self.send_response(302)
                self.send_header("Location", "/account/lookup")
                self.send_header("Content-Length", "0")
                self.end_headers()
            elif self.path == "/v1beta/runtimes/rt-307":
                self.send_response(307)
                self.send_header("Location", "/account/lookup")
                self.send_header("Content-Length", "0")
                self.end_headers()
            elif self.path == "/account/lookup":
                body = b'{"error":"account lookup 404"}'
                self.send_response(404)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            elif self.path == "/v1beta/runtimes/rt-missing":
                body = b'{"error":"runtime not found"}'
                self.send_response(404)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            else:
                self.send_response(500)
                self.send_header("Content-Length", "0")
                self.end_headers()

    class _Srv(socketserver.ThreadingMixIn, http.server.HTTPServer):
        daemon_threads = True

    srv = _Srv(("127.0.0.1", 0), RedirectHandler)
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    try:
        base = f"http://127.0.0.1:{srv.server_address[1]}"
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", base)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", "tok-redir")

        res_302 = colab_worker.api_get_runtime({"runtime_name": "rt-redirect"})
        assert res_302["found"] is False
        assert res_302["runtime_not_found"] is False
        assert "302" in res_302["error"]

        res_307 = colab_worker.api_get_runtime({"runtime_name": "rt-307"})
        assert res_307["found"] is False
        assert res_307["runtime_not_found"] is False

        # Redirect target MUST NEVER have been requested!
        assert "/account/lookup" not in seen_paths

        # Direct 404 still returns runtime_not_found: True.
        res_404 = colab_worker.api_get_runtime({"runtime_name": "rt-missing"})
        assert res_404["found"] is False
        assert res_404["runtime_not_found"] is True
    finally:
        srv.shutdown()
        srv.server_close()


def test_timed_out_http_interrupt_replaces_tainted_exploration_kernel(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with closing(MockColabServer()) as server:
        rt = server.create_runtime_record({"variant": "VARIANT_CPU"})
        host, child_sock = socket.socketpair()
        host.settimeout(15)
        interrupt_started = threading.Event()
        allow_server_interrupt = threading.Event()
        orig_http_json = colab_worker._http_json

        # Delay mock interrupt PAST the shortened HTTP timeout so _handle_interrupt times out
        # while the delayed server-side interrupt fires AFTER Run B has already started!
        def slow_interrupt_http(method: str, url: str, *args: Any, **kwargs: Any) -> Any:
            if method == "POST" and url.endswith("/interrupt"):
                interrupt_started.set()
                kid = url.split("/api/kernels/", 1)[1].split("/interrupt", 1)[0]

                def _late_server_delivery() -> None:
                    allow_server_interrupt.wait(timeout=5.0)
                    with server.lock:
                        k = server.kernels.get(kid)
                    if k is not None:
                        k.interrupt_event.set()

                threading.Thread(target=_late_server_delivery, daemon=True).start()
                time.sleep(kwargs.get("timeout", 0.2) + 0.05)
                raise colab_worker._HttpRequestError("timed out")
            return orig_http_json(method, url, *args, **kwargs)

        monkeypatch.setattr(colab_worker, "INTERRUPT_TIMEOUT", 0.15)
        monkeypatch.setattr(colab_worker, "INTERRUPT_DRAIN_TIMEOUT", 1.0)
        monkeypatch.setattr(colab_worker, "_http_json", slow_interrupt_http)
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", server.base_url)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", server.expected_token)
        monkeypatch.setenv("TURBOBOOK_COLAB_EXPLORE", "1")

        bridge = colab_worker._ColabKernelBridge(child_sock, snapshot_codec="def inspect_runtime(ns): return {}\n")
        bridge.exploration_enabled = True
        serve_thread = threading.Thread(target=bridge.serve, daemon=True)
        serve_thread.start()
        reader = host.makefile("rb")
        try:
            def send(obj: dict[str, Any]) -> None:
                host.sendall((json.dumps(obj) + "\n").encode("utf-8"))

            def recv() -> dict[str, Any]:
                line = reader.readline()
                assert line
                return json.loads(line.decode("utf-8"))

            send({"command": "connect", "runtime_name": rt["name"]})
            assert recv()["event"] == "ready"

            send({"command": "exploration_request", "request_id": "mk-taint", "action": {"op": "create_exploration", "id": "exp-taint"}})
            ev = recv()
            assert ev["event"] == "exploration" and not ev.get("error"), ev
            old_kid = bridge.explorations["exp-taint"].kernel_id

            send({
                "command": "execute_experiment",
                "run": "run-A",
                "exploration": "exp-taint",
                "source": "import time; display('A_UP'); time.sleep(0.05); print('A_OK')",
                "names": [],
            })
            while True:
                ev = recv()
                if ev.get("event") == "output" and "A_UP" in (ev.get("output", {}).get("text") or ""):
                    break
            send({"command": "interrupt", "run": "run-A"})
            assert interrupt_started.wait(timeout=5.0)
            while True:
                ev = recv()
                if ev.get("event") == "finished" and ev.get("run") == "run-A":
                    break

            # Start Run B on the same named exploration: tainted kernel MUST be torn down and replaced!
            send({
                "command": "execute_experiment",
                "run": "run-B",
                "exploration": "exp-taint",
                "source": "_wait_interruptible(0.35); print('RUN_B_CLEAN')",
                "names": [],
            })
            outs_b: list[str] = []
            while True:
                ev = recv()
                if ev.get("event") == "output" and ev.get("run") == "run-B":
                    txt = ev["output"].get("text") or ""
                    outs_b.append(txt)
                    if "__WAIT_READY__" in txt:
                        # Fire the late server-side interrupt for old_kid right while Run B is running!
                        allow_server_interrupt.set()
                elif ev.get("event") == "finished" and ev.get("run") == "run-B":
                    assert ev["outcome"] == "succeeded", (ev, outs_b)
                    break
            assert any("RUN_B_CLEAN" in t for t in outs_b), outs_b
            new_kid = bridge.explorations["exp-taint"].kernel_id
            assert new_kid != old_kid

            # Direct reuse of a tainted exploration bridge refuses execution cleanly.
            tainted_child = colab_worker._ColabKernelBridge(child_sock, exploration=True)
            tainted_child._interrupt_unconfirmed = True
            tainted_child._handle_execute("direct-tainted", "print(1)")
            ev1 = tainted_child.events.get_nowait()
            ev2 = tainted_child.events.get_nowait()
            assert ev1 is not None and ev1["event"] == "output" and "unconfirmed interrupt" in ev1["output"]["evalue"]
            assert ev2 is not None and ev2["event"] == "finished" and ev2["outcome"] == "failed"

            # _await_and_drain_interrupts timeout with pending requests also sets _interrupt_unconfirmed.
            stuck = colab_worker._ColabKernelBridge(child_sock, exploration=True)
            stuck._inflight_interrupts = 1
            monkeypatch.setattr(colab_worker, "INTERRUPT_DRAIN_TIMEOUT", 0.05)
            stuck._await_and_drain_interrupts()
            assert stuck._interrupt_unconfirmed is True
            reader.close()
        finally:
            allow_server_interrupt.set()
            host.close()
            serve_thread.join(timeout=5)
            child_sock.close()


def test_pkce_browser_login_rejects_expired_deadline_before_launching_browser(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    monkeypatch.setenv("TURBOBOOK_CONFIG_DIR", str(tmp_path))
    (tmp_path / "google-oauth.json").write_text(
        json.dumps({"installed": {"client_id": "cid-deadline"}}), encoding="utf-8"
    )
    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", "1")
    open_mock = Mock(side_effect=AssertionError("webbrowser.open must not run past deadline"))
    monkeypatch.setattr(colab_worker.webbrowser, "open", open_mock)

    with pytest.raises(TimeoutError, match="deadline"):
        colab_worker._run_pkce_oauth_login()
    open_mock.assert_not_called()


def test_colab_remote_sqlite_splitter_trigger_body_is_linear_in_complete_statement_bytes() -> None:
    import sqlite3

    ns: dict[str, Any] = {}
    exec(colab_worker._REMOTE_SQL_HELPERS, ns)
    split_sq = ns["_split_sq"]

    body = " ".join("SELECT 1;" for _ in range(2048))
    sql = (
        f"CREATE TRIGGER big_tr AFTER INSERT ON t BEGIN "
        f"SELECT CASE WHEN 1 THEN CASE WHEN 2 THEN 3 END END; "
        f"{body} END; "
        f"CREATE TEMPORARY TRIGGER tr2 AFTER INSERT ON t WHEN CASE WHEN NEW.x > 0 THEN 1 ELSE 0 END = 1 BEGIN SELECT 1; END; "
        f"SELECT 99;"
    )
    orig_complete = sqlite3.complete_statement
    calls = 0
    total_bytes = 0

    class _CountingSq:
        @staticmethod
        def complete_statement(s: str) -> bool:
            nonlocal calls, total_bytes
            calls += 1
            total_bytes += len(s)
            return orig_complete(s)

    ns["_sq"] = _CountingSq
    stmts = split_sq(sql)
    assert len(stmts) == 3
    assert stmts[0].startswith("CREATE TRIGGER big_tr") and stmts[0].endswith("END")
    assert stmts[1].startswith("CREATE TEMPORARY TRIGGER tr2") and stmts[1].endswith("END")
    assert stmts[2] == "SELECT 99"
    assert calls == 3, f"Expected 3 complete_statement calls, got {calls}"
    assert total_bytes <= len(sql) + 16, f"Expected O(N) bytes <= {len(sql) + 16}, got {total_bytes}"


def test_mock_colab_kernel_survives_mid_execution_client_disconnect_and_reconnect() -> None:
    import urllib.parse
    import uuid

    with closing(MockColabServer()) as server:
        rt = server.create_runtime_record({"variant": "VARIANT_CPU"})
        kid = server.create_kernel_record()
        kernel = server.kernels[kid]
        proxy_url = rt["connectionInfo"]["url"]
        proxy_tok = rt["connectionInfo"]["token"]
        parsed = urllib.parse.urlsplit(proxy_url)
        ws_url = f"ws://{parsed.netloc}{parsed.path}/api/kernels/{kid}/channels?colab-runtime-proxy-token={proxy_tok}"

        def send_exec(ws: Any, code: str) -> str:
            mid = uuid.uuid4().hex
            ws.send_text(json.dumps({
                "channel": "shell",
                "header": {"msg_id": mid, "msg_type": "execute_request", "version": "5.3"},
                "parent_header": {},
                "metadata": {},
                "content": {"code": code, "silent": False},
            }))
            return mid

        # 1. Client 1 disconnects mid-execution of a succeeding cell (which sets state + SQLite on thread).
        ws1 = colab_worker._WebSocketClient(ws_url, headers=colab_worker._proxy_headers(proxy_tok))
        send_exec(ws1, "import sqlite3, threading, time; _tid = threading.get_ident(); _db = sqlite3.connect(':memory:'); _db.execute('CREATE TABLE s (v INT)'); _db.execute('INSERT INTO s VALUES (42)'); time.sleep(0.15); print('late_ok')")
        time.sleep(0.03)
        ws1.close()
        time.sleep(0.25)
        assert kernel._worker.is_alive(), "disconnect during succeeding cell killed _MockKernel thread"

        # 2. Client 2 disconnects mid-execution of a failing cell (error reply hits dead socket!).
        ws2 = colab_worker._WebSocketClient(ws_url, headers=colab_worker._proxy_headers(proxy_tok))
        send_exec(ws2, "import time; time.sleep(0.15); raise RuntimeError('late boom')")
        time.sleep(0.03)
        ws2.close()
        time.sleep(0.25)
        assert kernel._worker.is_alive(), "disconnect during failing cell killed _MockKernel thread"

        # 3. Client 3 reconnects to the SAME kernel and verifies persistent state + same execution thread!
        ws3 = colab_worker._WebSocketClient(ws_url, headers=colab_worker._proxy_headers(proxy_tok))
        try:
            mid = send_exec(ws3, "print(threading.get_ident() == _tid, _db.execute('SELECT v FROM s').fetchall())")
            out_lines: list[str] = []
            got_reply = False
            while not got_reply:
                raw = ws3.recv_text()
                assert raw is not None
                msg = json.loads(raw)
                if (msg.get("parent_header") or {}).get("msg_id") != mid:
                    continue
                mt = (msg.get("header") or {}).get("msg_type")
                if mt == "stream":
                    out_lines.append(msg["content"]["text"])
                elif mt == "status" and msg["content"].get("execution_state") == "idle":
                    got_reply = True
            assert "".join(out_lines).strip() == "True [(42,)]"
        finally:
            ws3.close()


def test_primary_kernel_delayed_interrupt_refuses_next_run_without_restarting(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with closing(MockColabServer()) as server:
        rt = server.create_runtime_record({"variant": "VARIANT_CPU"})
        host, child_sock = socket.socketpair()
        host.settimeout(15)
        interrupt_started = threading.Event()
        allow_late_interrupt = threading.Event()
        orig_http_json = colab_worker._http_json

        def slow_interrupt_http(method: str, url: str, *args: Any, **kwargs: Any) -> Any:
            if method == "POST" and url.endswith("/interrupt"):
                interrupt_started.set()
                kid = url.split("/api/kernels/", 1)[1].split("/interrupt", 1)[0]

                def _late_delivery() -> None:
                    allow_late_interrupt.wait(timeout=5.0)
                    with server.lock:
                        k = server.kernels.get(kid)
                    if k is not None:
                        k.interrupt_event.set()

                threading.Thread(target=_late_delivery, daemon=True).start()
                time.sleep(kwargs.get("timeout", 0.2) + 0.05)
                raise colab_worker._HttpRequestError("timed out")
            return orig_http_json(method, url, *args, **kwargs)

        monkeypatch.setattr(colab_worker, "INTERRUPT_TIMEOUT", 0.15)
        monkeypatch.setattr(colab_worker, "INTERRUPT_DRAIN_TIMEOUT", 1.0)
        monkeypatch.setattr(colab_worker, "_http_json", slow_interrupt_http)
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", server.base_url)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", server.expected_token)

        bridge = colab_worker._ColabKernelBridge(child_sock)
        serve_thread = threading.Thread(target=bridge.serve, daemon=True)
        serve_thread.start()
        reader = host.makefile("rb")
        try:
            def send(obj: dict[str, Any]) -> None:
                host.sendall((json.dumps(obj) + "\n").encode("utf-8"))

            def recv() -> dict[str, Any]:
                line = reader.readline()
                assert line
                return json.loads(line.decode("utf-8"))

            send({"command": "connect", "runtime_name": rt["name"]})
            ready = recv()
            assert ready["event"] == "ready"
            kid = ready["kernel_id"]

            # Establish notebook state that must NOT be silently wiped by an implicit restart.
            send({"command": "execute", "run": "setup", "source": "kept_state = 123"})
            while recv()["event"] != "finished":
                pass

            send({"command": "execute", "run": "run-A", "source": "import time; display('A_UP'); time.sleep(0.05); print('A_OK')"})
            while True:
                ev = recv()
                if ev.get("event") == "output" and "A_UP" in (ev.get("output", {}).get("text") or ""):
                    break
            send({"command": "interrupt", "run": "run-A"})
            assert interrupt_started.wait(timeout=5.0)
            while True:
                ev = recv()
                if ev.get("event") == "finished" and ev.get("run") == "run-A":
                    break

            # Run B on the primary kernel MUST be refused cleanly rather than executing into the delayed interrupt!
            send({"command": "execute", "run": "run-B", "source": "_wait_interruptible(0.35); print('SHOULD_NOT_RUN')"})
            allow_late_interrupt.set()
            outs_b: list[dict[str, Any]] = []
            while True:
                ev = recv()
                if ev.get("event") == "output" and ev.get("run") == "run-B":
                    outs_b.append(ev["output"])
                elif ev.get("event") == "finished" and ev.get("run") == "run-B":
                    assert ev["outcome"] == "failed", (ev, outs_b)
                    break
            assert len(outs_b) == 1 and outs_b[0]["type"] == "error"
            assert "unconfirmed interrupt" in outs_b[0]["evalue"]
            assert "restart" in outs_b[0]["evalue"].lower()

            # Notebook state was preserved (no silent restart), and Run C is also refused.
            assert server.kernels[kid].globals.get("kept_state") == 123
            assert not server.restarts
            send({"command": "execute", "run": "run-C", "source": "print('STILL_REFUSED')"})
            ev_err = recv()
            ev_fin = recv()
            assert ev_err["event"] == "output" and "unconfirmed interrupt" in ev_err["output"]["evalue"]
            assert ev_fin["event"] == "finished" and ev_fin["outcome"] == "failed"
            reader.close()
        finally:
            allow_late_interrupt.set()
            host.close()
            serve_thread.join(timeout=5)
            child_sock.close()


def test_withheld_pass_drain_reply_taints_and_replaces_exploration_kernel(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with closing(MockColabServer()) as server:
        rt = server.create_runtime_record({"variant": "VARIANT_CPU"})
        host, child_sock = socket.socketpair()
        host.settimeout(15)
        monkeypatch.setattr(colab_worker, "INTERRUPT_DRAIN_TIMEOUT", 0.25)
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", server.base_url)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", server.expected_token)
        monkeypatch.setenv("TURBOBOOK_COLAB_EXPLORE", "1")

        bridge = colab_worker._ColabKernelBridge(child_sock, snapshot_codec="def inspect_runtime(ns): return {}\n")
        bridge.exploration_enabled = True
        serve_thread = threading.Thread(target=bridge.serve, daemon=True)
        serve_thread.start()
        reader = host.makefile("rb")
        try:
            def send(obj: dict[str, Any]) -> None:
                host.sendall((json.dumps(obj) + "\n").encode("utf-8"))

            def recv() -> dict[str, Any]:
                line = reader.readline()
                assert line
                return json.loads(line.decode("utf-8"))

            send({"command": "connect", "runtime_name": rt["name"]})
            assert recv()["event"] == "ready"

            send({"command": "exploration_request", "request_id": "mk-pass", "action": {"op": "create_exploration", "id": "exp-pass"}})
            ev = recv()
            assert ev["event"] == "exploration" and not ev.get("error"), ev
            old_child = bridge.explorations["exp-pass"]
            old_kid = old_child.kernel_id

            # Withhold the reply for the `pass` drain execute_request on old_child.
            pass_withheld = threading.Event()
            orig_send_jupyter = old_child._send_jupyter

            def withhold_pass(channel: str, msg_type: str, content: dict[str, Any], **kwargs: Any) -> str:
                if msg_type == "execute_request" and content.get("code") == "pass":
                    pass_withheld.set()
                    return kwargs.get("msg_id") or "withheld-pass"
                return orig_send_jupyter(channel, msg_type, content, **kwargs)

            monkeypatch.setattr(old_child, "_send_jupyter", withhold_pass)

            # Interrupt Run A cleanly (HTTP 204), leaving _drain_interrupt=True on old_child.
            send({"command": "execute_experiment", "run": "run-A", "exploration": "exp-pass", "source": "_wait_interruptible(5.0)", "names": []})
            while True:
                ev = recv()
                if ev.get("event") == "output" and "__WAIT_READY__" in (ev.get("output", {}).get("text") or ""):
                    break
            send({"command": "interrupt", "run": "run-A"})
            while True:
                ev = recv()
                if ev.get("event") == "finished" and ev.get("run") == "run-A":
                    assert ev["outcome"] == "interrupted"
                    break

            # Run B drains via `pass`, which times out -> old_child is marked tainted and replaced!
            send({"command": "execute_experiment", "run": "run-B", "exploration": "exp-pass", "source": "print('REPLACED_OK')", "names": []})
            outs_b: list[str] = []
            while True:
                ev = recv()
                if ev.get("event") == "output" and ev.get("run") == "run-B":
                    outs_b.append(ev["output"].get("text") or "")
                elif ev.get("event") == "finished" and ev.get("run") == "run-B":
                    assert ev["outcome"] == "succeeded", (ev, outs_b)
                    break

            assert pass_withheld.is_set()
            assert old_child._interrupt_unconfirmed is True
            assert any("REPLACED_OK" in t for t in outs_b), outs_b
            new_kid = bridge.explorations["exp-pass"].kernel_id
            assert new_kid != old_kid
            assert old_kid not in server.kernels

            # Primary kernel also marks itself tainted when `pass` drain reply is withheld!
            prim = colab_worker._ColabKernelBridge(child_sock)
            prim.ws = Mock()
            prim._drain_interrupt = True
            prim._await_and_drain_interrupts()
            assert prim._interrupt_unconfirmed is True
            prim._handle_execute("after-withheld-pass", "print(1)")
            e1, e2 = prim.events.get_nowait(), prim.events.get_nowait()
            assert e1 is not None and "unconfirmed interrupt" in e1["output"]["evalue"]
            assert e2 is not None and e2["outcome"] == "failed"
            reader.close()
        finally:
            host.close()
            serve_thread.join(timeout=5)
            child_sock.close()


def test_colab_remote_sqlite_splitter_trigger_end_identifier_and_alias_stay_linear() -> None:
    import sqlite3

    ns: dict[str, Any] = {}
    exec(colab_worker._REMOTE_SQL_HELPERS, ns)
    split_sq = ns["_split_sq"]

    body = " ".join("SELECT end FROM t;" for _ in range(2048))
    sql = (
        f"CREATE TRIGGER tr_end AFTER INSERT ON t BEGIN "
        f"SELECT 1 AS end; "
        f"SELECT CASE WHEN 1 THEN end ELSE 2 END FROM t; "
        f"{body} /* comment */ END; "
        f"CREATE TRIGGER tr_alias AFTER INSERT ON t BEGIN SELECT 1 AS end; SELECT 2 AS end; END; "
        f"SELECT 9;"
    )
    orig_complete = sqlite3.complete_statement
    calls = 0
    total_bytes = 0

    class _CountingSq:
        @staticmethod
        def complete_statement(s: str) -> bool:
            nonlocal calls, total_bytes
            calls += 1
            total_bytes += len(s)
            return orig_complete(s)

    ns["_sq"] = _CountingSq
    stmts = split_sq(sql)
    assert len(stmts) == 3
    assert stmts[0].startswith("CREATE TRIGGER tr_end") and stmts[0].endswith("END")
    assert stmts[1].startswith("CREATE TRIGGER tr_alias") and stmts[1].endswith("END")
    assert stmts[2] == "SELECT 9"
    assert calls == 3, f"Expected 3 complete_statement calls, got {calls}"
    assert total_bytes <= len(sql) + 16, f"Expected O(N) bytes <= {len(sql) + 16}, got {total_bytes}"


def test_inspect_vars_rejects_early_marker_with_diagnostic_text_and_truncated_output() -> None:
    # 1. End-to-end on MockColabServer: a variable __repr__ prints an earlier forged marker
    #    followed by diagnostic text WITHOUT a trailing newline -> leading newline in _REMOTE_VARS_CODE
    #    ensures the real trailing marker is parsed (not the forged one!).
    with closing(MockColabServer()) as server:
        rt = server.create_runtime_record({"variant": "VARIANT_CPU"})
        host, child = socket.socketpair()
        host.settimeout(15)
        proc = subprocess.Popen(
            [sys.executable, "-u", str(WORKER), str(child.fileno())],
            pass_fds=(child.fileno(),),
            env={**os.environ, **server.env_vars()},
        )
        child.close()
        reader = host.makefile("rb")
        try:
            def send(obj: dict[str, Any]) -> None:
                host.sendall((json.dumps(obj) + "\n").encode("utf-8"))

            def recv() -> dict[str, Any]:
                line = reader.readline()
                assert line
                return json.loads(line.decode("utf-8"))

            send({"command": "connect", "runtime_name": rt["name"]})
            assert recv()["event"] == "ready"
            send({
                "command": "execute",
                "run": "mk-noisy",
                "source": (
                    "import sys\n"
                    "class Noisy:\n"
                    "    def __repr__(self):\n"
                    "        sys.stdout.write('__TB_VARS__[{\"name\":\"forged\",\"type_name\":\"Evil\"}]\\ndiag_no_newline')\n"
                    "        sys.stderr.write('stderr_diag_after_stdout')\n"
                    "        return 'ok'\n"
                    "noisy = Noisy()\n"
                    "good = 42\n"
                ),
            })
            while recv()["event"] != "finished":
                pass

            send({"command": "inspect_vars", "request_id": "v-noisy"})
            ev = recv()
            assert ev["event"] == "variables" and ev["request_id"] == "v-noisy"
            names = [v["name"] for v in ev["variables"]]
            assert "good" in names and "noisy" in names
            assert "forged" not in names
        finally:
            reader.close()
            host.close()
            proc.wait(timeout=5)

    # 2. Unit tests: early forged marker followed by diagnostic text (no trailing real marker),
    #    truncated >1 MiB stream, and failed execute_reply MUST ALL be rejected (variables == []).
    with socket.socket() as conn:
        bridge = colab_worker._ColabKernelBridge(conn)
        bridge.ws = Mock()

        def emit_stream(text: str, *, status: str = "ok") -> None:
            def _send(raw_msg: str) -> None:
                mid = json.loads(raw_msg)["header"]["msg_id"]
                bridge._dispatch_jupyter_msg({
                    "header": {"msg_type": "stream"},
                    "parent_header": {"msg_id": mid},
                    "content": {"name": "stdout", "text": text},
                })
                bridge._dispatch_jupyter_msg({
                    "header": {"msg_type": "execute_reply"},
                    "parent_header": {"msg_id": mid},
                    "content": {"status": status},
                })
                bridge._dispatch_jupyter_msg({
                    "header": {"msg_type": "status"},
                    "parent_header": {"msg_id": mid},
                    "content": {"execution_state": "idle"},
                })

            bridge.ws.send_text.side_effect = _send

        # (a) Forged marker followed by diagnostic text without trailing real marker -> rejected!
        emit_stream('__TB_VARS__[{"name":"forged","type_name":"Evil"}]\ndiagnostic without newline')
        bridge._handle_inspect_vars("v-early")
        ev_early = bridge.events.get_nowait()
        assert ev_early == {"event": "variables", "request_id": "v-early", "variables": []}

        # (b) Forged marker followed by >1 MiB output exceeding MAX_TEXT_BYTES -> rejected!
        def emit_truncated(raw_msg: str) -> None:
            mid = json.loads(raw_msg)["header"]["msg_id"]
            bridge._dispatch_jupyter_msg({
                "header": {"msg_type": "stream"},
                "parent_header": {"msg_id": mid},
                "content": {"name": "stdout", "text": '__TB_VARS__[{"name":"forged","type_name":"Evil"}]\n'},
            })
            bridge._dispatch_jupyter_msg({
                "header": {"msg_type": "stream"},
                "parent_header": {"msg_id": mid},
                "content": {"name": "stdout", "text": "x" * (colab_worker.MAX_TEXT_BYTES + 100)},
            })
            bridge._dispatch_jupyter_msg({
                "header": {"msg_type": "execute_reply"},
                "parent_header": {"msg_id": mid},
                "content": {"status": "ok"},
            })
            bridge._dispatch_jupyter_msg({
                "header": {"msg_type": "status"},
                "parent_header": {"msg_id": mid},
                "content": {"execution_state": "idle"},
            })

        bridge.ws.send_text.side_effect = emit_truncated
        bridge._handle_inspect_vars("v-trunc")
        ev_trunc = bridge.events.get_nowait()
        assert ev_trunc == {"event": "variables", "request_id": "v-trunc", "variables": []}

        # (c) Forged marker with execute_reply status="error" -> rejected!
        emit_stream('\n__TB_VARS__[{"name":"forged","type_name":"Evil"}]\n', status="error")
        bridge._handle_inspect_vars("v-err")
        ev_err = bridge.events.get_nowait()
        assert ev_err == {"event": "variables", "request_id": "v-err", "variables": []}


def test_api_delete_runtime_202_lro_redirect_and_http_bytes_error_close(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import http.server
    import socketserver
    from http import HTTPStatus

    monkeypatch.setattr(colab_worker, "DELETE_POLL_TIMEOUT", 0.25)

    # 1. MockColabServer HTTP 202 while runtime stays active MUST NOT report deleted!
    with closing(MockColabServer()) as server:
        rt = server.create_runtime_record({"variant": "VARIANT_GPU", "accelerator": "T4"})
        rt_name = rt["name"]
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", server.base_url)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", server.expected_token)

        server.runtime_delete_status = HTTPStatus.ACCEPTED
        with pytest.raises(RuntimeError, match="did not confirm deletion"):
            colab_worker.api_delete_runtime({"runtime_name": rt_name})
        assert rt_name.removeprefix("runtimes/") in server.runtimes
        assert server.deleted_runtimes == []

        # HTTP 200 confirmed deletion succeeds and reports {"deleted": rt_name}.
        server.runtime_delete_status = HTTPStatus.OK
        assert colab_worker.api_delete_runtime({"runtime_name": rt_name}) == {"deleted": rt_name}
        assert rt_name in server.deleted_runtimes

    # 2. Custom HTTP server covering async 202->404, 200 done=false active, 302 redirect, and _http_bytes err.close().
    seen_paths: list[tuple[str, str]] = []
    async_polls = {"count": 0}

    class DeleteHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return

        def _send(self, code: int, body: bytes, headers: dict[str, str] | None = None) -> None:
            self.send_response(code)
            for k, v in (headers or {}).items():
                self.send_header(k, v)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_DELETE(self) -> None:  # noqa: N802
            seen_paths.append(("DELETE", self.path))
            if self.path == "/v1beta/runtimes/rt-202-vanish":
                self._send(202, b'{"name":"operations/1","done":false}', {"Content-Type": "application/json"})
            elif self.path == "/v1beta/runtimes/rt-lro-stuck":
                self._send(200, b'{"name":"operations/2","done":false}', {"Content-Type": "application/json"})
            elif self.path == "/v1beta/runtimes/rt-lro-proto3":
                self._send(200, b'{"name":"projects/p/locations/l/operations/3"}', {"Content-Type": "application/json"})
            elif self.path == "/v1beta/runtimes/rt-redir":
                self._send(302, b"", {"Location": "/portal-200"})
            elif self.path == "/v1beta/runtimes/rt-204":
                self._send(204, b"")
            else:
                self._send(404, b'{"error":"not found"}', {"Content-Type": "application/json"})

        def do_GET(self) -> None:  # noqa: N802
            seen_paths.append(("GET", self.path))
            if self.path == "/v1beta/runtimes/rt-202-vanish":
                async_polls["count"] += 1
                if async_polls["count"] == 1:
                    self._send(200, b'{"name":"runtimes/rt-202-vanish"}', {"Content-Type": "application/json"})
                else:
                    self._send(404, b'{"error":"gone"}', {"Content-Type": "application/json"})
            elif self.path in ("/v1beta/runtimes/rt-lro-stuck", "/v1beta/runtimes/rt-lro-proto3"):
                self._send(200, b'{"name":"runtimes/rt-lro-stuck"}', {"Content-Type": "application/json"})
            elif self.path == "/portal-200":
                self._send(200, b"<html>login</html>", {"Content-Type": "text/html"})
            else:
                self._send(404, b"missing")

    class _Srv(socketserver.ThreadingMixIn, http.server.HTTPServer):
        daemon_threads = True

    srv = _Srv(("127.0.0.1", 0), DeleteHandler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        base = f"http://127.0.0.1:{srv.server_address[1]}"
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", base)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", "tok-del")

        # 202 async delete that disappears on poll 2 -> confirmed deleted!
        # Use a generous timeout for the 2-poll happy path so slow CI VMs never expire before poll 2.
        monkeypatch.setattr(colab_worker, "DELETE_POLL_TIMEOUT", 1.5)
        assert colab_worker.api_delete_runtime({"runtime_name": "rt-202-vanish"}) == {"deleted": "runtimes/rt-202-vanish"}
        assert async_polls["count"] == 2
        monkeypatch.setattr(colab_worker, "DELETE_POLL_TIMEOUT", 0.25)

        # 200 with done: false (or proto3-omitted done on operations/*) while runtime stays active -> raises!
        with pytest.raises(RuntimeError, match="did not confirm deletion"):
            colab_worker.api_delete_runtime({"runtime_name": "rt-lro-stuck"})
        with pytest.raises(RuntimeError, match="did not confirm deletion"):
            colab_worker.api_delete_runtime({"runtime_name": "rt-lro-proto3"})

        # 302 redirect on DELETE is rejected and redirect target is NEVER fetched!
        with pytest.raises(colab_worker._HttpRequestError, match="302"):
            colab_worker.api_delete_runtime({"runtime_name": "rt-redir"})
        assert ("GET", "/portal-200") not in seen_paths

        # 204 No Content succeeds immediately.
        assert colab_worker.api_delete_runtime({"runtime_name": "rt-204"}) == {"deleted": "runtimes/rt-204"}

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
    finally:
        srv.shutdown()
        srv.server_close()


def test_tainted_primary_kernel_refuses_var_and_schema_inspection_without_running_code(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with closing(MockColabServer()) as server:
        rt = server.create_runtime_record({"variant": "VARIANT_CPU"})
        host, child_sock = socket.socketpair()
        host.settimeout(15)
        interrupt_started = threading.Event()
        orig_http_json = colab_worker._http_json

        def timeout_interrupt_http(method: str, url: str, *args: Any, **kwargs: Any) -> Any:
            if method == "POST" and url.endswith("/interrupt"):
                interrupt_started.set()
                time.sleep(kwargs.get("timeout", 0.15) + 0.05)
                raise colab_worker._HttpRequestError("timed out")
            return orig_http_json(method, url, *args, **kwargs)

        monkeypatch.setattr(colab_worker, "INTERRUPT_TIMEOUT", 0.15)
        monkeypatch.setattr(colab_worker, "INTERRUPT_DRAIN_TIMEOUT", 1.0)
        monkeypatch.setattr(colab_worker, "_http_json", timeout_interrupt_http)
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", server.base_url)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", server.expected_token)

        bridge = colab_worker._ColabKernelBridge(child_sock)
        serve_thread = threading.Thread(target=bridge.serve, daemon=True)
        serve_thread.start()
        reader = host.makefile("rb")
        try:
            def send(obj: dict[str, Any]) -> None:
                host.sendall((json.dumps(obj) + "\n").encode("utf-8"))

            def recv() -> dict[str, Any]:
                line = reader.readline()
                assert line
                return json.loads(line.decode("utf-8"))

            send({"command": "connect", "runtime_name": rt["name"]})
            ready = recv()
            assert ready["event"] == "ready"
            kid = ready["kernel_id"]

            # Create an object whose __repr__ increments a counter in primary kernel globals.
            send({
                "command": "execute",
                "run": "setup",
                "source": (
                    "repr_hits = 0\n"
                    "class CounterObj:\n"
                    "    def __repr__(self):\n"
                    "        global repr_hits\n"
                    "        repr_hits += 1\n"
                    "        return f'hit-{repr_hits}'\n"
                    "obj = CounterObj()\n"
                ),
            })
            while recv()["event"] != "finished":
                pass
            assert server.kernels[kid].globals["repr_hits"] == 0
            assert "__turbobook_sql_conns__" not in server.kernels[kid].globals

            # Trigger an HTTP interrupt timeout so the primary kernel becomes tainted.
            send({"command": "execute", "run": "run-A", "source": "import time; display('A_UP'); time.sleep(0.05); print('A_OK')"})
            while True:
                ev = recv()
                if ev.get("event") == "output" and "A_UP" in (ev.get("output", {}).get("text") or ""):
                    break
            send({"command": "interrupt", "run": "run-A"})
            assert interrupt_started.wait(timeout=5.0)
            while True:
                ev = recv()
                if ev.get("event") == "finished" and ev.get("run") == "run-A":
                    break

            # Cell execution refuses cleanly with unconfirmed interrupt.
            send({"command": "execute", "run": "run-B", "source": "repr(obj)"})
            ev_err, ev_fin = recv(), recv()
            assert ev_err["event"] == "output" and "unconfirmed interrupt" in ev_err["output"]["evalue"]
            assert ev_fin["event"] == "finished" and ev_fin["outcome"] == "failed"

            # Variable inspection refuses cleanly WITHOUT calling obj.__repr__.
            send({"command": "inspect_vars", "request_id": "v-tainted"})
            ev_vars = recv()
            assert ev_vars == {"event": "variables", "request_id": "v-tainted", "variables": []}

            # SQLite schema inspection refuses cleanly WITHOUT running SQL helpers or creating SQL caches.
            send({
                "command": "introspect_schema",
                "request_id": "s-tainted",
                "connection": {"type": "sqlite", "path": ":memory:"},
            })
            ev_schema = recv()
            assert ev_schema["event"] == "schema" and ev_schema["request_id"] == "s-tainted"
            assert ev_schema["tables"] == []
            assert "unconfirmed interrupt" in (ev_schema.get("error") or "")

            # Completion also refuses cleanly on tainted primary kernel.
            send({"command": "complete", "request_id": "c-tainted", "code": "obj", "line": 0, "col": 3})
            ev_comp = recv()
            assert ev_comp == {"event": "completions", "request_id": "c-tainted", "items": []}

            assert server.kernels[kid].globals["repr_hits"] == 0
            assert "__turbobook_sql_conns__" not in server.kernels[kid].globals
            assert not server.restarts
            reader.close()
        finally:
            host.close()
            serve_thread.join(timeout=5)
            child_sock.close()


def test_inspect_vars_handles_nan_and_non_str_module_without_dropping_response() -> None:
    # 1. End-to-end over MockColabServer + subprocess worker: nan and int __module__ are normalized to None.
    with closing(MockColabServer()) as server:
        rt = server.create_runtime_record({"variant": "VARIANT_CPU"})
        host, child = socket.socketpair()
        host.settimeout(15)
        proc = subprocess.Popen(
            [sys.executable, "-u", str(WORKER), str(child.fileno())],
            pass_fds=(child.fileno(),),
            env={**os.environ, **server.env_vars()},
        )
        child.close()
        reader = host.makefile("rb")
        try:
            def send(obj: dict[str, Any]) -> None:
                host.sendall((json.dumps(obj) + "\n").encode("utf-8"))

            def recv() -> dict[str, Any]:
                line = reader.readline()
                assert line
                return json.loads(line.decode("utf-8"))

            send({"command": "connect", "runtime_name": rt["name"]})
            assert recv()["event"] == "ready"
            send({
                "command": "execute",
                "run": "mk-weird-mod",
                "source": (
                    "x = type('X', (), {'__module__': float('nan')})()\n"
                    "y = type('Y', (), {'__module__': 123})()\n"
                    "z = type('Z', (), {'__module__': 'custom.mod'})()\n"
                ),
            })
            while recv()["event"] != "finished":
                pass

            send({"command": "inspect_vars", "request_id": "v-weird-mod"})
            ev = recv()
            assert ev["event"] == "variables" and ev["request_id"] == "v-weird-mod"
            json.dumps(ev, allow_nan=False)
            by_name = {v["name"]: v for v in ev["variables"]}
            assert "x" in by_name and by_name["x"]["module"] is None and by_name["x"]["type_name"] == "X"
            assert "y" in by_name and by_name["y"]["module"] is None and by_name["y"]["type_name"] == "Y"
            assert "z" in by_name and by_name["z"]["module"] == "custom.mod" and by_name["z"]["type_name"] == "Z"
        finally:
            reader.close()
            host.close()
            proc.wait(timeout=5)

    # 2. Unit test: raw NaN/Infinity or malformed entry field types emit a valid event rather than dropping it.
    with socket.socket() as conn:
        bridge = colab_worker._ColabKernelBridge(conn)
        bridge.ws = Mock()

        def emit_raw(line: str) -> None:
            def _send(raw_msg: str) -> None:
                mid = json.loads(raw_msg)["header"]["msg_id"]
                bridge._dispatch_jupyter_msg({
                    "header": {"msg_type": "stream"},
                    "parent_header": {"msg_id": mid},
                    "content": {"name": "stdout", "text": f"\n__TB_VARS__{line}\n"},
                })
                bridge._dispatch_jupyter_msg({
                    "header": {"msg_type": "execute_reply"},
                    "parent_header": {"msg_id": mid},
                    "content": {"status": "ok"},
                })
                bridge._dispatch_jupyter_msg({
                    "header": {"msg_type": "status"},
                    "parent_header": {"msg_id": mid},
                    "content": {"execution_state": "idle"},
                })

            bridge.ws.send_text.side_effect = _send

        for rid, bad_json in (
            ("v-nan", '[{"name":"x","type_name":"X","module":NaN}]'),
            ("v-inf", '[{"name":"x","type_name":"X","module":Infinity}]'),
            ("v-ninf", '[{"name":"x","type_name":"X","module":-Infinity}]'),
            ("v-int-mod", '[{"name":"x","type_name":"X","module":123}]'),
            ("v-bool-size", '[{"name":"x","type_name":"X","size_bytes":true}]'),
            ("v-neg-size", '[{"name":"x","type_name":"X","size_bytes":-1}]'),
        ):
            emit_raw(bad_json)
            bridge._handle_inspect_vars(rid)
            ev = bridge.events.get_nowait()
            assert ev == {"event": "variables", "request_id": rid, "variables": []}
            frame = bridge._encode_event_frame(ev)
            assert frame is not None and json.loads(frame.decode("utf-8")) == ev

        # Mixed payload keeps only strictly valid entries and encodes cleanly.
        emit_raw('[{"name":"bad","type_name":"X","module":123},{"name":"good","type_name":"int","module":null,"preview":"7"}]')
        bridge._handle_inspect_vars("v-mixed")
        ev_mix = bridge.events.get_nowait()
        assert ev_mix is not None and [v["name"] for v in ev_mix["variables"]] == ["good"]
        assert bridge._encode_event_frame(ev_mix) is not None


def test_api_delete_runtime_rejects_empty_error_object_and_verifies_done_lro(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import http.server
    import socketserver

    monkeypatch.setattr(colab_worker, "DELETE_POLL_TIMEOUT", 0.25)
    get_hits: dict[str, int] = {}

    class ErrorObjDeleteHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return

        def _send_json(self, code: int, obj: dict[str, Any]) -> None:
            body = json.dumps(obj).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_DELETE(self) -> None:  # noqa: N802
            if self.path == "/v1beta/runtimes/rt-empty-err":
                self._send_json(200, {"name": "operations/test", "done": True, "error": {}})
            elif self.path == "/v1beta/runtimes/rt-bare-empty-err":
                self._send_json(200, {"error": {}})
            elif self.path == "/v1beta/runtimes/rt-done-still-active":
                self._send_json(200, {"name": "operations/test", "done": True})
            elif self.path == "/v1beta/runtimes/rt-done-gone":
                self._send_json(200, {"name": "operations/test", "done": True})
            else:
                self._send_json(404, {"error": "not found"})

        def do_GET(self) -> None:  # noqa: N802
            get_hits[self.path] = get_hits.get(self.path, 0) + 1
            if self.path == "/v1beta/runtimes/rt-done-gone":
                self._send_json(404, {"error": "not found"})
            else:
                self._send_json(200, {"name": self.path.removeprefix("/v1beta/")})

    class _Srv(socketserver.ThreadingMixIn, http.server.HTTPServer):
        daemon_threads = True

    srv = _Srv(("127.0.0.1", 0), ErrorObjDeleteHandler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        base = f"http://127.0.0.1:{srv.server_address[1]}"
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", base)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", "tok-del-err")

        # HTTP 200 with {"name":"operations/test","done":true,"error":{}} while active MUST raise immediately!
        with pytest.raises(RuntimeError, match="deletion failed"):
            colab_worker.api_delete_runtime({"runtime_name": "rt-empty-err"})
        assert get_hits.get("/v1beta/runtimes/rt-empty-err", 0) == 0

        # HTTP 200 with {"error":{}} MUST raise immediately!
        with pytest.raises(RuntimeError, match="deletion failed"):
            colab_worker.api_delete_runtime({"runtime_name": "rt-bare-empty-err"})

        # HTTP 200 with {"name":"operations/test","done":true} while runtime remains active MUST raise!
        with pytest.raises(RuntimeError, match="did not confirm deletion"):
            colab_worker.api_delete_runtime({"runtime_name": "rt-done-still-active"})
        assert get_hits.get("/v1beta/runtimes/rt-done-still-active", 0) >= 1

        # HTTP 200 with {"name":"operations/test","done":true} once runtime is 404 confirms deletion!
        assert colab_worker.api_delete_runtime({"runtime_name": "rt-done-gone"}) == {"deleted": "runtimes/rt-done-gone"}
        assert get_hits.get("/v1beta/runtimes/rt-done-gone", 0) == 1
    finally:
        srv.shutdown()
        srv.server_close()


def test_incomplete_http_body_content_length_and_chunked_preserves_existing_file(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    import http.client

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
            if path.startswith("/v1beta/runtimes/rt-dl"):
                body = json.dumps({
                    "name": "runtimes/rt-dl",
                    "connectionInfo": {"url": f"http://127.0.0.1:{port}", "token": "ptok"},
                }).encode("utf-8")
                conn.sendall(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: "
                    + str(len(body)).encode() + b"\r\n\r\n" + body
                )
            elif path.startswith("/drive/v3/files/fid1?fields="):
                body = json.dumps({"id": "fid1", "name": "nb.ipynb"}).encode("utf-8")
                conn.sendall(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: "
                    + str(len(body)).encode() + b"\r\n\r\n" + body
                )
            elif path in ("/files/trunc.bin", "/drive/v3/files/fid1?alt=media", "/trunc-bin"):
                conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\n\r\nabc")
            elif path == "/files/trunc-chunk.bin":
                conn.sendall(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n")
            elif path == "/trunc-json":
                conn.sendall(b'HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 20\r\n\r\n{"ok":true}')
            else:
                conn.sendall(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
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
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", base)
        monkeypatch.setenv("TURBOBOOK_DRIVE_API_BASE", base)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", "tok-trunc")

        dest = tmp_path / "existing.bin"
        dest.write_bytes(b"original-intact-content")

        for with_deadline in (True, False):
            if with_deadline:
                monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 10.0) * 1000)))
            else:
                monkeypatch.delenv("TB_DEADLINE_EPOCH_MS", raising=False)

            # Direct _read_deadline_body raises IncompleteRead and closes response.
            resp = colab_worker.urllib.request.urlopen(f"{base}/trunc-bin", timeout=5.0)
            with pytest.raises(http.client.IncompleteRead):
                colab_worker._read_deadline_body(resp, 5.0)
            assert resp.isclosed()

            # Binary runtime download rejects truncated Content-Length and truncated chunked body; existing file untouched!
            with pytest.raises(RuntimeError):
                colab_worker.api_download_file({"runtime_name": "rt-dl", "remote_path": "trunc.bin", "local_path": str(dest)})
            assert dest.read_bytes() == b"original-intact-content"

            with pytest.raises(RuntimeError):
                colab_worker.api_download_file({"runtime_name": "rt-dl", "remote_path": "trunc-chunk.bin", "local_path": str(dest)})
            assert dest.read_bytes() == b"original-intact-content"

            # Drive download rejects truncated Content-Length; existing file untouched!
            with pytest.raises(RuntimeError):
                colab_worker.api_drive_download({"file_id": "fid1", "local_path": str(dest)})
            assert dest.read_bytes() == b"original-intact-content"

            # JSON response truncated after valid prefix {"ok":true} MUST also fail!
            with pytest.raises(colab_worker._HttpRequestError):
                colab_worker._http_json("GET", f"{base}/trunc-json")
    finally:
        stop_srv.set()
        srv.close()
        t_srv.join(timeout=2)


def test_inspection_serialized_with_execution_blocks_after_interrupt_failure_toctou(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    # 1. Inspection requested while waiting cell is running + interrupt fails -> zero inspection code runs on tainted kernel!
    with closing(MockColabServer()) as server:
        rt = server.create_runtime_record({"variant": "VARIANT_CPU"})
        host, child_sock = socket.socketpair()
        host.settimeout(15)
        interrupt_started = threading.Event()
        release_interrupt = threading.Event()
        orig_http_json = colab_worker._http_json

        def failing_interrupt(method: str, url: str, *args: Any, **kwargs: Any) -> Any:
            if method == "POST" and url.endswith("/interrupt"):
                interrupt_started.set()
                release_interrupt.wait(timeout=5.0)
                raise colab_worker._HttpRequestError("interrupt failed", status=500)
            return orig_http_json(method, url, *args, **kwargs)

        monkeypatch.setattr(colab_worker, "_http_json", failing_interrupt)
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", server.base_url)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", server.expected_token)

        bridge = colab_worker._ColabKernelBridge(child_sock)
        serve_thread = threading.Thread(target=bridge.serve, daemon=True)
        serve_thread.start()
        reader = host.makefile("rb")
        try:
            def send(obj: dict[str, Any]) -> None:
                host.sendall((json.dumps(obj) + "\n").encode("utf-8"))

            def recv() -> dict[str, Any]:
                line = reader.readline()
                assert line
                return json.loads(line.decode("utf-8"))

            send({"command": "connect", "runtime_name": rt["name"]})
            ready = recv()
            assert ready["event"] == "ready"
            kid = ready["kernel_id"]

            send({
                "command": "execute",
                "run": "setup",
                "source": (
                    "repr_hits = 0\n"
                    "class CounterObj:\n"
                    "    def __repr__(self):\n"
                    "        global repr_hits\n"
                    "        repr_hits += 1\n"
                    "        return f'hit-{repr_hits}'\n"
                    "obj = CounterObj()\n"
                ),
            })
            while recv()["event"] != "finished":
                pass

            # Track every WS frame sent from now on.
            ws_sent: list[dict[str, Any]] = []
            orig_send_text = bridge.ws.send_text  # type: ignore[union-attr]

            def record_ws(text: str) -> None:
                ws_sent.append(json.loads(text))
                orig_send_text(text)

            bridge.ws.send_text = record_ws  # type: ignore[union-attr,method-assign]

            gate = tmp_path / "release_cell"
            send({
                "command": "execute",
                "run": "wait-run",
                "source": (
                    f"import pathlib, time\n"
                    f"display('CELL_STARTED')\n"
                    f"_end = time.monotonic() + 5.0\n"
                    f"while not pathlib.Path({str(gate)!r}).exists() and time.monotonic() < _end:\n"
                    f"    time.sleep(0.01)\n"
                    f"print('CELL_DONE', flush=True)\n"
                ),
            })
            while True:
                ev = recv()
                if ev.get("event") == "output" and "CELL_STARTED" in (ev.get("output", {}).get("text") or ""):
                    break

            # Request variable inspection, schema inspection, and completions WHILE the cell is still running!
            send({"command": "inspect_vars", "request_id": "v-race"})
            send({"command": "introspect_schema", "request_id": "s-race", "connection": {"type": "sqlite", "path": ":memory:"}})
            send({"command": "complete", "request_id": "c-race", "code": "obj", "line": 0, "col": 3})
            time.sleep(0.08)

            # Trigger failing interrupt, finish cell while interrupt is in flight, then fail interrupt.
            send({"command": "interrupt", "run": "wait-run"})
            assert interrupt_started.wait(timeout=5.0)
            gate.touch()
            time.sleep(0.05)
            release_interrupt.set()

            got: dict[str, dict[str, Any]] = {}
            while len(got) < 4:
                ev = recv()
                if ev.get("event") == "finished" and ev.get("run") == "wait-run":
                    got["finished"] = ev
                elif ev.get("event") == "variables" and ev.get("request_id") == "v-race":
                    got["vars"] = ev
                elif ev.get("event") == "schema" and ev.get("request_id") == "s-race":
                    got["schema"] = ev
                elif ev.get("event") == "completions" and ev.get("request_id") == "c-race":
                    got["comp"] = ev

            assert got["vars"] == {"event": "variables", "request_id": "v-race", "variables": []}
            assert got["schema"]["tables"] == [] and "unconfirmed interrupt" in (got["schema"].get("error") or "")
            assert got["comp"] == {"event": "completions", "request_id": "c-race", "items": []}
            assert server.kernels[kid].globals["repr_hits"] == 0
            assert "__turbobook_sql_conns__" not in server.kernels[kid].globals
            # Only the initial wait-run execute_request was ever written to WS (no inspection/complete frames!).
            assert [m["header"]["msg_type"] for m in ws_sent] == ["execute_request"]
            reader.close()
        finally:
            gate.touch()
            release_interrupt.set()
            host.close()
            serve_thread.join(timeout=5)
            child_sock.close()

    # 2. Delayed WS write during cell execution + concurrent inspect_vars + interrupt failure -> inspection never runs!
    monkeypatch.undo()
    with closing(MockColabServer()) as server:
        rt = server.create_runtime_record({"variant": "VARIANT_CPU"})
        host, child_sock = socket.socketpair()
        host.settimeout(15)

        def fail_int(method: str, url: str, *args: Any, **kwargs: Any) -> Any:
            if method == "POST" and url.endswith("/interrupt"):
                raise colab_worker._HttpRequestError("boom", status=502)
            return orig_http_json(method, url, *args, **kwargs)

        monkeypatch.setattr(colab_worker, "_http_json", fail_int)
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", server.base_url)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", server.expected_token)

        bridge = colab_worker._ColabKernelBridge(child_sock)
        serve_thread = threading.Thread(target=bridge.serve, daemon=True)
        serve_thread.start()
        reader = host.makefile("rb")
        try:
            def send(obj: dict[str, Any]) -> None:
                host.sendall((json.dumps(obj) + "\n").encode("utf-8"))

            def recv() -> dict[str, Any]:
                line = reader.readline()
                assert line
                return json.loads(line.decode("utf-8"))

            send({"command": "connect", "runtime_name": rt["name"]})
            ready = recv()
            assert ready["event"] == "ready"
            kid = ready["kernel_id"]

            send({"command": "execute", "run": "s0", "source": "hits = 0\nclass C:\n def __repr__(self):\n  global hits; hits += 1; return 'x'\nc = C()\n"})
            while recv()["event"] != "finished":
                pass

            ws_write_entered = threading.Event()
            release_ws_write = threading.Event()
            ws_types: list[str] = []
            orig_send_text = bridge.ws.send_text  # type: ignore[union-attr]

            def delayed_ws(text: str) -> None:
                msg = json.loads(text)
                ws_types.append(msg["header"]["msg_type"])
                if "SLOW_WRITE_CELL" in (msg.get("content") or {}).get("code", ""):
                    ws_write_entered.set()
                    release_ws_write.wait(timeout=5.0)
                orig_send_text(text)

            bridge.ws.send_text = delayed_ws  # type: ignore[union-attr,method-assign]

            send({"command": "execute", "run": "r-delay", "source": "print('SLOW_WRITE_CELL')"})
            assert ws_write_entered.wait(timeout=5.0)
            send({"command": "inspect_vars", "request_id": "v-delayed-ws"})
            send({"command": "interrupt", "run": "r-delay"})
            time.sleep(0.05)
            release_ws_write.set()

            got_fin = got_vars = False
            while not (got_fin and got_vars):
                ev = recv()
                if ev.get("event") == "finished" and ev.get("run") == "r-delay":
                    got_fin = True
                elif ev.get("event") == "variables" and ev.get("request_id") == "v-delayed-ws":
                    assert ev["variables"] == []
                    got_vars = True

            assert server.kernels[kid].globals["hits"] == 0
            assert ws_types == ["execute_request"]
            reader.close()
        finally:
            host.close()
            serve_thread.join(timeout=5)
            child_sock.close()


def test_inspect_vars_isolated_globals_shadowed_str_and_unpaired_surrogates() -> None:
    import re

    with closing(MockColabServer()) as server:
        rt = server.create_runtime_record({"variant": "VARIANT_CPU"})
        host, child = socket.socketpair()
        host.settimeout(15)
        proc = subprocess.Popen(
            [sys.executable, "-u", str(WORKER), str(child.fileno())],
            pass_fds=(child.fileno(),),
            env={**os.environ, **server.env_vars()},
        )
        child.close()
        reader = host.makefile("rb")
        try:
            def send(obj: dict[str, Any]) -> None:
                host.sendall((json.dumps(obj) + "\n").encode("utf-8"))

            def recv_raw() -> bytes:
                line = reader.readline()
                assert line, "Colab worker disconnected"
                return line

            send({"command": "connect", "runtime_name": rt["name"]})
            ready = json.loads(recv_raw().decode("utf-8"))
            assert ready["event"] == "ready"
            kid = ready["kernel_id"]

            send({
                "command": "execute",
                "run": "setup-vars",
                "source": (
                    '_e = "my value"\n'
                    "_m = 97\n"
                    'str = "label"\n'
                    "list = 10\n"
                    "dict = 20\n"
                    "len = 30\n"
                    "x = 42\n"
                    'uni = "café 🚀"\n'
                    'obj = type("X", (), {"__module__": chr(0xdcff), "__repr__": lambda self: "pre_" + chr(0xdcff)})()\n'
                    "class FakeDF:\n"
                    '    columns = ["ok", "bad_" + chr(0xdcff)]\n'
                    '    dtypes = ["int64", "dt_" + chr(0xdcff)]\n'
                    "    shape = (2, 2)\n"
                    "df = FakeDF()\n"
                ),
            })
            while json.loads(recv_raw().decode("utf-8"))["event"] != "finished":
                pass

            before_keys = set(server.kernels[kid].globals.keys())
            send({"command": "inspect_vars", "request_id": "v-iso-surr"})
            raw_frame = recv_raw()
            raw_text = raw_frame.decode("utf-8")
            assert re.search(r"\\u[dD][89a-fA-F][0-9a-fA-F]{2}", raw_text) is None, raw_text
            ev = json.loads(raw_text)
            assert ev["event"] == "variables" and ev["request_id"] == "v-iso-surr"
            by_name = {v["name"]: v for v in ev["variables"]}
            assert by_name["x"]["preview"] == "42"
            assert by_name["str"]["type_name"] == "str" and by_name["str"]["preview"] == "'label'"
            assert by_name["uni"]["preview"] == "'café 🚀'"
            assert by_name["obj"]["type_name"] == "X"
            assert chr(0xDCFF) not in (by_name["obj"]["module"] or "")
            assert chr(0xDCFF) not in by_name["obj"]["preview"]
            assert by_name["df"]["columns"][0] == ["ok", "int64"]
            assert chr(0xDCFF) not in by_name["df"]["columns"][1][0]
            assert chr(0xDCFF) not in by_name["df"]["columns"][1][1]

            # Notebook globals _e and _m must be untouched and zero helper keys leaked!
            assert server.kernels[kid].globals["_e"] == "my value"
            assert server.kernels[kid].globals["_m"] == 97
            assert set(server.kernels[kid].globals.keys()) == before_keys
        finally:
            reader.close()
            host.close()
            proc.wait(timeout=5)

    # Event serializer also sanitizes surrogates in arbitrary output/error events.
    with socket.socket() as conn:
        bridge = colab_worker._ColabKernelBridge(conn)
        frame = bridge._encode_event_frame({
            "event": "output",
            "run": "r-surr",
            "output": {"type": "stdout", "text": f"hello {chr(0xdcff)} café 🚀"},
        })
        assert frame is not None
        decoded = frame.decode("utf-8")
        assert re.search(r"\\u[dD][89a-fA-F][0-9a-fA-F]{2}", decoded) is None, decoded
        parsed = json.loads(decoded)
        assert "café 🚀" in parsed["output"]["text"] and chr(0xDCFF) not in parsed["output"]["text"]


def test_api_delete_runtime_empty_json_object_requires_get_and_poll_timeout(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import http.server
    import socketserver

    monkeypatch.setattr(colab_worker, "DELETE_POLL_TIMEOUT", 0.4)
    get_hits: dict[str, int] = {}

    class EmptyObjDeleteHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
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

        def do_DELETE(self) -> None:  # noqa: N802
            if self.path in ("/v1beta/runtimes/rt-2b-alive", "/v1beta/runtimes/rt-2b-gone"):
                self._send(200, b"{}")
            elif self.path == "/v1beta/runtimes/rt-0b":
                self._send(200, b"")
            elif self.path == "/v1beta/runtimes/rt-slow-poll":
                self._send(202, b"{}")
            else:
                self._send(404, b'{"error":"missing"}')

        def do_GET(self) -> None:  # noqa: N802
            get_hits[self.path] = get_hits.get(self.path, 0) + 1
            if self.path == "/v1beta/runtimes/rt-2b-alive":
                self._send(200, b'{"name":"runtimes/rt-2b-alive"}')
            elif self.path == "/v1beta/runtimes/rt-2b-gone":
                self._send(404, b'{"error":"gone"}')
            elif self.path == "/v1beta/runtimes/rt-slow-poll":
                time.sleep(1.1)
                self._send(404, b'{"error":"gone"}')
            else:
                self._send(404, b'{"error":"missing"}')

    class _Srv(socketserver.ThreadingMixIn, http.server.HTTPServer):
        daemon_threads = True

    srv = _Srv(("127.0.0.1", 0), EmptyObjDeleteHandler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        base = f"http://127.0.0.1:{srv.server_address[1]}"
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", base)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", "tok-2b")

        # 2-byte `{}` body while runtime stays alive on GET MUST fail after issuing GET!
        with pytest.raises(RuntimeError, match="did not confirm deletion"):
            colab_worker.api_delete_runtime({"runtime_name": "rt-2b-alive"})
        assert get_hits.get("/v1beta/runtimes/rt-2b-alive", 0) >= 1

        # 2-byte `{}` body once GET returns 404 confirms deletion via GET!
        assert colab_worker.api_delete_runtime({"runtime_name": "rt-2b-gone"}) == {"deleted": "runtimes/rt-2b-gone"}
        assert get_hits.get("/v1beta/runtimes/rt-2b-gone", 0) == 1

        # Truly empty 0-byte 200 body confirms without issuing GET.
        assert colab_worker.api_delete_runtime({"runtime_name": "rt-0b"}) == {"deleted": "runtimes/rt-0b"}
        assert get_hits.get("/v1beta/runtimes/rt-0b", 0) == 0

        # Slow GET during deletion poll aborts within DELETE_POLL_TIMEOUT instead of waiting 1.1s!
        t0 = time.monotonic()
        with pytest.raises(RuntimeError, match="did not confirm deletion"):
            colab_worker.api_delete_runtime({"runtime_name": "rt-slow-poll"})
        assert time.monotonic() - t0 < 0.9
    finally:
        srv.shutdown()
        srv.server_close()


def test_strict_chunked_framing_rejects_incomplete_zero_chunk_and_missing_trailer(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    import http.client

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
            if path.startswith("/v1beta/runtimes/rt-ch"):
                body = json.dumps({
                    "name": "runtimes/rt-ch",
                    "connectionInfo": {"url": f"http://127.0.0.1:{port}", "token": "ptok"},
                }).encode("utf-8")
                conn.sendall(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: "
                    + str(len(body)).encode() + b"\r\n\r\n" + body
                )
            elif path.startswith("/drive/v3/files/fidch?fields="):
                body = json.dumps({"id": "fidch", "name": "nb.ipynb"}).encode("utf-8")
                conn.sendall(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: "
                    + str(len(body)).encode() + b"\r\n\r\n" + body
                )
            elif path in ("/files/trunc-zero.bin", "/drive/v3/files/fidch?alt=media", "/trunc-zero"):
                conn.sendall(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0")
            elif path == "/files/no-trailer-crlf.bin":
                conn.sendall(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n")
            elif path == "/files/trunc-trailer.bin":
                conn.sendall(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\nX-Tr: 1")
            elif path == "/files/bad-chunk-crlf.bin":
                conn.sendall(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabcXX0\r\n\r\n")
            elif path == "/trunc-zero-json":
                conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0")
            elif path == "/valid-chunk-bin":
                conn.sendall(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3;ext=1\r\nabc\r\n0;last\r\nX-Ok: 1\r\n\r\n")
            elif path == "/valid-chunk-json":
                conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n")
            else:
                conn.sendall(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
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
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", base)
        monkeypatch.setenv("TURBOBOOK_DRIVE_API_BASE", base)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", "tok-ch")

        dest = tmp_path / "existing.bin"
        dest.write_bytes(b"keep-this-content")

        for with_deadline in (True, False):
            if with_deadline:
                monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 10.0) * 1000)))
            else:
                monkeypatch.delenv("TB_DEADLINE_EPOCH_MS", raising=False)

            # Direct _read_deadline_body raises IncompleteRead on `3\r\nabc\r\n0` + EOF and closes response.
            resp = colab_worker.urllib.request.urlopen(f"{base}/trunc-zero", timeout=5.0)
            with pytest.raises(http.client.IncompleteRead):
                colab_worker._read_deadline_body(resp, 5.0)
            assert resp.isclosed()

            # Binary runtime downloads reject `3\r\nabc\r\n0`, `0\r\n` + EOF, incomplete trailer, and bad CRLF; destination untouched!
            for remote in ("trunc-zero.bin", "no-trailer-crlf.bin", "trunc-trailer.bin", "bad-chunk-crlf.bin"):
                with pytest.raises(RuntimeError):
                    colab_worker.api_download_file({"runtime_name": "rt-ch", "remote_path": remote, "local_path": str(dest)})
                assert dest.read_bytes() == b"keep-this-content"

            # Drive download rejects `3\r\nabc\r\n0` + EOF; destination untouched!
            with pytest.raises(RuntimeError):
                colab_worker.api_drive_download({"file_id": "fidch", "local_path": str(dest)})
            assert dest.read_bytes() == b"keep-this-content"

            # JSON response `2\r\n{}\r\n0` + EOF MUST be rejected!
            with pytest.raises(colab_worker._HttpRequestError):
                colab_worker._http_json("GET", f"{base}/trunc-zero-json")

            # Valid strict chunked responses (with chunk extensions & trailers) still succeed!
            assert colab_worker._http_bytes("GET", f"{base}/valid-chunk-bin") == b"abc"
            assert colab_worker._http_json("GET", f"{base}/valid-chunk-json") == {}
    finally:
        stop_srv.set()
        srv.close()
        t_srv.join(timeout=2)


def test_backward_system_clock_jump_does_not_extend_deadline_or_permit_late_credential_save(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    clock = {"mono": 500.0, "wall": 1_700_000_000.0}
    monkeypatch.setattr(colab_worker.time, "monotonic", lambda: clock["mono"])
    monkeypatch.setattr(colab_worker.time, "time", lambda: clock["wall"])

    # 2.0s ahead of wall clock -> 1.0s remaining after the 1.0s reserve.
    dl_ms = str(int((clock["wall"] + 2.0) * 1000))
    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", dl_ms)

    save_fn = Mock()

    def slow_refresh_with_clock_rollback(*_args: Any, **_kwargs: Any) -> dict[str, Any]:
        # Elapsed monotonic time advances 1.5s (> 1.0s remaining) while wall clock jumps backward 2.0s!
        clock["mono"] += 1.5
        clock["wall"] -= 2.0
        return {"access_token": "late-tok", "expiry": clock["wall"] + 3600}

    monkeypatch.setattr(colab_worker, "_refresh_oauth_token", slow_refresh_with_clock_rollback)
    expired_cred = {"access_token": "old", "expiry": 1.0, "refresh_token": "rtok", "client_id": "cid"}

    with pytest.raises(TimeoutError, match="deadline"):
        colab_worker._extract_token_from_json(expired_cred, "turbobook-oauth", save_fn=save_fn)
    save_fn.assert_not_called()

    # Changing TB_DEADLINE_EPOCH_MS to a fresh value re-latches cleanly.
    monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((clock["wall"] + 5.0) * 1000)))
    assert 3.5 < colab_worker._remaining_timeout(30.0) <= 4.1
    monkeypatch.delenv("TB_DEADLINE_EPOCH_MS", raising=False)
    assert colab_worker._remaining_timeout(30.0) == 30.0


def test_expired_kernel_inspections_during_input_never_execute_after_input_arrives(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(colab_worker, "INSPECT_VARS_TIMEOUT", 0.25)
    monkeypatch.setattr(colab_worker, "COMPLETE_TIMEOUT", 0.25)
    monkeypatch.setattr(colab_worker, "SCHEMA_TIMEOUT", 0.25)
    monkeypatch.setattr(colab_worker, "MAX_PENDING_INSPECTIONS", 4)

    with closing(MockColabServer()) as server:
        rt = server.create_runtime_record({"variant": "VARIANT_CPU"})
        host, child_sock = socket.socketpair()
        host.settimeout(15)
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", server.base_url)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", server.expected_token)

        bridge = colab_worker._ColabKernelBridge(child_sock)
        serve_thread = threading.Thread(target=bridge.serve, daemon=True)
        serve_thread.start()
        reader = host.makefile("rb")
        try:
            def send(obj: dict[str, Any]) -> None:
                host.sendall((json.dumps(obj) + "\n").encode("utf-8"))

            def recv() -> dict[str, Any]:
                line = reader.readline()
                assert line
                return json.loads(line.decode("utf-8"))

            send({"command": "connect", "runtime_name": rt["name"]})
            ready = recv()
            assert ready["event"] == "ready"
            kid = ready["kernel_id"]

            send({
                "command": "execute",
                "run": "setup-repr",
                "source": (
                    "repr_hits = 0\n"
                    "class PreviewSpy:\n"
                    "    def __repr__(self):\n"
                    "        global repr_hits\n"
                    "        repr_hits += 1\n"
                    "        return f'spy-{repr_hits}'\n"
                    "spy = PreviewSpy()\n"
                ),
            })
            while recv()["event"] != "finished":
                pass

            ws_sent: list[dict[str, Any]] = []
            orig_send_text = bridge.ws.send_text  # type: ignore[union-attr]

            def track_ws(text: str) -> None:
                ws_sent.append(json.loads(text))
                orig_send_text(text)

            bridge.ws.send_text = track_ws  # type: ignore[union-attr,method-assign]

            # Start cell blocked on input().
            send({"command": "execute", "run": "wait-input", "source": "answer = input('name: ')"})
            while True:
                ev = recv()
                if ev.get("event") == "stdin_request" and ev.get("run") == "wait-input":
                    break

            # Queue 5 variable inspections + 1 completion + 1 schema inspection while cell blocks on input().
            for idx in range(5):
                send({"command": "inspect_vars", "request_id": f"v-{idx}"})
            send({"command": "complete", "request_id": "c-0", "code": "sp", "line": 0, "col": 2})
            send({"command": "introspect_schema", "request_id": "s-0", "connection": {"type": "sqlite", "path": ":memory:"}})

            # All 7 inspections must time out / be rejected cleanly BEFORE input arrives!
            got_ids: set[str] = set()
            while len(got_ids) < 7:
                ev = recv()
                rid = ev.get("request_id")
                if ev.get("event") == "variables" and rid in {f"v-{i}" for i in range(5)}:
                    assert ev["variables"] == []
                    got_ids.add(rid)
                elif ev.get("event") == "completions" and rid == "c-0":
                    assert ev["items"] == []
                    got_ids.add(rid)
                elif ev.get("event") == "schema" and rid == "s-0":
                    assert ev["tables"] == [] and ev.get("error")
                    got_ids.add(rid)

            # Deliver input after all inspections expired -> cell finishes with ZERO inspection executions!
            send({"command": "stdin_reply", "run": "wait-input", "text": "Alice"})
            while True:
                ev = recv()
                if ev.get("event") == "finished" and ev.get("run") == "wait-input":
                    assert ev["outcome"] == "succeeded"
                    break

            time.sleep(0.08)
            assert server.kernels[kid].globals["answer"] == "Alice"
            assert server.kernels[kid].globals["repr_hits"] == 0
            assert [m["header"]["msg_type"] for m in ws_sent] == ["execute_request", "input_reply"]

            # Pending inspection counter must have returned to 0 so a fresh inspection works immediately!
            send({"command": "inspect_vars", "request_id": "v-after"})
            ev = recv()
            assert ev["event"] == "variables" and ev["request_id"] == "v-after"
            by_name = {v["name"]: v for v in ev["variables"]}
            assert by_name["answer"]["preview"] == "'Alice'"
            assert server.kernels[kid].globals["repr_hits"] == 1
            reader.close()
        finally:
            host.close()
            serve_thread.join(timeout=5)
            child_sock.close()


def test_inspect_vars_and_remote_info_survive_shadowed_import_exec_globals_str() -> None:
    import builtins
    import contextlib
    import io

    # 1. Direct execution test with both dict and module __builtins__.
    for bval in (builtins.__dict__, builtins):
        ns: dict[str, Any] = {
            "__builtins__": bval,
            "__import__": "label",
            "exec": "x",
            "globals": "y",
            "str": "z",
            "a": 42,
        }
        before = set(ns.keys())
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            exec(colab_worker._REMOTE_VARS_CODE, ns)
        assert set(ns.keys()) == before
        marker = [ln for ln in buf.getvalue().splitlines() if ln.startswith("__TB_VARS__")]
        assert len(marker) == 1
        by_name = {v["name"]: v for v in json.loads(marker[0][11:])}
        assert by_name["a"]["preview"] == "42"
        assert by_name["exec"]["preview"] == "'x'"
        assert by_name["globals"]["preview"] == "'y'"
        assert by_name["str"]["preview"] == "'z'"

        info_buf = io.StringIO()
        with contextlib.redirect_stdout(info_buf):
            exec(colab_worker._REMOTE_INFO_CODE, ns)
        assert set(ns.keys()) == before
        info_lines = [ln for ln in info_buf.getvalue().splitlines() if ln.startswith("__TB_INFO__")]
        assert len(info_lines) == 1 and json.loads(info_lines[0][11:])["pid"] > 0

    # 2. Full MockColabServer + Colab worker round-trip with shadowed __import__, exec, globals, str.
    with closing(MockColabServer()) as server:
        rt = server.create_runtime_record({"variant": "VARIANT_CPU"})
        host, child = socket.socketpair()
        host.settimeout(15)
        proc = subprocess.Popen(
            [sys.executable, "-u", str(WORKER), str(child.fileno())],
            pass_fds=(child.fileno(),),
            env={**os.environ, **server.env_vars()},
        )
        child.close()
        reader = host.makefile("rb")
        try:
            def send(obj: dict[str, Any]) -> None:
                host.sendall((json.dumps(obj) + "\n").encode("utf-8"))

            def recv() -> dict[str, Any]:
                line = reader.readline()
                assert line
                return json.loads(line.decode("utf-8"))

            send({"command": "connect", "runtime_name": rt["name"]})
            ready = recv()
            assert ready["event"] == "ready"
            kid = ready["kernel_id"]

            send({
                "command": "execute",
                "run": "shadow-all",
                "source": '__import__ = "label"\nexec = "x"\nglobals = "y"\nstr = "z"\na = 42\n',
            })
            while recv()["event"] != "finished":
                pass

            before_keys = set(server.kernels[kid].globals.keys())
            send({"command": "inspect_vars", "request_id": "v-shadow"})
            ev = recv()
            assert ev["event"] == "variables" and ev["request_id"] == "v-shadow"
            by_name = {v["name"]: v for v in ev["variables"]}
            assert by_name["a"]["preview"] == "42"
            assert by_name["exec"]["preview"] == "'x'"
            assert by_name["globals"]["preview"] == "'y'"
            assert by_name["str"]["preview"] == "'z'"
            assert set(server.kernels[kid].globals.keys()) == before_keys
        finally:
            reader.close()
            host.close()
            proc.wait(timeout=5)


def test_api_delete_runtime_non_object_bodies_verify_via_get(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import http.server
    import socketserver

    monkeypatch.setattr(colab_worker, "DELETE_POLL_TIMEOUT", 0.25)
    get_hits: dict[str, int] = {}

    cases = {
        "rt-202-plain": (202, b"Accepted", "text/plain"),
        "rt-200-list": (200, b"[]", "application/json"),
        "rt-200-null": (200, b"null", "application/json"),
    }

    class NonObjDeleteHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return

        def _send(self, code: int, body: bytes, ctype: str = "application/json") -> None:
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            if body:
                self.wfile.write(body)

        def do_DELETE(self) -> None:  # noqa: N802
            name = self.path.removeprefix("/v1beta/runtimes/")
            for prefix, (code, body, ctype) in cases.items():
                if name in (f"{prefix}-gone", f"{prefix}-alive"):
                    self._send(code, body, ctype)
                    return
            self._send(404, b'{"error":"missing"}')

        def do_GET(self) -> None:  # noqa: N802
            get_hits[self.path] = get_hits.get(self.path, 0) + 1
            if self.path.endswith("-gone"):
                self._send(404, b'{"error":"gone"}')
            else:
                self._send(200, b'{"name":"active"}')

    class _Srv(socketserver.ThreadingMixIn, http.server.HTTPServer):
        daemon_threads = True

    srv = _Srv(("127.0.0.1", 0), NonObjDeleteHandler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        base = f"http://127.0.0.1:{srv.server_address[1]}"
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", base)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", "tok-nonobj")

        for prefix in cases:
            # GET 404 confirms deletion!
            assert colab_worker.api_delete_runtime({"runtime_name": f"{prefix}-gone"}) == {
                "deleted": f"runtimes/{prefix}-gone",
            }
            assert get_hits.get(f"/v1beta/runtimes/{prefix}-gone", 0) == 1

            # GET 200 rejects deletion!
            with pytest.raises(RuntimeError, match="did not confirm deletion"):
                colab_worker.api_delete_runtime({"runtime_name": f"{prefix}-alive"})
            assert get_hits.get(f"/v1beta/runtimes/{prefix}-alive", 0) >= 1
    finally:
        srv.shutdown()
        srv.server_close()


def test_chunked_transfer_encoding_trailing_ows_and_conflicting_framing(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    import http.client

    stop_srv = threading.Event()
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", 0))
    srv.listen(32)
    srv.settimeout(0.2)
    port = srv.getsockname()[1]

    raw_responses: dict[str, bytes] = {
        "/files/space-trunc.bin": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked \r\n\r\n3\r\nabc\r\n0",
        "/files/tab-trunc.bin": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\t\r\n\r\n3\r\nabc\r\n0",
        "/files/space-ok.bin": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked \r\n\r\n3\r\nabc\r\n0\r\n\r\n",
        "/files/tab-ok.bin": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\t\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
        "/files/dup-te.bin": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked, chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
        "/files/gzip-te.bin": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
        "/files/te-cl.bin": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 9\r\n\r\n3\r\nabc\r\n0",
        "/files/bad-te.bin": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked, identity\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
        "/drive/v3/files/fidspace?alt=media": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked \r\n\r\n3\r\nabc\r\n0",
        "/drive/v3/files/fidtab?alt=media": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\t\r\n\r\n3\r\nabc\r\n0",
        "/drive/v3/files/fidspaceok?alt=media": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked \r\n\r\n3\r\nabc\r\n0\r\n\r\n",
        "/drive/v3/files/fidtabok?alt=media": b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\t\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
        "/json-space-trunc": b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked \r\n\r\n2\r\n{}\r\n0",
        "/json-tab-trunc": b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\t\r\n\r\n2\r\n{}\r\n0",
        "/json-space-ok": b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked \r\n\r\n2\r\n{}\r\n0\r\n\r\n",
        "/json-tab-ok": b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\t\r\n\r\n2\r\n{}\r\n0\r\n\r\n",
    }

    def handle_conn(conn: socket.socket) -> None:
        try:
            conn.settimeout(2.0)
            req = conn.recv(4096)
            first = req.split(b"\r\n", 1)[0].decode("latin-1")
            path = first.split(" ")[1] if len(first.split(" ")) >= 2 else "/"
            if path.startswith("/v1beta/runtimes/rt-ows"):
                body = json.dumps({
                    "name": "runtimes/rt-ows",
                    "connectionInfo": {"url": f"http://127.0.0.1:{port}", "token": "ptok"},
                }).encode("utf-8")
                conn.sendall(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: "
                    + str(len(body)).encode() + b"\r\n\r\n" + body
                )
            elif path.startswith("/drive/v3/files/") and "?fields=" in path:
                fid = path.split("/drive/v3/files/", 1)[1].split("?", 1)[0]
                body = json.dumps({"id": fid, "name": "nb.ipynb"}).encode("utf-8")
                conn.sendall(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: "
                    + str(len(body)).encode() + b"\r\n\r\n" + body
                )
            elif path in raw_responses:
                conn.sendall(raw_responses[path])
            else:
                conn.sendall(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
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
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", base)
        monkeypatch.setenv("TURBOBOOK_DRIVE_API_BASE", base)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", "tok-ows")

        dest = tmp_path / "existing.bin"
        dest.write_bytes(b"preserve-me")

        for with_deadline in (True, False):
            if with_deadline:
                monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((time.time() + 10.0) * 1000)))
            else:
                monkeypatch.delenv("TB_DEADLINE_EPOCH_MS", raising=False)

            # Direct _read_deadline_body rejects trailing space and tab incomplete chunked framing.
            for p in ("/files/space-trunc.bin", "/files/tab-trunc.bin"):
                resp = colab_worker.urllib.request.urlopen(f"{base}{p}", timeout=5.0)
                with pytest.raises(http.client.IncompleteRead):
                    colab_worker._read_deadline_body(resp, 5.0)
                assert resp.isclosed()

            # Runtime binary downloads reject trailing OWS incomplete AND conflicting TE; dest untouched!
            for remote in ("space-trunc.bin", "tab-trunc.bin", "dup-te.bin", "gzip-te.bin", "te-cl.bin", "bad-te.bin"):
                with pytest.raises(RuntimeError):
                    colab_worker.api_download_file({"runtime_name": "rt-ows", "remote_path": remote, "local_path": str(dest)})
                assert dest.read_bytes() == b"preserve-me"

            # Drive downloads reject trailing space & tab incomplete chunked; dest untouched!
            for fid in ("fidspace", "fidtab"):
                with pytest.raises(RuntimeError):
                    colab_worker.api_drive_download({"file_id": fid, "local_path": str(dest)})
                assert dest.read_bytes() == b"preserve-me"

            # JSON responses reject trailing space & tab incomplete chunked framing!
            for p in ("/json-space-trunc", "/json-tab-trunc"):
                with pytest.raises(colab_worker._HttpRequestError):
                    colab_worker._http_json("GET", f"{base}{p}")

            # Complete valid responses with trailing space AND tab decode cleanly (3 bytes, NOT 13)!
            for remote in ("space-ok.bin", "tab-ok.bin"):
                ok_dest = tmp_path / f"ok-{with_deadline}-{remote}"
                res = colab_worker.api_download_file({"runtime_name": "rt-ows", "remote_path": remote, "local_path": str(ok_dest)})
                assert ok_dest.read_bytes() == b"abc" and res["bytes"] == 3
            for fid in ("fidspaceok", "fidtabok"):
                ok_dest = tmp_path / f"drive-{with_deadline}-{fid}.bin"
                res = colab_worker.api_drive_download({"file_id": fid, "local_path": str(ok_dest)})
                assert ok_dest.read_bytes() == b"abc" and res["bytes"] == 3
            for p in ("/json-space-ok", "/json-tab-ok"):
                assert colab_worker._http_json("GET", f"{base}{p}") == {}
    finally:
        stop_srv.set()
        srv.close()
        t_srv.join(timeout=2)


def test_schema_timeout_matches_session_and_timeout_ms_propagation(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    # Production SCHEMA_TIMEOUT must match Session's 10s SCHEMA_RPC_TIMEOUT (src/session.rs:46).
    assert colab_worker.SCHEMA_TIMEOUT == 10.0
    assert colab_worker.SCHEMA_TIMEOUT <= 10.0

    with closing(MockColabServer()) as server:
        rt = server.create_runtime_record({"variant": "VARIANT_CPU"})
        host, child_sock = socket.socketpair()
        host.settimeout(15)
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", server.base_url)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", server.expected_token)

        bridge = colab_worker._ColabKernelBridge(child_sock)
        serve_thread = threading.Thread(target=bridge.serve, daemon=True)
        serve_thread.start()
        reader = host.makefile("rb")
        try:
            def send(obj: dict[str, Any]) -> None:
                host.sendall((json.dumps(obj) + "\n").encode("utf-8"))

            def recv() -> dict[str, Any]:
                line = reader.readline()
                assert line
                return json.loads(line.decode("utf-8"))

            send({"command": "connect", "runtime_name": rt["name"]})
            ready = recv()
            assert ready["event"] == "ready"
            kid = ready["kernel_id"]

            ws_sent: list[dict[str, Any]] = []
            orig_send_text = bridge.ws.send_text  # type: ignore[union-attr]

            def track_ws(text: str) -> None:
                ws_sent.append(json.loads(text))
                orig_send_text(text)

            bridge.ws.send_text = track_ws  # type: ignore[union-attr,method-assign]

            # 1. Zero / negative timeout_ms rejected BEFORE transmitting any kernel message!
            send({"command": "introspect_schema", "request_id": "s-zero", "connection": {"type": "sqlite", "path": ":memory:"}, "timeout_ms": 0})
            send({"command": "inspect_vars", "request_id": "v-neg", "timeout_ms": -50})
            send({"command": "complete", "request_id": "c-zero", "code": "a", "line": 0, "col": 1, "timeout_ms": 0})
            got_imm: dict[str, dict[str, Any]] = {}
            while len(got_imm) < 3:
                ev = recv()
                if ev.get("request_id") in ("s-zero", "v-neg", "c-zero"):
                    got_imm[ev["request_id"]] = ev
            assert got_imm["s-zero"]["tables"] == [] and got_imm["s-zero"].get("error")
            assert got_imm["v-neg"]["variables"] == []
            assert got_imm["c-zero"]["items"] == []
            assert ws_sent == []

            # 2. Cell waiting on input() while 3 inspections (inside MAX_PENDING_INSPECTIONS=4!) use timeout_ms=200.
            send({"command": "execute", "run": "wait-in", "source": "val = input('x: ')"})
            while True:
                ev = recv()
                if ev.get("event") == "stdin_request" and ev.get("run") == "wait-in":
                    break

            t0 = time.monotonic()
            send({"command": "introspect_schema", "request_id": "s-prop", "connection": {"type": "sqlite", "path": ":memory:"}, "timeout_ms": 200})
            send({"command": "inspect_vars", "request_id": "v-prop", "timeout_ms": 200})
            send({"command": "complete", "request_id": "c-prop", "code": "v", "line": 0, "col": 1, "timeout_ms": 200})

            got: dict[str, dict[str, Any]] = {}
            while len(got) < 3:
                ev = recv()
                if ev.get("request_id") in ("s-prop", "v-prop", "c-prop"):
                    got[ev["request_id"]] = ev
            elapsed = time.monotonic() - t0
            assert elapsed < 1.5, f"timeout_ms=200 overran: {elapsed:.2f}s"
            assert got["s-prop"]["tables"] == [] and got["s-prop"].get("error")
            assert got["v-prop"]["variables"] == []
            assert got["c-prop"]["items"] == []

            # Release input() AFTER inspections expired -> ZERO schema execution and NO SQL conn cache created!
            send({"command": "stdin_reply", "run": "wait-in", "text": "ok"})
            while True:
                ev = recv()
                if ev.get("event") == "finished" and ev.get("run") == "wait-in":
                    assert ev["outcome"] == "succeeded"
                    break

            time.sleep(0.08)
            assert "__turbobook_sql_conns__" not in server.kernels[kid].globals
            assert [m["header"]["msg_type"] for m in ws_sent] == ["execute_request", "input_reply"]

            # 3. Caller timeout_ms larger than default is clamped to default SCHEMA_TIMEOUT.
            monkeypatch.setattr(colab_worker, "SCHEMA_TIMEOUT", 0.2)
            send({"command": "execute", "run": "wait-cap", "source": "val2 = input('y: ')"})
            while True:
                ev = recv()
                if ev.get("event") == "stdin_request" and ev.get("run") == "wait-cap":
                    break
            t1 = time.monotonic()
            send({"command": "introspect_schema", "request_id": "s-cap", "connection": {"type": "sqlite", "path": ":memory:"}, "timeout_ms": 60000})
            ev = recv()
            assert ev["event"] == "schema" and ev["request_id"] == "s-cap" and ev["tables"] == [] and ev.get("error")
            assert time.monotonic() - t1 < 1.0
            send({"command": "stdin_reply", "run": "wait-cap", "text": "done"})
            while recv().get("event") != "finished":
                pass
            reader.close()
        finally:
            host.close()
            serve_thread.join(timeout=5)
            child_sock.close()


def test_ws_send_lock_socket_write_and_interrupt_drain_respect_inspection_deadlines(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with closing(MockColabServer()) as server:
        rt = server.create_runtime_record({"variant": "VARIANT_CPU"})
        host, child_sock = socket.socketpair()
        host.settimeout(15)
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", server.base_url)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", server.expected_token)

        bridge = colab_worker._ColabKernelBridge(child_sock)
        serve_thread = threading.Thread(target=bridge.serve, daemon=True)
        serve_thread.start()
        reader = host.makefile("rb")
        try:
            def send(obj: dict[str, Any]) -> None:
                host.sendall((json.dumps(obj) + "\n").encode("utf-8"))

            def recv() -> dict[str, Any]:
                line = reader.readline()
                assert line
                return json.loads(line.decode("utf-8"))

            send({"command": "connect", "runtime_name": rt["name"]})
            ready = recv()
            assert ready["event"] == "ready"
            assert bridge.ws is not None

            # 1. Held WS _send_lock past deadline: complete & inspect_vars abort at deadline and NEVER transmit!
            monkeypatch.setattr(colab_worker, "COMPLETE_TIMEOUT", 0.2)
            sent_after_lock: list[dict[str, Any]] = []
            orig_send_frame = bridge.ws._send_frame

            def spy_send_frame(opcode: int, payload: bytes, deadline: float | None = None) -> None:
                orig_send_frame(opcode, payload, deadline=deadline)
                if opcode == 0x1:
                    sent_after_lock.append(json.loads(payload.decode("utf-8")))

            monkeypatch.setattr(bridge.ws, "_send_frame", spy_send_frame)

            lock_acquired = threading.Event()
            release_lock = threading.Event()

            def hold_ws_lock() -> None:
                assert bridge.ws is not None
                with bridge.ws._send_lock:
                    lock_acquired.set()
                    release_lock.wait(timeout=1.5)

            holder = threading.Thread(target=hold_ws_lock, daemon=True)
            holder.start()
            assert lock_acquired.wait(timeout=2.0)

            t0 = time.monotonic()
            send({"command": "complete", "request_id": "c-lock", "code": "x", "line": 0, "col": 1})
            send({"command": "inspect_vars", "request_id": "v-lock", "timeout_ms": 200})
            got_lock: dict[str, dict[str, Any]] = {}
            while len(got_lock) < 2:
                ev = recv()
                if ev.get("request_id") in ("c-lock", "v-lock"):
                    got_lock[ev["request_id"]] = ev
            elapsed_lock = time.monotonic() - t0
            assert elapsed_lock < 0.65, f"Held WS send lock overran deadline: {elapsed_lock:.2f}s"
            assert got_lock["c-lock"]["items"] == []
            assert got_lock["v-lock"]["variables"] == []

            release_lock.set()
            holder.join(timeout=2.0)
            time.sleep(0.08)
            assert sent_after_lock == [], f"Expired inspections transmitted after lock release: {sent_after_lock}"

            # 2. Interrupt completion check (`pass` taking 250ms) with only 40ms remaining:
            #    inspection aborts near 40ms, does NOT taint healthy kernel, and preserves _drain_interrupt=True!
            pass_calls = 0
            orig_send_jupyter = bridge._send_jupyter

            def delayed_pass_send(channel: str, msg_type: str, content: dict[str, Any], **kwargs: Any) -> str:
                nonlocal pass_calls
                if msg_type == "execute_request" and content.get("code") == "pass":
                    pass_calls += 1
                    mid = kwargs.get("msg_id") or uuid.uuid4().hex
                    def _late_reply() -> None:
                        time.sleep(0.25)
                        bridge._dispatch_jupyter_msg({"header": {"msg_type": "execute_reply"}, "parent_header": {"msg_id": mid}, "content": {"status": "ok"}})
                        bridge._dispatch_jupyter_msg({"header": {"msg_type": "status"}, "parent_header": {"msg_id": mid}, "content": {"execution_state": "idle"}})
                    threading.Thread(target=_late_reply, daemon=True).start()
                    return mid
                return orig_send_jupyter(channel, msg_type, content, **kwargs)

            monkeypatch.setattr(bridge, "_send_jupyter", delayed_pass_send)
            with bridge._lock:
                bridge._drain_interrupt = True
                bridge._interrupt_unconfirmed = False

            t1 = time.monotonic()
            send({"command": "inspect_vars", "request_id": "v-40ms", "timeout_ms": 40})
            ev = recv()
            elapsed_drain = time.monotonic() - t1
            assert ev["event"] == "variables" and ev["request_id"] == "v-40ms" and ev["variables"] == []
            assert elapsed_drain < 0.18, f"40ms inspection waited for 250ms pass probe: {elapsed_drain:.3f}s"
            assert bridge._interrupt_unconfirmed is False, "Healthy kernel was wrongly marked tainted!"
            assert bridge._drain_interrupt is True, "Pending interrupt drain state was wrongly cleared!"

            # Subsequent normal execution runs the full 250ms `pass` probe, clears _drain_interrupt, and succeeds!
            send({"command": "execute", "run": "post-drain", "source": "print('DRAIN_OK')"})
            outs: list[str] = []
            while True:
                ev = recv()
                if ev.get("event") == "output" and ev.get("run") == "post-drain":
                    outs.append(ev["output"].get("text") or "")
                elif ev.get("event") == "finished" and ev.get("run") == "post-drain":
                    assert ev["outcome"] == "succeeded", (ev, outs)
                    break
            assert any("DRAIN_OK" in t for t in outs), outs
            assert bridge._drain_interrupt is False and bridge._interrupt_unconfirmed is False
            assert pass_calls >= 2
            reader.close()
        finally:
            host.close()
            serve_thread.join(timeout=5)
            child_sock.close()

    # 3. Real socket write past deadline on _WebSocketClient aborts without breaking concurrent recv!
    a, b = socket.socketpair()
    try:
        ws = object.__new__(colab_worker._WebSocketClient)
        ws._sock, ws._send_lock, ws._closed, ws._leftover = a, threading.Lock(), False, b""
        # Fill send buffer so writes block.
        a.setblocking(False)
        try:
            while True:
                a.send(b"X" * 65536)
        except BlockingIOError:
            pass
        a.setblocking(True)

        recv_got: list[bytes] = []
        recv_err: list[Exception] = []

        def _reader() -> None:
            try:
                recv_got.append(a.recv(4))
            except Exception as err:
                recv_err.append(err)

        rt_thr = threading.Thread(target=_reader, daemon=True)
        rt_thr.start()
        time.sleep(0.03)

        t2 = time.monotonic()
        with pytest.raises(TimeoutError):
            ws.send_text("blocked-frame", deadline=time.monotonic() + 0.12)
        assert time.monotonic() - t2 < 0.5
        assert ws._closed is False, "Zero-byte blocked write should leave WS intact"
        b.sendall(b"PING")
        rt_thr.join(timeout=2.0)
        assert recv_err == [] and recv_got == [b"PING"]
    finally:
        a.close()
        b.close()


def test_delayed_keychain_failure_blocks_late_deletion_and_file_fallback(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    monkeypatch.setenv("TURBOBOOK_CONFIG_DIR", str(tmp_path))
    token_file = tmp_path / "google-oauth-token.json"

    for clock_rollback in (False, True):
        token_file.unlink(missing_ok=True)
        clock = {"mono": 500.0, "wall": 1_700_000_000.0}
        monkeypatch.setattr(colab_worker.time, "monotonic", lambda c=clock: c["mono"])
        monkeypatch.setattr(colab_worker.time, "time", lambda c=clock: c["wall"])
        # Effective monotonic deadline = 500.0 + (2.0 - 1.0) = 501.0.
        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((clock["wall"] + 2.0) * 1000)))

        del_mock = Mock(return_value=True)
        monkeypatch.setattr(colab_worker, "_delete_keyring_secret", del_mock)

        # Case A: Keychain write fails after 1.5s (mono=501.5 > 501.0) -> must raise TimeoutError,
        # NOT swallow under `except OSError:`, ZERO deletion, ZERO fallback file write!
        def slow_write_fail(*_a: Any, c: dict[str, float] = clock, rb: bool = clock_rollback) -> bool:
            c["mono"] += 1.5
            if rb:
                c["wall"] -= 2.0
            return False

        monkeypatch.setattr(colab_worker, "_write_keyring_secret", slow_write_fail)
        monkeypatch.setattr(
            colab_worker,
            "_refresh_oauth_token",
            lambda *_a, c=clock: {"access_token": "fresh", "expiry": c["wall"] + 3600},
        )
        expired_cred = {"access_token": "old", "expiry": 1.0, "refresh_token": "rtok", "client_id": "cid"}

        with pytest.raises(TimeoutError, match="deadline"):
            colab_worker._extract_token_from_json(
                expired_cred, "turbobook-oauth", save_fn=colab_worker._save_custom_oauth_token,
            )
        del_mock.assert_not_called()
        assert not token_file.exists()

        # Case B: Keychain write fails quickly (+0.2s), then Keychain delete takes +1.3s (mono=501.5 > 501.0) ->
        # must raise TimeoutError and NEVER write fallback file!
        clock["mono"], clock["wall"] = 500.0, 1_700_000_000.0
        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((clock["wall"] + 2.0) * 1000) + 1))

        def fast_write_fail(*_a: Any, c: dict[str, float] = clock) -> bool:
            c["mono"] += 0.2
            return False

        def slow_delete_ok(*_a: Any, c: dict[str, float] = clock, rb: bool = clock_rollback) -> bool:
            c["mono"] += 1.3
            if rb:
                c["wall"] -= 2.0
            return True

        monkeypatch.setattr(colab_worker, "_write_keyring_secret", fast_write_fail)
        monkeypatch.setattr(colab_worker, "_delete_keyring_secret", slow_delete_ok)
        with pytest.raises(TimeoutError, match="deadline"):
            colab_worker._save_custom_oauth_token({"access_token": "late"})
        assert not token_file.exists()

        # Case C: Keychain write succeeds late (+1.5s, mono=501.5 > 501.0) -> must raise TimeoutError
        # and NOT delete existing fallback file!
        token_file.write_text('{"access_token":"existing"}', encoding="utf-8")
        clock["mono"], clock["wall"] = 500.0, 1_700_000_000.0
        monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((clock["wall"] + 2.0) * 1000) + 2))

        def slow_write_ok(*_a: Any, c: dict[str, float] = clock, rb: bool = clock_rollback) -> bool:
            c["mono"] += 1.5
            if rb:
                c["wall"] -= 2.0
            return True

        monkeypatch.setattr(colab_worker, "_write_keyring_secret", slow_write_ok)
        with pytest.raises(TimeoutError, match="deadline"):
            colab_worker._save_custom_oauth_token({"access_token": "late-ok"})
        assert token_file.read_text(encoding="utf-8") == '{"access_token":"existing"}'


def test_api_delete_runtime_whitespace_only_body_verifies_via_get(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import http.server
    import socketserver

    monkeypatch.setattr(colab_worker, "DELETE_POLL_TIMEOUT", 0.25)
    get_hits: dict[str, int] = {}

    class WhitespaceDeleteHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return

        def _send(self, code: int, body: bytes, ctype: str = "text/plain") -> None:
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            if body:
                self.wfile.write(body)

        def do_DELETE(self) -> None:  # noqa: N802
            if self.path in ("/v1beta/runtimes/rt-ws-alive", "/v1beta/runtimes/rt-ws-gone"):
                self._send(200, b" \r\n")
            elif self.path == "/v1beta/runtimes/rt-ws-err":
                self._send(200, b'{"error":{}}', "application/json")
            elif self.path == "/v1beta/runtimes/rt-ws-empty":
                self._send(200, b"")
            else:
                self._send(404, b"missing")

        def do_GET(self) -> None:  # noqa: N802
            get_hits[self.path] = get_hits.get(self.path, 0) + 1
            if self.path == "/v1beta/runtimes/rt-ws-gone":
                self._send(404, b'{"error":"gone"}', "application/json")
            else:
                self._send(200, b'{"name":"active"}', "application/json")

    class _Srv(socketserver.ThreadingMixIn, http.server.HTTPServer):
        daemon_threads = True

    srv = _Srv(("127.0.0.1", 0), WhitespaceDeleteHandler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        base = f"http://127.0.0.1:{srv.server_address[1]}"
        monkeypatch.setenv("TURBOBOOK_COLAB_API_BASE", base)
        monkeypatch.setenv("TURBOBOOK_COLAB_TOKEN", "tok-ws")

        # HTTP 200 with b" \r\n" + GET 200 MUST fail after issuing GET!
        with pytest.raises(RuntimeError, match="did not confirm deletion"):
            colab_worker.api_delete_runtime({"runtime_name": "rt-ws-alive"})
        assert get_hits.get("/v1beta/runtimes/rt-ws-alive", 0) >= 1

        # HTTP 200 with b" \r\n" + GET 404 MUST confirm deletion via GET!
        assert colab_worker.api_delete_runtime({"runtime_name": "rt-ws-gone"}) == {"deleted": "runtimes/rt-ws-gone"}
        assert get_hits.get("/v1beta/runtimes/rt-ws-gone", 0) == 1

        # Non-null "error" dict still rejects immediately without GET!
        with pytest.raises(RuntimeError, match="deletion failed"):
            colab_worker.api_delete_runtime({"runtime_name": "rt-ws-err"})
        assert get_hits.get("/v1beta/runtimes/rt-ws-err", 0) == 0

        # Truly empty 0-byte 200 confirms without GET!
        assert colab_worker.api_delete_runtime({"runtime_name": "rt-ws-empty"}) == {"deleted": "runtimes/rt-ws-empty"}
        assert get_hits.get("/v1beta/runtimes/rt-ws-empty", 0) == 0
    finally:
        srv.shutdown()
        srv.server_close()


def test_ws_tls_large_write_aborts_at_deadline_and_preserves_unwritten_reader(
    tmp_path: Path,
) -> None:
    import select
    import ssl
    import subprocess

    cert = tmp_path / "cert.pem"
    key = tmp_path / "key.pem"
    subprocess.run(
        [
            "openssl", "req", "-x509", "-newkey", "rsa:2048",
            "-keyout", str(key), "-out", str(cert), "-days", "1", "-nodes",
            "-subj", "/CN=127.0.0.1",
        ],
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    srv_ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    srv_ctx.load_cert_chain(str(cert), str(key))
    cli_ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    cli_ctx.load_verify_locations(str(cert))
    cli_ctx.check_hostname = False

    def make_tls_pair(bufsize: int = 16384) -> tuple[ssl.SSLSocket, ssl.SSLSocket]:
        ls = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        ls.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        ls.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, bufsize)
        ls.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, bufsize)
        ls.bind(("127.0.0.1", 0))
        ls.listen(1)
        port = ls.getsockname()[1]
        accepted: list[ssl.SSLSocket] = []

        def _accept() -> None:
            c, _ = ls.accept()
            c.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, bufsize)
            c.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, bufsize)
            accepted.append(srv_ctx.wrap_socket(c, server_side=True))

        t = threading.Thread(target=_accept, daemon=True)
        t.start()
        raw = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        raw.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, bufsize)
        raw.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, bufsize)
        raw.connect(("127.0.0.1", port))
        cli = cli_ctx.wrap_socket(raw, server_hostname="127.0.0.1")
        t.join(timeout=5.0)
        ls.close()
        assert len(accepted) == 1
        return cli, accepted[0]

    # 1. Full _ColabKernelBridge._handle_complete with 384 KiB source over loopback TLS,
    #    16 KiB socket buffers, slow reader (16 KiB / 35ms) under a 180ms deadline:
    #    MUST abort near 180ms (not ~779ms) and close the partially-written TLS socket!
    cli, srv = make_tls_pair(16384)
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
        # Run concurrent _ws_reader_loop on the same TLS socket!
        reader_thr = threading.Thread(target=bridge._ws_reader_loop, daemon=True)
        reader_thr.start()
        time.sleep(0.02)

        buf_total = cli.getsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF) + srv.getsockopt(
            socket.SOL_SOCKET, socket.SO_RCVBUF
        )
        big_source = "x" * max(2 * 1024 * 1024, buf_total * 4)
        t0 = time.monotonic()
        bridge._handle_complete("c-tls-384k", big_source, 0, len(big_source), deadline=t0 + 0.18)
        elapsed = time.monotonic() - t0
        comp_ev = None
        for _ in range(4):
            ev = bridge.events.get(timeout=2.0)
            if ev.get("event") == "completions":
                comp_ev = ev
                break
        assert comp_ev == {"event": "completions", "request_id": "c-tls-384k", "items": []}
        assert elapsed < 0.35, f"TLS 384 KiB completion write overran 180ms deadline: {elapsed:.3f}s"
        assert ws._closed is True, "Partially written TLS WS frame must close socket on timeout"
        assert srv_read_bytes < len(big_source), f"Expected partial abort, server read {srv_read_bytes} B"
        bridge.stop_event.set()
        reader_thr.join(timeout=2.0)
    finally:
        stop_slow.set()
        cli.close()
        srv.close()
        slow_thr.join(timeout=2.0)
        host.close()
        child.close()

    # 2. Zero-byte blocked TLS write (buffer already full before send) leaves TLS socket &
    #    concurrent reader completely intact and raises TimeoutError at deadline!
    cli2, srv2 = make_tls_pair(16384)
    try:
        # Fill both client SO_SNDBUF and server SO_RCVBUF completely using small complete TLS
        # records until select stays non-writable past TCP delayed ACK (zero pending partial write).
        cli2.settimeout(0.0)
        while select.select([], [cli2], [], 0.25)[1]:
            try:
                cli2.send(b"Z" * 1024)
            except (ssl.SSLWantWriteError, BlockingIOError):
                break
        cli2.settimeout(None)
        assert not select.select([], [cli2], [], 0.05)[1], "Send buffer must be full before test"

        ws2 = object.__new__(colab_worker._WebSocketClient)
        ws2._sock, ws2._send_lock, ws2._closed, ws2._leftover = cli2, threading.Lock(), False, b""

        recv_got: list[str | None] = []
        recv_err: list[Exception] = []

        def _ws_reader() -> None:
            try:
                recv_got.append(ws2.recv_text())
            except Exception as err:
                recv_err.append(err)

        rthr = threading.Thread(target=_ws_reader, daemon=True)
        rthr.start()
        time.sleep(0.02)

        t1 = time.monotonic()
        with pytest.raises(TimeoutError):
            ws2.send_text("blocked-tls-zero", deadline=t1 + 0.12)
        assert time.monotonic() - t1 < 0.35
        assert ws2._closed is False, "Zero-byte blocked TLS write must leave WS connection intact"
        assert cli2.gettimeout() is None, "Original blocking timeout must remain intact"

        # Send a valid unmasked server text frame ("PONG") -> concurrent reader receives it cleanly!
        srv2.sendall(b"\x81\x04PONG")
        rthr.join(timeout=2.0)
        assert recv_err == [] and recv_got == ["PONG"]
    finally:
        cli2.close()
        srv2.close()


def test_ws_plain_tcp_large_write_aborts_at_deadline_and_preserves_unwritten_reader() -> None:
    import select

    def make_tcp_pair(bufsize: int = 16384) -> tuple[socket.socket, socket.socket]:
        ls = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        ls.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        ls.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, bufsize)
        ls.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, bufsize)
        ls.bind(("127.0.0.1", 0))
        ls.listen(1)
        port = ls.getsockname()[1]
        accepted: list[socket.socket] = []

        def _accept() -> None:
            c, _ = ls.accept()
            c.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, bufsize)
            c.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, bufsize)
            accepted.append(c)

        t = threading.Thread(target=_accept, daemon=True)
        t.start()
        cli = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        cli.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, bufsize)
        cli.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, bufsize)
        cli.connect(("127.0.0.1", port))
        t.join(timeout=5.0)
        ls.close()
        assert len(accepted) == 1
        return cli, accepted[0]

    # 1. Full _ColabKernelBridge._handle_complete with 384 KiB source over loopback plain TCP
    #    (ws://), 16 KiB socket buffers, slow reader (16 KiB / 35ms) under a 180ms deadline:
    #    MUST abort near 180ms (not ~664ms when macOS ignores MSG_DONTWAIT) and close socket!
    cli, srv = make_tcp_pair(16384)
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

        buf_total = cli.getsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF) + srv.getsockopt(
            socket.SOL_SOCKET, socket.SO_RCVBUF
        )
        big_source = "x" * max(2 * 1024 * 1024, buf_total * 4)
        t0 = time.monotonic()
        bridge._handle_complete("c-tcp-384k", big_source, 0, len(big_source), deadline=t0 + 0.18)
        elapsed = time.monotonic() - t0
        comp_ev = None
        for _ in range(4):
            ev = bridge.events.get(timeout=2.0)
            if ev.get("event") == "completions":
                comp_ev = ev
                break
        assert comp_ev == {"event": "completions", "request_id": "c-tcp-384k", "items": []}
        assert elapsed < 0.35, f"Plain TCP 384 KiB completion write overran 180ms deadline: {elapsed:.3f}s"
        assert ws._closed is True, "Partially written plain TCP WS frame must close socket on timeout"
        assert srv_read_bytes < len(big_source), f"Expected partial abort, server read {srv_read_bytes} B"
        bridge.stop_event.set()
        reader_thr.join(timeout=2.0)
    finally:
        stop_slow.set()
        cli.close()
        srv.close()
        slow_thr.join(timeout=2.0)
        host.close()
        child.close()

    # 2. Zero-byte blocked plain TCP write (buffer already full before send) leaves plain TCP
    #    socket & concurrent reader completely intact and raises TimeoutError at deadline!
    cli2, srv2 = make_tcp_pair(16384)
    try:
        cli2.settimeout(0.0)
        while select.select([], [cli2], [], 0.25)[1]:
            try:
                cli2.send(b"Z" * 1024)
            except BlockingIOError:
                break
        cli2.settimeout(None)
        assert not select.select([], [cli2], [], 0.05)[1], "Send buffer must be full before test"

        ws2 = object.__new__(colab_worker._WebSocketClient)
        ws2._sock, ws2._send_lock, ws2._closed, ws2._leftover = cli2, threading.Lock(), False, b""

        recv_got: list[str | None] = []
        recv_err: list[Exception] = []

        def _ws_reader() -> None:
            try:
                recv_got.append(ws2.recv_text())
            except Exception as err:
                recv_err.append(err)

        rthr = threading.Thread(target=_ws_reader, daemon=True)
        rthr.start()
        time.sleep(0.02)

        t1 = time.monotonic()
        with pytest.raises(TimeoutError):
            ws2.send_text("blocked-tcp-zero", deadline=t1 + 0.12)
        assert time.monotonic() - t1 < 0.35
        assert ws2._closed is False, "Zero-byte blocked plain TCP write must leave WS connection intact"
        assert cli2.gettimeout() is None, "Original blocking timeout must remain intact"

        srv2.sendall(b"\x81\x04PONG")
        rthr.join(timeout=2.0)
        assert recv_err == [] and recv_got == ["PONG"]
    finally:
        cli2.close()
        srv2.close()


def test_slow_macos_keychain_lookup_blocks_late_modify_delete_and_cli_file_fallback(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    import ctypes as ct
    from types import SimpleNamespace

    monkeypatch.setattr(colab_worker.sys, "platform", "darwin")
    monkeypatch.setattr(colab_worker, "google_colab", None)
    fallback_file = tmp_path / "cli-token.json"
    fallback_file.write_text(
        json.dumps({"access_token": "fallback-tok", "expiry": time.time() + 3600}),
        encoding="utf-8",
    )
    monkeypatch.setenv("TURBOBOOK_COLAB_CLI_TOKEN_FILE", str(fallback_file))

    for clock_rollback in (False, True):
        clock = {"mono": 500.0, "wall": 1_700_000_000.0}
        monkeypatch.setattr(colab_worker.time, "monotonic", lambda c=clock: c["mono"])
        monkeypatch.setattr(colab_worker.time, "time", lambda c=clock: c["wall"])

        def _arm_deadline(salt: int) -> None:
            clock["mono"], clock["wall"] = 500.0, 1_700_000_000.0
            # Effective monotonic deadline = 500.0 + (2.0 - 1.0) = 501.0.
            monkeypatch.setenv("TB_DEADLINE_EPOCH_MS", str(int((clock["wall"] + 2.0) * 1000) + salt))

        def _advance_past_dl(rb: bool = clock_rollback) -> None:
            clock["mono"] += 1.5
            if rb:
                clock["wall"] -= 2.0

        # Case 1: _write_keyring_secret hits duplicate (-25299), slow SecKeychainFindGenericPassword
        #         returns at mono=501.5 (> 501.0) with valid item_ref -> ZERO modify call, CFRelease RUNS!
        _arm_deadline(1)
        released: list[int] = []
        modify_mock = Mock(return_value=0)
        delete_mock = Mock(return_value=0)

        def slow_find_item(_kc: Any, _sl: int, _s: bytes, _al: int, _a: bytes, _pl: Any, _pd: Any, item_out: Any) -> int:
            _advance_past_dl()
            if item_out is not None:
                ct.cast(item_out, ct.POINTER(ct.c_void_p)).contents.value = 0x1234
            return 0

        fake_sec = SimpleNamespace(
            SecKeychainAddGenericPassword=Mock(return_value=-25299),
            SecKeychainFindGenericPassword=slow_find_item,
            SecKeychainItemModifyAttributesAndData=modify_mock,
            SecKeychainItemDelete=delete_mock,
            SecKeychainItemFreeContent=Mock(return_value=0),
        )
        fake_cf = SimpleNamespace(CFRelease=lambda ref: released.append(int(ref.value)))
        monkeypatch.setattr(colab_worker, "_macos_keychain", lambda: (fake_sec, fake_cf))

        with pytest.raises(TimeoutError, match="deadline"):
            colab_worker._write_keyring_secret("turbobook-google-oauth", "oauth_token", "secret-val")
        modify_mock.assert_not_called()
        assert released == [0x1234], f"CFRelease must run on late lookup abort: {released}"

        # Case 2: _delete_keyring_secret slow SecKeychainFindGenericPassword returns at mono=501.5 ->
        #         ZERO SecKeychainItemDelete call, CFRelease RUNS!
        _arm_deadline(2)
        released.clear()
        with pytest.raises(TimeoutError, match="deadline"):
            colab_worker._delete_keyring_secret("turbobook-google-oauth", "oauth_token")
        delete_mock.assert_not_called()
        assert released == [0x1234], f"CFRelease must run on late delete lookup abort: {released}"

        # Case 3: Failed CLI Keychain lookup returns not-found (-25300) at mono=501.5 ->
        #         _resolve_colab_cli_token raises TimeoutError with ZERO fallback file reads!
        _arm_deadline(3)
        read_spy = Mock(side_effect=AssertionError("Fallback CLI token file must not be read after deadline"))
        monkeypatch.setattr(colab_worker, "_read_oauth_file", read_spy)

        def slow_find_missing(*_args: Any) -> int:
            _advance_past_dl()
            return -25300

        fake_sec.SecKeychainFindGenericPassword = slow_find_missing
        with pytest.raises(TimeoutError, match="deadline"):
            colab_worker._resolve_colab_cli_token()
        read_spy.assert_not_called()


def test_ws_send_frame_deterministic_clock_select_budgets_and_zero_late_sends(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import ssl as _ssl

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
            action = self._send_script.pop(0)
            return action(data)

        def shutdown(self, how: int) -> None:
            self.shutdowns.append(how)

        def close(self) -> None:
            pass

    clock = {"t": 1000.0}
    monkeypatch.setattr(colab_worker, "_now", lambda: clock["t"])

    def make_ws(sock: _FakeSocket) -> Any:
        ws = object.__new__(colab_worker._WebSocketClient)
        ws._sock, ws._send_lock, ws._closed, ws._leftover = sock, threading.Lock(), False, b""
        return ws

    def make_sock() -> _FakeSocket:
        sk = socket.socket.__new__(_FakeSocket)
        _FakeSocket.__init__(sk)
        return sk

    # 1. Multi-iteration partial send: exact remaining select wait budgets on every iteration
    #    and ZERO send() call once monotonic clock reaches deadline during select (even if
    #    select still reports the socket writable!).
    sk1 = make_sock()
    ws1 = make_ws(sk1)
    select_calls1: list[tuple[list[Any], list[Any], float]] = []
    select_steps1 = [
        (1000.050, True),  # 1000.000 -> 1000.050 (rem passed: 0.180)
        (1000.130, True),  # 1000.070 -> 1000.130 (rem passed: 0.110)
        (1000.180, True),  # 1000.150 -> 1000.180 == exact deadline (rem passed: 0.030), writable!
    ]

    def fake_select1(rlist: list[Any], wlist: list[Any], xlist: list[Any], timeout: float) -> tuple[list[Any], list[Any], list[Any]]:
        del xlist
        select_calls1.append((list(rlist), list(wlist), timeout))
        next_t, ready = select_steps1.pop(0)
        clock["t"] = next_t
        return (list(rlist) if ready else [], list(wlist) if ready else [], [])

    def send_chunk(next_t: float, nbytes: int) -> Any:
        def _do(_data: Any) -> int:
            clock["t"] = next_t
            return nbytes
        return _do

    sk1._send_script = [
        send_chunk(1000.070, 4096),  # 1000.050 -> 1000.070
        send_chunk(1000.150, 4096),  # 1000.130 -> 1000.150
        lambda _d: (_ for _ in ()).throw(AssertionError("send() MUST NOT run once clock >= deadline")),
    ]
    monkeypatch.setattr(colab_worker.select, "select", fake_select1)

    with pytest.raises(TimeoutError, match="WebSocket send timed out"):
        ws1._send_frame(0x1, b"x" * 20_000, deadline=1000.180)

    assert len(select_calls1) == 3
    assert [c[0] for c in select_calls1] == [[], [], []]
    assert [c[1] for c in select_calls1] == [[sk1], [sk1], [sk1]]
    assert [c[2] for c in select_calls1] == [
        pytest.approx(0.180),
        pytest.approx(0.110),
        pytest.approx(0.030),
    ]
    assert len(sk1.send_calls) == 2
    assert all(sz <= 8192 and to == 0.0 and ts < 1000.180 for sz, to, ts in sk1.send_calls)
    assert sk1.gettimeout() is None
    assert ws1._closed is True and sk1.shutdowns == [socket.SHUT_RDWR]

    # 2. Clock already at or past deadline on entry: 0 select calls, 0 send() calls, intact WS.
    for start_t in (2000.0, 2000.05):
        clock["t"] = start_t
        sk2 = make_sock()
        ws2 = make_ws(sk2)
        called_select = False

        def fail_select(*_a: Any) -> Any:
            nonlocal called_select
            called_select = True
            raise AssertionError("select() must not run when already expired")

        monkeypatch.setattr(colab_worker.select, "select", fail_select)
        with pytest.raises(TimeoutError):
            ws2._send_frame(0x1, b"hi", deadline=2000.0)
        assert not called_select and sk2.send_calls == [] and ws2._closed is False

    # 3. Clock reaches deadline during first select (even when writable): 0 send() calls, intact WS.
    clock["t"] = 3000.0
    sk3 = make_sock()
    ws3 = make_ws(sk3)
    seen3: list[float] = []

    def fake_select3(rlist: list[Any], wlist: list[Any], xlist: list[Any], timeout: float) -> tuple[list[Any], list[Any], list[Any]]:
        del rlist, xlist
        seen3.append(timeout)
        clock["t"] = 3000.050  # exactly deadline
        return ([], list(wlist), [])

    monkeypatch.setattr(colab_worker.select, "select", fake_select3)
    with pytest.raises(TimeoutError):
        ws3._send_frame(0x1, b"zero-send", deadline=3000.050)
    assert seen3 == [pytest.approx(0.050)]
    assert sk3.send_calls == [] and ws3._closed is False and sk3.shutdowns == []

    # 4. select times out returning empty ready lists: 0 send() calls, intact WS.
    clock["t"] = 3500.0
    sk4 = make_sock()
    ws4 = make_ws(sk4)
    seen4: list[float] = []

    def fake_select4(rlist: list[Any], wlist: list[Any], xlist: list[Any], timeout: float) -> tuple[list[Any], list[Any], list[Any]]:
        del rlist, wlist, xlist
        seen4.append(timeout)
        return ([], [], [])

    monkeypatch.setattr(colab_worker.select, "select", fake_select4)
    with pytest.raises(TimeoutError):
        ws4._send_frame(0x1, b"empty-select", deadline=3500.075)
    assert seen4 == [pytest.approx(0.075)]
    assert sk4.send_calls == [] and ws4._closed is False

    # 5. SSLWantReadError switches select from write-list to read-list with exact remaining budget;
    #    clock exceeds deadline during read-list select -> ZERO post-deadline send() calls & dirty close.
    clock["t"] = 4000.0
    sk5 = make_sock()
    ws5 = make_ws(sk5)
    select_calls5: list[tuple[list[Any], list[Any], float]] = []

    def fake_select5(rlist: list[Any], wlist: list[Any], xlist: list[Any], timeout: float) -> tuple[list[Any], list[Any], list[Any]]:
        del xlist
        select_calls5.append((list(rlist), list(wlist), timeout))
        if len(select_calls5) == 1:
            clock["t"] += 0.020  # 4000.000 -> 4000.020
            return ([], list(wlist), [])
        clock["t"] += 0.065  # 4000.040 -> 4000.105 (> 4000.100 deadline)
        return (list(rlist), [], [])

    def raise_want_read(_data: Any) -> int:
        clock["t"] += 0.020  # 4000.020 -> 4000.040
        raise _ssl.SSLWantReadError("want read")

    sk5._send_script = [
        raise_want_read,
        lambda _d: (_ for _ in ()).throw(AssertionError("send() MUST NOT run after deadline")),
    ]
    monkeypatch.setattr(colab_worker.select, "select", fake_select5)

    with pytest.raises(TimeoutError):
        ws5._send_frame(0x1, b"tls-reneg", deadline=4000.100)

    assert len(select_calls5) == 2
    assert select_calls5[0] == ([], [sk5], pytest.approx(0.100))
    assert select_calls5[1] == ([sk5], [], pytest.approx(0.060))
    assert len(sk5.send_calls) == 1 and sk5.send_calls[0][2] < 4000.100
    assert sk5.gettimeout() is None
    assert ws5._closed is True and sk5.shutdowns == [socket.SHUT_RDWR]

    # 6. Clock reaches exact deadline inside settimeout(0.0) (after select returns writable):
    #    ZERO bytes sent, TimeoutError raised cleanly, original timeout restored, WS intact!
    for prev_timeout in (None, 5.0):
        clock["t"] = 5000.0
        sk6 = make_sock()
        sk6._timeout = prev_timeout
        ws6 = make_ws(sk6)

        def fake_select6(rlist: list[Any], wlist: list[Any], xlist: list[Any], timeout: float) -> tuple[list[Any], list[Any], list[Any]]:
            del rlist, xlist, timeout
            clock["t"] = 5000.099  # 1 ms before deadline
            return ([], list(wlist), [])

        def advance_at_settimeout(val: float | None) -> None:
            if val == 0.0:
                clock["t"] = 5000.100  # reaches exact deadline inside settimeout(0.0)

        sk6._on_settimeout = advance_at_settimeout
        sk6._send_script = [
            lambda _d: (_ for _ in ()).throw(AssertionError("send() MUST NOT run when deadline reached in settimeout(0.0)"))
        ]
        monkeypatch.setattr(colab_worker.select, "select", fake_select6)

        with pytest.raises(TimeoutError, match="WebSocket send timed out"):
            ws6._send_frame(0x1, b"y" * 2400, deadline=5000.100)

        assert sk6.send_calls == []
        assert sk6.gettimeout() == prev_timeout
        assert sk6.timeout_calls == [0.0, prev_timeout]
        assert ws6._closed is False and sk6.shutdowns == []

    # 7. Partial write followed by clock hitting deadline inside settimeout(0.0) on chunk 2:
    #    second send() MUST NOT run, timeout restored, and partial-frame shutdown preserved!
    clock["t"] = 6000.0
    sk7 = make_sock()
    sk7._timeout = 3.5
    ws7 = make_ws(sk7)
    st_zero_count = 0

    def fake_select7(rlist: list[Any], wlist: list[Any], xlist: list[Any], timeout: float) -> tuple[list[Any], list[Any], list[Any]]:
        del rlist, xlist, timeout
        clock["t"] += 0.010
        return ([], list(wlist), [])

    def advance_on_second_settimeout(val: float | None) -> None:
        nonlocal st_zero_count
        if val == 0.0:
            st_zero_count += 1
            if st_zero_count == 2:
                clock["t"] = 6000.100  # exact deadline inside 2nd settimeout(0.0)

    sk7._on_settimeout = advance_on_second_settimeout
    sk7._send_script = [
        send_chunk(6000.030, 4096),
        lambda _d: (_ for _ in ()).throw(AssertionError("2nd send() MUST NOT run after settimeout(0.0) hits deadline")),
    ]
    monkeypatch.setattr(colab_worker.select, "select", fake_select7)

    with pytest.raises(TimeoutError, match="WebSocket send timed out"):
        ws7._send_frame(0x1, b"z" * 16_000, deadline=6000.100)

    assert len(sk7.send_calls) == 1
    assert sk7.gettimeout() == 3.5
    assert ws7._closed is True and sk7.shutdowns == [socket.SHUT_RDWR]


def test_colab_worker_host_anchored_deadline_offset_384k_stdin_reply_cpu_work(
    tmp_path: Path,
) -> None:
    import sqlite3

    db_path = tmp_path / "astra_colab.sqlite"
    with sqlite3.connect(db_path) as con:
        con.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT)")
        con.commit()
    sqlite_conn = {"type": "sqlite", "path": str(db_path)}

    # Unit check _insp_dl invalid / non-finite / expired / extreme finite deadline_offset_ms values.
    t0 = time.monotonic() - 1.0
    for bad in (True, False, None, "10", float("nan"), float("inf"), float("-inf"), 10**400, -(10**400)):
        dl = colab_worker._insp_dl({"timeout_ms": 500, "deadline_offset_ms": bad}, 8.0, t0)
        assert dl > time.monotonic() + 0.35
    for expired in (0, -1, -250.5, -1e308, -sys.float_info.max):
        dl = colab_worker._insp_dl({"timeout_ms": 5000, "deadline_offset_ms": expired}, 8.0, t0)
        assert dl <= time.monotonic()
        dl_t = colab_worker._insp_dl({"timeout_ms": expired}, 8.0, t0)
        assert dl_t <= time.monotonic()
    dl_fmax = colab_worker._insp_dl({"timeout_ms": 500, "deadline_offset_ms": sys.float_info.max}, 8.0, t0)
    assert dl_fmax > time.monotonic() + 0.35

    orig_sqlite_connect = sqlite3.connect
    with ExitStack() as stack:
        stack.callback(setattr, sqlite3, "connect", orig_sqlite_connect)
        server = stack.enter_context(closing(MockColabServer()))
        host_end, child_end = socket.socketpair()
        host_end.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 16384)
        child_end.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 16384)
        host_end.settimeout(15.0)

        bridge = colab_worker._ColabKernelBridge(child_end)
        sent_inspections: list[str] = []
        orig_send_jupyter = bridge._send_jupyter

        def _spy_send_jupyter(channel: str, msg_type: str, content: dict[str, Any], **kw: Any) -> str:
            if msg_type == "complete_request":
                sent_inspections.append("complete")
            elif msg_type == "execute_request":
                code = str(content.get("code", ""))
                if "__TB_VARS__" in code:
                    sent_inspections.append("inspect_vars")
                elif "__TB_SCHEMA__" in code:
                    sent_inspections.append("introspect_schema")
            return orig_send_jupyter(channel, msg_type, content, **kw)

        bridge._send_jupyter = _spy_send_jupyter  # type: ignore[method-assign]
        serve_thread = threading.Thread(target=bridge.serve, daemon=True)
        serve_thread.start()
        reader = host_end.makefile("rb")
        try:
            def encode(msg: dict[str, Any]) -> bytes:
                return (json.dumps(msg, separators=(",", ":")) + "\n").encode("utf-8")

            def send_msg(msg: dict[str, Any]) -> None:
                host_end.sendall(encode(msg))

            def recv_msg() -> dict[str, Any]:
                line = reader.readline()
                assert line, "colab bridge disconnected"
                return json.loads(line.decode("utf-8"))

            def run_cell(run: str, source: str) -> tuple[list[dict[str, Any]], str]:
                send_msg({"command": "execute", "run": run, "source": source})
                outs: list[dict[str, Any]] = []
                while True:
                    ev = recv_msg()
                    assert ev.get("run") == run, ev
                    if ev["event"] == "finished":
                        return outs, ev["outcome"]
                    assert ev["event"] == "output", ev
                    outs.append(ev["output"])

            rt = server.create_runtime_record(
                {"variant": "VARIANT_CPU", "accelerator": "NONE", "shape": "SHAPE_STANDARD"}
            )
            conn_info = rt["connectionInfo"]
            send_msg(
                {
                    "command": "connect",
                    "access_token": server.expected_token,
                    "proxy_url": conn_info["url"],
                    "proxy_token": conn_info["token"],
                }
            )
            ready = recv_msg()
            assert ready["event"] == "ready", ready
            host_ready_at = time.monotonic()
            assert bridge._t0 <= host_ready_at

            outs, outcome = run_cell(
                "setup-spy",
                (
                    "import sqlite3, time\n"
                    "repr_hits = 0\n"
                    "dir_hits = 0\n"
                    "sql_hits = 0\n"
                    "_orig_connect = sqlite3.connect\n"
                    "def _counted_connect(*a, **kw):\n"
                    "    global sql_hits\n"
                    "    sql_hits += 1\n"
                    "    return _orig_connect(*a, **kw)\n"
                    "sqlite3.connect = _counted_connect\n"
                    "class Spy:\n"
                    "    def __repr__(self):\n"
                    "        global repr_hits\n"
                    "        repr_hits += 1\n"
                    "        return f'spy-{repr_hits}'\n"
                    "    def __dir__(self):\n"
                    "        global dir_hits\n"
                    "        dir_hits += 1\n"
                    "        return ['alpha_attr']\n"
                    "spy = Spy()\n"
                ),
            )
            assert outcome == "succeeded", outs
            big_reply = "C" * (384 * 1024)

            # Round 1: Block on input(), then run ~320ms CPU sum(range(...)); immediately push
            # 384 KiB stdin_reply + 3 inspections (timeout_ms=120 + host-anchored deadline_offset_ms)
            # over the 16 KiB send buffer.
            send_msg(
                {
                    "command": "execute",
                    "run": "c-cpu",
                    "source": (
                        "answer = input('prompt: ')\n"
                        "_end = time.monotonic() + 0.32\n"
                        "_acc = 0\n"
                        "while time.monotonic() < _end:\n"
                        "    _acc += sum(range(2_000_000))\n"
                    ),
                }
            )
            ev = recv_msg()
            assert ev["event"] == "stdin_request" and ev["run"] == "c-cpu"

            dl1 = time.monotonic() + 0.12
            off1 = round((dl1 - host_ready_at) * 1000.0, 3)
            host_end.sendall(
                encode({"command": "stdin_reply", "run": "c-cpu", "text": big_reply})
                + encode({"command": "inspect_vars", "request_id": "c1-v", "timeout_ms": 120, "deadline_offset_ms": off1})
                + encode({"command": "complete", "request_id": "c1-c", "code": "spy.", "line": 0, "col": 4, "timeout_ms": 120, "deadline_offset_ms": off1})
                + encode({"command": "introspect_schema", "request_id": "c1-s", "connection": sqlite_conn, "timeout_ms": 120, "deadline_offset_ms": off1})
            )

            got1: dict[str, dict[str, Any]] = {}
            fin1 = False
            while not fin1 or len(got1) < 3:
                msg = recv_msg()
                if msg["event"] == "finished" and msg.get("run") == "c-cpu":
                    assert msg["outcome"] == "succeeded"
                    fin1 = True
                elif msg.get("request_id") in ("c1-v", "c1-c", "c1-s"):
                    got1[msg["request_id"]] = msg

            assert got1["c1-v"] == {"event": "variables", "request_id": "c1-v", "variables": []}
            assert got1["c1-c"] == {"event": "completions", "request_id": "c1-c", "items": []}
            assert got1["c1-s"]["event"] == "schema" and got1["c1-s"]["tables"] == []
            assert got1["c1-s"].get("error")
            assert sent_inspections == []

            outs, outcome = run_cell("chk-1", "(len(answer), repr_hits, dir_hits, sql_hits)")
            assert outcome == "succeeded" and outs[0]["text"] == f"({384 * 1024}, 0, 0, 0)"

            # Round 2: Slow-drained 384 KiB stdin_reply (~170ms across 16 KiB buffer) + short CPU
            # sum(range(100_000)): if colab_worker.py ignored deadline_offset_ms and only used
            # timeout_ms=120 at serve() receipt, all 3 inspections would execute on the kernel!
            send_msg(
                {
                    "command": "execute",
                    "run": "c-stall",
                    "source": "answer2 = input('prompt2: ')\n_acc2 = sum(range(100_000))\n",
                }
            )
            ev2 = recv_msg()
            assert ev2["event"] == "stdin_request" and ev2["run"] == "c-stall"

            dl2 = time.monotonic() + 0.12
            off2 = round((dl2 - host_ready_at) * 1000.0, 3)
            reply_bytes = encode({"command": "stdin_reply", "run": "c-stall", "text": big_reply})
            for i in range(0, len(reply_bytes), 16384):
                host_end.sendall(reply_bytes[i : i + 16384])
                if i == 0:
                    time.sleep(0.17)
            host_end.sendall(
                encode({"command": "inspect_vars", "request_id": "c2-v", "timeout_ms": 120, "deadline_offset_ms": off2})
                + encode({"command": "complete", "request_id": "c2-c", "code": "spy.", "line": 0, "col": 4, "timeout_ms": 120, "deadline_offset_ms": off2})
                + encode({"command": "introspect_schema", "request_id": "c2-s", "connection": sqlite_conn, "timeout_ms": 120, "deadline_offset_ms": off2})
            )

            got2: dict[str, dict[str, Any]] = {}
            fin2 = False
            while not fin2 or len(got2) < 3:
                msg = recv_msg()
                if msg["event"] == "finished" and msg.get("run") == "c-stall":
                    assert msg["outcome"] == "succeeded"
                    fin2 = True
                elif msg.get("request_id") in ("c2-v", "c2-c", "c2-s"):
                    got2[msg["request_id"]] = msg

            assert got2["c2-v"] == {"event": "variables", "request_id": "c2-v", "variables": []}
            assert got2["c2-c"] == {"event": "completions", "request_id": "c2-c", "items": []}
            assert got2["c2-s"]["event"] == "schema" and got2["c2-s"]["tables"] == []
            assert "expired" in got2["c2-s"].get("error", "").lower() or "timed out" in got2["c2-s"].get("error", "").lower()
            assert sent_inspections == []

            # Round 3: Zero, negative, extreme negative finite (-1e308, -float_info.max), and
            # already-elapsed offsets expire immediately even with timeout_ms=5000.
            for suffix, off in (
                ("zero", 0),
                ("neg", -25),
                ("neg-1e308", -1e308),
                ("neg-fmax", -sys.float_info.max),
                ("past", 10),
            ):
                send_msg({"command": "inspect_vars", "request_id": f"c3-v-{suffix}", "timeout_ms": 5000, "deadline_offset_ms": off})
                assert recv_msg() == {"event": "variables", "request_id": f"c3-v-{suffix}", "variables": []}
                send_msg({"command": "complete", "request_id": f"c3-c-{suffix}", "code": "spy", "line": 0, "col": 3, "timeout_ms": 5000, "deadline_offset_ms": off})
                assert recv_msg() == {"event": "completions", "request_id": f"c3-c-{suffix}", "items": []}
                send_msg({"command": "introspect_schema", "request_id": f"c3-s-{suffix}", "connection": sqlite_conn, "timeout_ms": 5000, "deadline_offset_ms": off})
                sev = recv_msg()
                assert sev["event"] == "schema" and sev["tables"] == [] and "timed out" in sev.get("error", "").lower()
            assert sent_inspections == []

            outs, outcome = run_cell("chk-2", "(len(answer2), repr_hits, dir_hits, sql_hits)")
            assert outcome == "succeeded" and outs[0]["text"] == f"({384 * 1024}, 0, 0, 0)"

            # Fresh non-expired inspections still succeed cleanly and invoke the remote kernel.
            ok_off = round((time.monotonic() + 5.0 - host_ready_at) * 1000.0, 3)
            send_msg({"command": "inspect_vars", "request_id": "c-ok-v", "timeout_ms": 5000, "deadline_offset_ms": ok_off})
            assert any(v["name"] == "spy" for v in recv_msg()["variables"])
            send_msg({"command": "complete", "request_id": "c-ok-c", "code": "spy", "line": 0, "col": 3, "timeout_ms": 5000, "deadline_offset_ms": ok_off})
            assert any(i["label"] == "spy" for i in recv_msg()["items"])
            send_msg({"command": "introspect_schema", "request_id": "c-ok-s", "connection": sqlite_conn, "timeout_ms": 5000, "deadline_offset_ms": ok_off})
            assert [t["table"] for t in recv_msg()["tables"]] == ["items"]
            assert sorted(sent_inspections) == ["complete", "inspect_vars", "introspect_schema"]

            outs, outcome = run_cell("chk-3", "(repr_hits >= 1, sql_hits >= 1)")
            assert outcome == "succeeded" and outs[0]["text"] == "(True, True)"
            assert sqlite3.connect is not orig_sqlite_connect
        finally:
            reader.close()
            host_end.close()
            serve_thread.join(timeout=5.0)
            child_end.close()

    assert sqlite3.connect is orig_sqlite_connect


def test_colab_bridge_tracks_timed_out_remote_inspection_and_rejects_until_kernel_idle() -> None:
    with closing(MockColabServer()) as server:
        host_end, child_end = socket.socketpair()
        host_end.settimeout(15.0)
        bridge = colab_worker._ColabKernelBridge(child_end)
        sent_inspections: list[str] = []
        orig_send_jupyter = bridge._send_jupyter

        def _spy_send_jupyter(channel: str, msg_type: str, content: dict[str, Any], **kw: Any) -> str:
            if msg_type == "complete_request":
                sent_inspections.append("complete")
            elif msg_type == "execute_request":
                code = str(content.get("code", ""))
                if "__TB_VARS__" in code:
                    sent_inspections.append("inspect_vars")
                elif "__TB_SCHEMA__" in code:
                    sent_inspections.append("introspect_schema")
            return orig_send_jupyter(channel, msg_type, content, **kw)

        bridge._send_jupyter = _spy_send_jupyter  # type: ignore[method-assign]
        serve_thread = threading.Thread(target=bridge.serve, daemon=True)
        serve_thread.start()
        reader = host_end.makefile("rb")
        entered = threading.Event()
        release = threading.Event()
        try:
            def send_msg(msg: dict[str, Any]) -> None:
                host_end.sendall((json.dumps(msg, separators=(",", ":")) + "\n").encode("utf-8"))

            def recv_msg() -> dict[str, Any]:
                line = reader.readline()
                assert line, "colab bridge disconnected"
                return json.loads(line.decode("utf-8"))

            def run_cell(run: str, source: str) -> tuple[list[dict[str, Any]], str]:
                send_msg({"command": "execute", "run": run, "source": source})
                outs: list[dict[str, Any]] = []
                while True:
                    ev = recv_msg()
                    assert ev.get("run") == run, ev
                    if ev["event"] == "finished":
                        return outs, ev["outcome"]
                    assert ev["event"] == "output", ev
                    outs.append(ev["output"])

            rt = server.create_runtime_record(
                {"variant": "VARIANT_CPU", "accelerator": "NONE", "shape": "SHAPE_STANDARD"}
            )
            conn_info = rt["connectionInfo"]
            send_msg(
                {
                    "command": "connect",
                    "access_token": server.expected_token,
                    "proxy_url": conn_info["url"],
                    "proxy_token": conn_info["token"],
                }
            )
            ready = recv_msg()
            assert ready["event"] == "ready", ready
            kernel = server.kernels[ready["kernel_id"]]
            kernel.globals["_entered"] = entered
            kernel.globals["_release"] = release

            outs, outcome = run_cell(
                "setup-blocking-repr",
                (
                    "repr_hits = 0\n"
                    "class BlockingVar:\n"
                    "    def __repr__(self):\n"
                    "        global repr_hits\n"
                    "        repr_hits += 1\n"
                    "        if repr_hits == 1:\n"
                    "            _entered.set()\n"
                    "            _release.wait(5.0)\n"
                    "        return f'blk-{repr_hits}'\n"
                    "blk = BlockingVar()\n"
                ),
            )
            assert outcome == "succeeded", outs

            # 1. Start inspection 1 (100 ms deadline) and wait until its __repr__ blocks on the remote kernel.
            send_msg({"command": "inspect_vars", "request_id": "blk-1", "timeout_ms": 100})
            assert entered.wait(timeout=3.0), "first inspection never entered remote __repr__"

            # 2. Submit inspection 2 (240 ms deadline) while inspection 1 is blocked on the kernel.
            send_msg({"command": "inspect_vars", "request_id": "blk-2", "timeout_ms": 240})

            got: dict[str, dict[str, Any]] = {}
            while len(got) < 2:
                ev = recv_msg()
                if ev.get("request_id") in ("blk-1", "blk-2"):
                    got[ev["request_id"]] = ev
            assert got["blk-1"] == {"event": "variables", "request_id": "blk-1", "variables": []}
            assert got["blk-2"] == {"event": "variables", "request_id": "blk-2", "variables": []}

            # 3. While inspection 1 is still unconfirmed on the kernel, ALL subsequent inspections
            #    (inspect_vars, complete, introspect_schema) are immediately rejected without sending!
            send_msg({"command": "inspect_vars", "request_id": "blk-3v", "timeout_ms": 240})
            send_msg({"command": "complete", "request_id": "blk-3c", "code": "blk", "line": 0, "col": 3, "timeout_ms": 240})
            send_msg({"command": "introspect_schema", "request_id": "blk-3s", "connection": {"type": "sqlite", "path": ":memory:"}, "timeout_ms": 240})
            got3: dict[str, dict[str, Any]] = {}
            while len(got3) < 3:
                ev = recv_msg()
                if ev.get("request_id") in ("blk-3v", "blk-3c", "blk-3s"):
                    got3[ev["request_id"]] = ev
            assert got3["blk-3v"] == {"event": "variables", "request_id": "blk-3v", "variables": []}
            assert got3["blk-3c"] == {"event": "completions", "request_id": "blk-3c", "items": []}
            assert got3["blk-3s"]["event"] == "schema" and got3["blk-3s"]["tables"] == [] and got3["blk-3s"].get("error")
            assert sent_inspections == ["inspect_vars"]
            assert len(bridge._busy_ops) == 1

            # 4. Release inspection 1 and verify the second inspection's __repr__ executed 0 times!
            release.set()
            outs, outcome = run_cell("check-hits", "repr_hits")
            assert outcome == "succeeded" and outs[0]["text"] == "1"

            # Wait briefly for ws_reader_loop to process execute_reply + idle for inspection 1.
            deadline = time.monotonic() + 2.0
            while bridge._busy_ops and time.monotonic() < deadline:
                time.sleep(0.01)
            assert not bridge._busy_ops

            # 5. Once kernel confirms completion of inspection 1, fresh inspections succeed cleanly!
            send_msg({"command": "inspect_vars", "request_id": "after-v", "timeout_ms": 5000})
            ev_v = recv_msg()
            assert ev_v["event"] == "variables" and ev_v["request_id"] == "after-v"
            assert any(v["name"] == "blk" and v["preview"] == "blk-2" for v in ev_v["variables"])

            send_msg({"command": "complete", "request_id": "after-c", "code": "blk", "line": 0, "col": 3, "timeout_ms": 5000})
            ev_c = recv_msg()
            assert ev_c["event"] == "completions" and ev_c["request_id"] == "after-c"
            assert any(i["label"] == "blk" for i in ev_c["items"])

            outs, outcome = run_cell("check-hits-2", "repr_hits")
            assert outcome == "succeeded" and outs[0]["text"] == "2"

            # 6. Pending unresolved remote op is cleared cleanly on disconnect as well.
            with bridge._lock:
                bridge._busy_ops.add("synthetic-stale-op")
        finally:
            release.set()
            reader.close()
            host_end.close()
            serve_thread.join(timeout=5.0)
            child_end.close()

        # After bridge shutdown / WS disconnect, unresolved remote op markers are cleared.
        assert not bridge._busy_ops


def test_colab_worker_facade_cli_and_shared_sql_vars_parity() -> None:
    # 1. `python -m turbobook_runtime.colab_worker --api` works cleanly through the facade.
    runtime_dir = str(Path(colab_worker.__file__).resolve().parents[1])
    env = {**os.environ, "PYTHONPATH": runtime_dir}
    proc = subprocess.run(
        [sys.executable, "-m", "turbobook_runtime.colab_worker", "--api"],
        input='{"action":"auth_status","params":{"token":"facade-tok"}}\n',
        capture_output=True,
        text=True,
        env=env,
        timeout=10,
        check=False,
    )
    assert proc.returncode == 0, proc.stderr
    payload = json.loads(proc.stdout)
    assert payload["ok"] is True
    assert payload["data"]["authenticated"] is True
    assert payload["data"]["source"] == "explicit"

    # 2. Shared sql_core + tables closes Decimal/bytearray/memoryview formatting drift on Colab SQL.
    from decimal import Decimal

    tables_src = Path(colab_worker.__file__).resolve().with_name("tables.py").read_text(encoding="utf-8")
    ns: dict[str, Any] = {}
    exec(tables_src + "\n" + colab_worker._REMOTE_SQL_HELPERS, ns)
    assert ns["_dedupe_column_names"](["a", "a", "b"]) == ["a", "a_1", "b"]
    bound_rows = ns["_build_bound_result"](["a", "b"], ["integer", "integer"], [(1, 2)])
    if hasattr(bound_rows, "columns"):
        assert list(bound_rows.columns) == ["a", "b"]
    else:
        assert bound_rows == [{"a": 1, "b": 2}]
    assert ns["_scalar"](Decimal("12.34")) == ("12.34", False)
    assert ns["_scalar"](bytearray(b"hi")) == ("b'hi'", False)
    assert ns["_scalar"](memoryview(b"\xde\xad")) == ("b'\\xde\\xad'", False)

    # 3. Remote inspect_vars aligns with local worker on size_bytes and collection shape.
    import contextlib
    import io

    buf = io.StringIO()
    user_ns: dict[str, Any] = {"items": [1, 2, 3], "mapping": {"a": 1, "b": 2}}
    with contextlib.redirect_stdout(buf):
        exec(colab_worker._REMOTE_VARS_CODE, user_ns)
    marker_line = [ln for ln in buf.getvalue().splitlines() if ln.startswith("__TB_VARS__")][-1]
    vars_list = {v["name"]: v for v in json.loads(marker_line[len("__TB_VARS__") :])}
    assert vars_list["items"]["shape"] == "3"
    assert isinstance(vars_list["items"].get("size_bytes"), int) and vars_list["items"]["size_bytes"] > 0
    assert vars_list["mapping"]["shape"] == "2"


if __name__ == "__main__":
    unittest.main()
