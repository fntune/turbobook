"""End-to-end tests for Google Colab runtime & Google Drive sync via compiled turbobook CLI + MCP."""

import json
import os
import select
import sqlite3
import sys
import threading
from contextlib import closing
from http import HTTPStatus
from pathlib import Path
from typing import Any
from uuid import uuid4

import pytest

import session_test
from mcp_test import activate, mcp
from regression_test import connect_socket
from runtime.tests.mock_colab_server import MockColabServer
from session_test import App, result_text
from stream_test import call, frame, send

cli = session_test.cli


def _with_mock_colab(app: App) -> MockColabServer:
    server = MockColabServer()
    app.env.update(server.env_vars())
    return server


def test_colab_rejects_unsupported_sql_before_credentials(cli: App) -> None:
    marker = cli.root / "password-command-ran"
    connections = cli.root / "connections.toml"
    connections.write_text(
        f"""[warehouse]
type = "postgres"
password_cmd = "touch '{marker}' && printf do-not-send"
""",
        encoding="utf-8",
    )
    cli.env["TURBOBOOK_CONNECTIONS_FILE"] = str(connections)
    with closing(_with_mock_colab(cli)) as server:
        runtime = server.create_runtime_record({"variant": "VARIANT_CPU"})
        session = cli.call("session", "start", "--runtime", runtime["name"])
        kernel = server.kernels[session["backend"]["kernel_id"]]
        sql = cli.call("cell", "add", "--type", "sql", "--stdin", source="SELECT 42 AS score")
        target = cli.call(
            "cell", "sql-meta", sql["id"], "--connection", "warehouse", "--into", "query_result",
        )
        run = cli.call(
            "cell", "run", sql["id"], "--revision", str(target["revision"]),
            "--request-id", "unsupported", code=1,
        )["run"]
        assert run["outcome"] == "failed" and not run["started"]
        assert "DuckDB and SQLite" in result_text(run)
        assert "do-not-send" not in json.dumps(run)
        assert "query_result" not in kernel.globals
        assert not marker.exists()
        schema = cli.call("schema", "warehouse", "--refresh", code=2)
        assert "DuckDB and SQLite" in schema["message"]
        assert not marker.exists()
        assert not server.deleted_runtimes


def test_colab_schema_does_not_read_or_replace_local_cache(cli: App) -> None:
    database = cli.root / "host.sqlite"
    with closing(sqlite3.connect(database)) as db:
        db.execute("CREATE TABLE only_on_host (id INTEGER)")
        db.commit()
    connections = cli.root / "connections.toml"
    connections.write_text(
        f"""[warehouse]
type = "sqlite"
path = "{database}"
""",
        encoding="utf-8",
    )
    cli.env["TURBOBOOK_CONNECTIONS_FILE"] = str(connections)
    with closing(_with_mock_colab(cli)) as server:
        runtime = server.create_runtime_record({"variant": "VARIANT_CPU"})
        cli.start()
        local = cli.call("schema", "warehouse", "--refresh")
        assert [table["name"] for table in local["tables"]] == ["only_on_host"]
        database.unlink()
        cli.call("colab", "attach", runtime["name"])
        assert cli.call("schema", "warehouse")["tables"] == []
        assert cli.call("schema", "warehouse", "--refresh")["tables"] == []
        cli.call("colab", "attach", "local")
        assert cli.call("schema", "warehouse") == local
        assert not database.exists()


def _personal_bridge(app: App) -> Path:
    """Report the mock REST assignment as personal to the embedded bridge in this test only."""
    launcher = app.root / "python-personal"
    launcher.write_text(
        f"#!{sys.executable} -I\n" + """
import os
import sys
from typing import Any

if sys.argv[1] == "-c":
    # The executable probe must report this test interpreter.
    sys.executable = sys.argv[0]
    exec(sys.argv[2])
    raise SystemExit(0)
if "-I" not in sys.argv or "--api" in sys.argv:
    os.execv(sys.executable, [sys.executable, *sys.argv[1:]])

source, *arguments = sys.argv[sys.argv.index("-c") + 1:]
sys.argv = ["-c", *arguments]
bridge = {"__name__": "synthetic_colab"}
exec(compile(source, "<embedded bridge>", "exec"), bridge)
get_runtime = bridge["api_get_runtime"]

def personal_runtime(params: dict[str, Any], *, include_token: bool = False) -> dict[str, Any]:
    record = get_runtime(params, include_token=include_token)
    return {**record, "personal": True}

bridge["api_get_runtime"] = personal_runtime
bridge["main"]()
""",
        encoding="utf-8",
    )
    launcher.chmod(0o700)
    return launcher


