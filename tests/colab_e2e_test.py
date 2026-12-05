"""End-to-end tests for Google Colab runtime & Google Drive sync via compiled turbobook CLI + MCP."""

from __future__ import annotations

import json
import os
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "runtime" / "tests"))

from mcp_test import activate, mcp
from mock_colab_server import MockColabServer
from session_test import App, cli, result_text


def _with_mock_colab(app: App) -> MockColabServer:
    server = MockColabServer()
    app.env.update(server.env_vars())
    return server


def test_colab_cli_session_execution_transfer_restart_and_disconnect_keeps_vm(cli: App) -> None:
    server = _with_mock_colab(cli)
    try:
        # 1. Auth status & specs
        auth = cli.call("colab", "auth")
        assert auth["authenticated"] is True
        assert auth["source"] == "TURBOBOOK_COLAB_TOKEN"

        specs = cli.call("colab", "specs")
        assert any(s["accelerator"] == "T4" for s in specs)

        # 2. Start a notebook session attached directly to a new Colab GPU T4 runtime
        cli.notebook = cli.root / "colab_e2e.ipynb"
        snap = cli.call("session", "start", "--gpu", "T4")
        assert snap["backend"]["kind"] == "colab"
        assert snap["backend"]["accelerator"] == "T4"
        assert snap["backend"]["label"] == "Colab · T4"
        rt_name = snap["backend"]["runtime_name"]
        assert rt_name.startswith("runtimes/mock-")

        # 3. Execute Python cells remotely on the mock Colab Jupyter kernel
        r1 = cli.call(
            "cell",
            "add",
            "--stdin",
            "--run",
            "--request-id",
            "colab-1",
            source="colab_x = 20\nprint('remote ok')\ncolab_x * 2 + 2",
        )["run"]
        assert r1["outcome"] == "succeeded", r1
        assert "remote ok" in result_text(r1)
        assert "42" in result_text(r1)

        # 4. Inspect remote variables & runtime completions
        vars_list = cli.call("vars")
        assert any(v["name"] == "colab_x" for v in vars_list)

        cell_id = r1["cell"]
        completions = cli.call("complete", cell_id, "0", "5")
        assert any(item["label"] == "colab_x" for item in completions)

        # 5. Upload & download files with the attached Colab runtime
        local_in = cli.root / "weights.txt"
        local_in.write_text("tensor-bytes-123", encoding="utf-8")
        up = cli.call("colab", "upload", str(local_in), "content/weights.txt")
        assert up["direction"] == "upload"
        assert up["bytes"] == len("tensor-bytes-123")

        local_out = cli.root / "weights_back.txt"
        down = cli.call("colab", "download", "content/weights.txt", str(local_out))
        assert down["direction"] == "download"
        assert local_out.read_text(encoding="utf-8") == "tensor-bytes-123"

        # 6. Restart kernel wipes remote Python globals without deleting the Colab VM
        cli.call("session", "restart")
        r_after = cli.call(
            "eval",
            "--stdin",
            "--request-id",
            "colab-after-restart",
            source="'colab_x' in globals()",
        )["run"]
        assert r_after["outcome"] == "succeeded", r_after
        assert result_text(r_after) == "False"
        assert server.deleted_runtimes == []

        # 7. Stop session disconnects WITHOUT deleting the remote Colab VM (user-approved design)
        cli.call("session", "stop", "--force")
        assert server.deleted_runtimes == []

        # 8. Explicit `colab stop` terminates the remote VM
        stopped = cli.call("colab", "stop", rt_name)
        assert stopped["deleted"] == rt_name
        assert rt_name in server.deleted_runtimes
    finally:
        server.close()


