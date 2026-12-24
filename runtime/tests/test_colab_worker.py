"""Unit & integration tests for runtime/turbobook_runtime/colab_worker.py."""

import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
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
        return Mock(recv_text=Mock(return_value=None))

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


if __name__ == "__main__":
    unittest.main()