def test_personal_colab_branches_use_one_attached_runtime(cli: App) -> None:
    with closing(_with_mock_colab(cli)) as server:
        runtime = server.create_runtime_record({"variant": "VARIANT_CPU"})
        parent = cli.call(
            "session", "start", "--runtime", runtime["name"], "--python", str(_personal_bridge(cli)),
        )
        parent_kernel = parent["backend"]["kernel_id"]
        cli.call("cell", "add", "--stdin", "--run", "--request-id", "start", source="metric = 42")
        point = cli.call("checkpoint", "create", "metric")["checkpoints"][0]
        remote_id = point["id"]
        local_data = cli.root / "state" / "branches"
        assert not list(local_data.glob(f"*/*/data/{remote_id}"))
        opened = cli.call("branch", "create", remote_id, "Independent")["opened"]
        assert opened["available"] and len(server.kernels) == 2
        assert len(server.runtimes) == 1 and not server.deleted_runtimes
        branch = App(cli.root)
        branch.env = cli.env
        branch.notebook = Path(opened["path"])
        session = branch.status()
        assert session["backend"]["runtime_name"] == runtime["name"]
        assert session["backend"]["kernel_id"] != parent_kernel
        run = branch.call(
            "cell", "add", "--stdin", "--run", "--request-id", "independent",
            source="metric += 1\nmetric",
        )
        assert result_text(run["run"]) == "43"
        assert server.kernels[parent_kernel].globals["metric"] == 42
        cli.call("branch", "close", opened["id"])
        assert set(server.kernels) == {parent_kernel}
        cli.call("checkpoint", "download", remote_id)
        assert len(list(local_data.glob(f"*/*/data/{remote_id}/manifest.json"))) == 1
        cli.call("branch", "restore-downloaded", opened["id"])
        assert branch.status()["backend"]["kind"] == "local"
        local = branch.call(
            "cell", "add", "--stdin", "--run", "--request-id", "local", source="metric",
        )
        assert result_text(local["run"]) == "42"
        cli.call("branch", "delete", opened["id"], "--confirm")
        cli.call("checkpoint", "delete", remote_id)
        assert set(server.kernels) == {parent_kernel} and not server.deleted_runtimes


def test_colab_explore_waits_for_delayed_start_and_releases_kernels(
    cli: App, monkeypatch: pytest.MonkeyPatch,
) -> None:
    server = _with_mock_colab(cli)
    created = threading.Event()
    release = threading.Event()
    try:
        cli.env["TURBOBOOK_COLAB_EXPLORE"] = "1"
        session = cli.call("session", "start", "--gpu", "T4")
        session_id = session["id"]
        live_kernel = session["backend"]["kernel_id"]
        cli.call("cell", "add", "--run", "--stdin", "--request-id", "live", source="live_value = 42")
        create_kernel = server.create_kernel_record

        def hold_kernel_reply() -> str:
            kernel_id = create_kernel()
            created.set()
            assert release.wait(27), "Test did not release the kernel response"
            return kernel_id

        monkeypatch.setattr(server, "create_kernel_record", hold_kernel_reply)
        action = {"op": "create_exploration", "id": str(uuid4()), "sandbox": False}
        with connect_socket(cli, session_id) as connection, connection.makefile("rb") as stream:
            send(connection, "explore", action=action)
            assert created.wait(3)
            duplicate = call(cli, session_id, "explore", action={**action, "id": str(uuid4())})
            assert duplicate["type"] == "error"
            assert "previous Colab Explore kernel" in duplicate["data"]["message"]
            # This passes both former server limits (15s for the worker reply, 20s for transport).
            assert not select.select([connection], [], [], 21)[0]
            release.set()
            assert frame(stream)["type"] == "exploration"

        closed = call(cli, session_id, "explore", action={"op": "close_exploration", "id": action["id"]})
        assert closed["type"] == "exploration"
        assert set(server.kernels) == {live_kernel}
        check = cli.call("cell", "add", "--run", "--stdin", "--request-id", "check", source="live_value")
        assert result_text(check["run"]) == "42"

        created.clear()
        release.clear()
        with connect_socket(cli, session_id) as connection, connection.makefile("rb") as stream:
            send(connection, "explore", action={**action, "id": str(uuid4())})
            assert created.wait(3)
            ended = call(cli, session_id, "end_agent_turn", turn="test-turn", cancel=True)
            assert ended["type"] == "ok"
            release.set()
            canceled = frame(stream)
            assert canceled["type"] == "error"
            assert canceled["data"]["code"] == "canceled"
        # Inspection runs after the worker processes the queued close.
        assert call(cli, session_id, "explore", action={"op": "inspect_runtime"})["type"] == "exploration"
        assert set(server.kernels) == {live_kernel}

        created.clear()
        release.clear()
        with (
            connect_socket(cli, session_id) as opening,
            connect_socket(cli, session_id) as stopping,
            stopping.makefile("rb") as stop_reply,
        ):
            send(opening, "explore", action={**action, "id": str(uuid4())})
            assert created.wait(3)
            send(stopping, "stop", force=True)
            # The former shutdown deadline killed the worker without the kernel ID.
            assert not select.select([stopping], [], [], 4.5)[0]
            release.set()
            assert frame(stop_reply)["type"] == "ok"
        assert set(server.kernels) == {live_kernel}
        assert server.deleted_runtimes == []
    finally:
        release.set()
        server.close()