def test_drive_open_edit_sync_conflict_pull_and_mcp_tools(cli: App) -> None:
    server = _with_mock_colab(cli)
    try:
        initial_ipynb = {
            "nbformat": 4,
            "nbformat_minor": 5,
            "metadata": {
                "colab": {"gpuType": "T4"},
                "accelerator": "GPU",
            },
            "cells": [
                {
                    "id": "form-cell",
                    "cell_type": "code",
                    "execution_count": None,
                    "metadata": {"cellView": "form"},
                    "source": ["#@title Config\n", 'msg = "hello" #@param {type:"string"}\n'],
                    "outputs": [],
                }
            ],
        }
        meta = server.add_drive_file(
            "Colab Demo.ipynb",
            json.dumps(initial_ipynb).encode("utf-8"),
        )
        colab_url = f"https://colab.research.google.com/drive/{meta['id']}?usp=sharing"

        # Open Drive notebook directly into project dir so MCP can access it too.
        opened = cli.call("drive", "open", colab_url, "--dir", str(cli.root), attach=False)
        nb_path = Path(opened["local_path"])
        assert nb_path.is_file()
        assert opened["drive"]["file_id"] == meta["id"]
        assert opened["drive"]["state"] == "synced"

        # Start session & verify cell_view + drive metadata appear in Snapshot
        cli.notebook = nb_path
        snap = cli.call("session", "start")
        assert snap["drive"]["file_id"] == meta["id"]
        assert snap["cells"][0]["cell_view"] == "form"

        # Exercise all 6 new MCP tools
        scope = cli.root / ".scope.json"
        lock_file = cli.root / ".scope.json.turn.lock"
        with lock_file.open("w", encoding="utf-8") as lock_handle:
            os.fchmod(lock_handle.fileno(), 0o600)
            import fcntl

            fcntl.flock(lock_handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
            activate(scope)
            with mcp(cli, scope) as client:
                status = client.tool("colab_status", notebook=str(nb_path))
                assert status["auth"]["authenticated"] is True
                assert status["backend"]["kind"] == "local"
                assert status["drive"]["file_id"] == meta["id"]

                switched = client.tool(
                    "switch_backend",
                    notebook=str(nb_path),
                    target="colab_new",
                    accelerator="L4",
                )
                assert switched["backend"]["kind"] == "colab"
                assert switched["backend"]["accelerator"] == "L4"

                runtimes = client.tool("colab_runtimes", notebook=str(nb_path))
                assert len(runtimes["runtimes"]) == 1

                # Upload & download via MCP (workspace-confined)
                sample = cli.root / "mcp_in.txt"
                sample.write_text("from-mcp", encoding="utf-8")
                up = client.tool(
                    "colab_upload",
                    notebook=str(nb_path),
                    local_path="mcp_in.txt",
                    remote_path="content/mcp_in.txt",
                )
                assert up["bytes"] == 8
                down = client.tool(
                    "colab_download",
                    notebook=str(nb_path),
                    remote_path="content/mcp_in.txt",
                    local_path="mcp_out.txt",
                )
                assert down["bytes"] == 8
                assert (cli.root / "mcp_out.txt").read_text(encoding="utf-8") == "from-mcp"

                # Simulate remote Drive edit -> drive_sync detects conflict
                remote_v2 = dict(initial_ipynb)
                remote_v2["cells"] = [
                    {
                        "id": "remote-cell",
                        "cell_type": "code",
                        "execution_count": None,
                        "metadata": {},
                        "source": ["x = 'from_remote'\n"],
                        "outputs": [],
                    }
                ]
                server.bump_remote_drive_file(
                    meta["id"], json.dumps(remote_v2).encode("utf-8")
                )
                conflict = client.tool("drive_sync", notebook=str(nb_path))
                assert conflict["conflict"] is True
                assert conflict["action"] == "conflict"

                # Pull resolves conflict and updates live session cells
                pulled = client.tool("drive_sync", notebook=str(nb_path), pull=True)
                assert pulled["conflict"] is False
                assert pulled["action"] == "pulled"
                nb_cells = client.tool("read_notebook", notebook=str(nb_path))
                assert nb_cells["cells"][0]["source"] == "x = 'from_remote'\n"
    finally:
        server.close()
