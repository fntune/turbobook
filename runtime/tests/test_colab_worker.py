"""Unit & integration tests for runtime/turbobook_runtime/colab_worker.py."""

from __future__ import annotations

import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import unittest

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
        self.assertTrue(specs["ok"])
        self.assertGreaterEqual(len(specs["data"]["specs"]), 4)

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


if __name__ == "__main__":
    unittest.main()