@pytest.mark.parametrize(
    ("create_status", "delete_status"),
    [
        (HTTPStatus.CREATED, HTTPStatus.OK),
        (HTTPStatus.CREATED, HTTPStatus.SERVICE_UNAVAILABLE),
        (HTTPStatus.OK, HTTPStatus.OK),
    ],
)
def test_failed_gpu_start_cleans_up_only_a_confirmed_allocation(
    cli: App, monkeypatch: pytest.MonkeyPatch, create_status: HTTPStatus, delete_status: HTTPStatus,
) -> None:
    server = _with_mock_colab(cli)
    try:
        server.runtime_create_status = create_status
        server.runtime_delete_status = delete_status
        create_runtime = server.create_runtime_record
        existing = create_runtime({"variant": "VARIANT_GPU", "accelerator": "T4"})
        returned_name = ""

        def return_unusable_runtime(spec: dict[str, Any]) -> dict[str, Any]:
            nonlocal returned_name
            record = create_runtime(spec) if create_status == HTTPStatus.CREATED else existing
            record["connectionInfo"] = {}
            returned_name = record["name"]
            return record

        monkeypatch.setattr(server, "create_runtime_record", return_unusable_runtime)
        failed = cli.call("session", "start", "--gpu", "T4", code=4)
        message = failed["message"]
        assert "Colab runtime connectionInfo missing url or token" in message
        assert returned_name in message
        assert existing["name"].removeprefix("runtimes/") in server.runtimes
        if (create_status, delete_status) == (HTTPStatus.CREATED, HTTPStatus.OK):
            assert f"Stopped newly allocated Colab runtime {returned_name}" in message
            assert server.deleted_runtimes == [returned_name]
            assert len(server.runtimes) == 1
        else:
            assert f"turbobook colab stop {returned_name}" in message
            reason = "cleanup failed" if create_status == HTTPStatus.CREATED else "without confirmation"
            assert reason in message
            assert server.deleted_runtimes == []
            assert returned_name.removeprefix("runtimes/") in server.runtimes
        assert cli.status()["backend"]["kind"] == "local"
    finally:
        server.close()


def test_failed_colab_switch_keeps_the_previous_worker_and_existing_runtime(
    cli: App, monkeypatch: pytest.MonkeyPatch,
) -> None:
    server = _with_mock_colab(cli)
    try:
        initial = cli.call("session", "start", "--gpu", "T4")
        initial_backend = initial["backend"]
        cli.call("cell", "add", "--run", "--stdin", "--request-id", "set-value", source="kept = 42")
        create_runtime = server.create_runtime_record
        unusable = create_runtime({"variant": "VARIANT_GPU", "accelerator": "L4"})
        unusable["connectionInfo"] = {}

        failed_attach = call(
            cli, initial["id"], "switch_backend",
            target={"kind": "colab_existing", "runtime_name": unusable["name"]},
        )
        assert failed_attach["type"] == "error"
        assert "Colab runtime connectionInfo missing url or token" in failed_attach["data"]["message"]
        assert server.deleted_runtimes == []

        def create_unusable_runtime(spec: dict[str, Any]) -> dict[str, Any]:
            record = create_runtime(spec)
            record["connectionInfo"] = {}
            return record

        monkeypatch.setattr(server, "create_runtime_record", create_unusable_runtime)
        failed_switch = call(
            cli, initial["id"], "switch_backend",
            target={"kind": "colab_new", "variant": "VARIANT_GPU", "accelerator": "T4",
                    "shape": "SHAPE_STANDARD"},
        )
        assert failed_switch["type"] == "error"
        assert "Stopped newly allocated Colab runtime runtimes/mock-3" in failed_switch["data"]["message"]
        assert server.deleted_runtimes == ["runtimes/mock-3"]
        assert set(server.runtimes) == {"mock-1", "mock-2"}
        assert cli.status()["backend"] == initial_backend
        run = cli.call("cell", "add", "--run", "--stdin", "--request-id", "check-value", source="kept")["run"]
        assert result_text(run) == "42"
    finally:
        server.close()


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
        cli.env.pop("TURBOBOOK_COLAB_EXPLORE", None)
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
        # Check the attached kernel through a saved cell. Explore would use a different kernel.
        r_after = cli.call(
            "cell",
            "add",
            "--run",
            "--stdin",
            "--request-id",
            "colab-after-restart",
            source="'colab_x' in globals()",
        )["run"]
        assert r_after["outcome"] == "succeeded", r_after
        assert result_text(r_after) == "False"
        blocked = cli.call(
            "eval", "--stdin", "--request-id", "colab-explore-closed", source="1", code=1,
        )["run"]
        assert "Colab Explore is disabled" in result_text(blocked)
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
