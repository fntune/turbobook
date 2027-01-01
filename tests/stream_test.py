"""Check the subscription and output protocol against the session process."""

import base64
import json
import os
import select
import socket
import subprocess
import sys
import time
from typing import Any, BinaryIO

from regression_test import connect_socket
from session_test import App, BINARY, PNG, REPO, cli


def send(
    connection: socket.socket, command: str, *, version: int = 1, **fields: Any
) -> None:
    message = {
        "version": version,
        "actor": "test-editor",
        "request": {"command": command, **fields},
    }
    connection.sendall(json.dumps(message).encode() + b"\n")


def frame(stream: BinaryIO) -> dict[str, Any]:
    line = stream.readline()
    assert line, "session closed before sending a frame"
    return json.loads(line)


def call(app: App, session: str, command: str, **fields: Any) -> dict[str, Any]:
    with connect_socket(app, session) as connection, connection.makefile("rb") as stream:
        send(connection, command, **fields)
        return frame(stream)


def run_from_zed(app: App, cell: str) -> dict[str, Any]:
    completed = zed_task(app, "--cell", cell, "--json")
    assert completed.returncode == 0, completed.stdout
    return json.loads(completed.stdout)["data"]["run"]


def zed_task(
    app: App, *args: str, selection: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    env = {
        key: value for key, value in app.env.items()
        if key not in ("TURBOBOOK_TASK_CELL", "TURBOBOOK_TASK_CELL_NUMBER")
    }
    if selection is not None:
        env.update(selection)
    return subprocess.run(
        [
            sys.executable, str(REPO / "integrations/zed/run_cell.py"), "--binary", str(BINARY),
            "--notebook", str(app.notebook), *args,
        ],
        env=env,
        capture_output=True,
        check=False,
        text=True,
        timeout=12,
    )


def test_cell_acknowledgements_refer_to_the_session_stream(cli: App) -> None:
    session = cli.start()["id"]
    with connect_socket(cli, session) as stream_socket, stream_socket.makefile("rb") as stream:
        send(stream_socket, "subscribe", version=2, after=None)
        before = frame(stream)["data"]["cursor"]
        added = call(cli, session, "submit_cell", submission={
            "kind": "add", "source": "10", "index": None, "run": None,
        })
        assert added["type"] == "accepted_cell"
        accepted = added["data"]
        assert accepted["cursor"] == frame(stream)["data"]["cursor"]
        assert accepted["revision"] == 1
        assert accepted["source"] == "10"
        cell = accepted["id"]

        edited = call(cli, session, "submit_cell", submission={
            "kind": "edit", "cell": cell, "revision": 1, "source": "11", "run": None,
        })
        assert edited["type"] == "accepted_cell"
        accepted = edited["data"]
        assert accepted["cursor"] == frame(stream)["data"]["cursor"]
        assert accepted["revision"] == 2
        assert accepted["source"] == "11"

    assert call(cli, session, "delete", cell=cell, revision=2)["type"] == "ok"
    large = call(cli, session, "add", source="x" * (4 * 1024 * 1024 + 1), index=None, run=None)
    assert call(cli, session, "delete", cell=large["data"]["id"], revision=1)["type"] == "ok"
    with connect_socket(cli, session) as stream_socket, stream_socket.makefile("rb") as stream:
        send(stream_socket, "subscribe", version=2, after=before)
        replacement = frame(stream)
        assert replacement["type"] == "projection"
        assert replacement["data"]["cells"] == []
        assert replacement["data"]["cursor"]["sequence"] > accepted["cursor"]["sequence"]


def test_projection_orders_cell_and_run_updates_and_resumes(cli: App) -> None:
    session = cli.start()["id"]
    with connect_socket(cli, session) as editor, editor.makefile("rb") as editor_stream:
        send(editor, "attach_as", kind="mac")
        assert frame(editor_stream)["type"] == "ok"
        with connect_socket(cli, session) as subscription, subscription.makefile("rb") as stream:
            send(subscription, "subscribe", version=2, after=None)
            initial = frame(stream)
            assert initial["type"] == "projection"
            projection = initial["data"]
            cursor = projection["cursor"]
            assert cursor["session"] == session
            assert projection["state"]["editor_count"] == 1
            assert projection["cells"] == projection["runs"] == []

            queued = call(
                cli, session, "add", source="import sys\n_ = sys.stdout.write('héllo\\n')",
                index=None, run="first",
            )
            assert queued["type"] == "run"
            expected = ("cell_added", "run_queued", "notebook_saved", "run_started", "run_output", "run_finished")
            for kind in expected:
                update = frame(stream)
                assert update["type"] == "change"
                change = update["data"]
                assert change["kind"] == kind
                assert change["actor"] == {"id": "test-editor", "kind": "mac"}
                assert change["cursor"]["sequence"] == cursor["sequence"] + 1
                cursor = change["cursor"]
                if kind in ("cell_added", "run_finished"):
                    assert change["cell"]["kind"] == "upsert"
                    assert change["cell"]["index"] == 0
                    assert change["cell"]["cell"]["id"] == queued["data"]["cell"]
                if kind == "run_output":
                    assert change["state"] is None
                    assert change["run"] == {
                        "kind": "output",
                        "id": queued["data"]["id"],
                        "outputs": {"owner": {"kind": "run", "id": queued["data"]["id"]}, "count": 1},
                    }

        legacy = call(cli, session, "events", after=0)
        assert legacy["type"] == "events"
        legacy_output = next(event for event in legacy["data"] if event["kind"] == "run_output")
        assert legacy_output["output"]["text"] == "héllo\n"

        cell = cli.call("cell", "get", queued["data"]["cell"])
        cli.call("cell", "edit", cell["id"], "--revision", str(cell["revision"]), "--stdin", source="2")
        with connect_socket(cli, session) as subscription, subscription.makefile("rb") as stream:
            send(subscription, "subscribe", version=2, after=cursor)
            assert frame(stream) == {"type": "resumed", "data": cursor}
            edited = frame(stream)["data"]
            assert edited["kind"] == "cell_edited"
            assert edited["cursor"]["sequence"] == cursor["sequence"] + 1
            assert edited["cell"]["cell"]["source"] == "2"
            assert edited["cell"]["cell"]["revision"] == cell["revision"] + 1

    with connect_socket(cli, session) as subscription, subscription.makefile("rb") as stream:
        send(subscription, "subscribe", version=2, after={**cursor, "session": "other-session"})
        initial = frame(stream)
        assert initial["type"] == "projection"
        projection = initial["data"]
        assert projection["cursor"]["session"] == session
        assert projection["runs"][0]["actor"] == {"id": "test-editor", "kind": "mac"}


def test_saved_output_uses_bounded_chunks_and_old_references_expire(cli: App) -> None:
    table = {"columns": ["label"], "rows": [["界"]]}
    output = {
        "type": "execute_result",
        "data": {
            "text/plain": "界😀" * 22_000,
            "image/png": PNG,
            "application/vnd.turbobook.table+json": json.dumps(table),
        },
    }
    cli.notebook.write_text(
        json.dumps({"version": 1, "cells": [
            {"id": "saved", "type": "code", "source": "42", "outputs": [output], "meta": {}},
        ]}),
        encoding="utf-8",
    )
    session = cli.start()["id"]
    with connect_socket(cli, session) as subscription, subscription.makefile("rb") as stream:
        send(subscription, "subscribe", version=2, after=None)
        projection = frame(stream)
        assert projection["type"] == "projection"
        cell = projection["data"]["cells"][0]
        assert cell["previous_session"]
        assert cell["outputs"]["count"] == 1
        assert output["data"]["image/png"] not in json.dumps(projection)
        owner = cell["outputs"]["owner"]

    lookup = call(cli, session, "output_range", target={"kind": "cell", "id": "saved"})
    assert lookup == {"type": "output_range", "data": cell["outputs"]}
    error = call(cli, session, "fetch_output", owner=owner, index=0, offset=2**40)
    assert error["data"]["code"] == "invalid"

    received = bytearray()
    chunks = 0
    while True:
        reply = call(cli, session, "fetch_output", owner=owner, index=0, offset=len(received))
        assert reply["type"] == "output_chunk"
        chunk = reply["data"]
        assert chunk["offset"] == len(received)
        piece = base64.b64decode(chunk["data"], validate=True)
        assert 0 < len(piece) <= 65_536
        received.extend(piece)
        chunks += 1
        if len(received) == chunk["total"]:
            break
        assert len(received) < chunk["total"]
    assert chunks == 3
    assert json.loads(received) == output
    assert cli.call("cell", "table", "saved") == table

    cli.call("cell", "run", "saved", "--revision", str(cell["revision"]), "--request-id", "rerun")
    error = call(cli, session, "fetch_output", owner=owner, index=0, offset=0)
    assert error["type"] == "error"
    assert error["data"]["code"] == "not_found"


def test_unread_stream_does_not_block_execution_and_reloads_after_a_gap(cli: App) -> None:
    session = cli.start()["id"]
    with connect_socket(cli, session) as slow, slow.makefile("rb") as stream:
        slow.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 1024)
        send(slow, "subscribe", version=2, after=None)
        initial = frame(stream)["data"]["cursor"]
        result = cli.call(
            "eval", "--stdin", "--request-id", "flood",
            source="import sys\nfor _ in range(1500):\n    sys.stdout.write('x')\n",
        )
        assert result["run"]["outcome"] == "succeeded"
        assert len(result["run"]["outputs"]) == 1500
        current = cli.status()["event"]
        assert current - initial["sequence"] > 512
        resumed = initial["sequence"]
        reloaded = False
        while resumed < current:
            update = frame(stream)
            sequence = update["data"]["cursor"]["sequence"]
            if update["type"] == "projection":
                reloaded = True
            else:
                assert update["type"] == "change"
                assert sequence == resumed + 1
            resumed = sequence
        assert reloaded

    with connect_socket(cli, session) as subscription, subscription.makefile("rb") as stream:
        send(subscription, "subscribe", version=2, after=initial)
        update = frame(stream)
        assert update["type"] == "projection"
        assert update["data"]["cursor"]["sequence"] == current
        assert update["data"]["runs"][0]["outputs"]["count"] == 1500


def test_host_commands_run_a_small_cell_next_to_65_mib_saved_output(cli: App) -> None:
    with cli.notebook.open("wb") as notebook:
        notebook.write(b'{"version":1,"cells":[{"id":"large","type":"code","source":"1",'
                       b'"meta":{},"outputs":[{"type":"execute_result","text":"')
        block = b"x" * (1024 * 1024)
        for _ in range(65):
            notebook.write(block)
        notebook.write(b'"}]},{"id":"small","type":"code","source":"40 + 2",'
                       b'"meta":{},"outputs":[]}]}')
    started = cli.call("session", "start", str(cli.notebook), "--metadata", "--python", sys.executable, attach=False)
    session = started["id"]
    try:
        metadata = cli.call("session", "status", "--metadata")
        assert len(json.dumps(metadata)) < 2048
        assert metadata["cells"][0]["outputs"]["count"] == 1
        metadata_with_previews = cli.call("session", "status", "--metadata", "--previews")
        assert metadata_with_previews["cells"][0]["preview"] == [{"kind": "reference", "text": "x" * 4096}]
        assert "preview" not in metadata_with_previews["cells"][1]
        assert len(json.dumps(metadata_with_previews)) < 6144
        assert cli.call("cell", "get", "small", "--metadata") == {
            "session": session, "id": "small", "revision": 1,
        }
        assert cli.call("cell", "get", "small")["outputs"] == []
        submitted = cli.call("cell", "run", "small", "--revision", "1", "--request-id", "vscode", "--metadata")
        run = submitted["run"]
        assert run["outcome"] == "succeeded"
        assert run["outputs"]["count"] == 1
        preview = cli.call("run", "preview", run["id"])
        assert preview["outputs"][0]["output"]["text"] == "42"
        assert cli.call("cell", "run", "small", "--revision", "1", "--request-id", "vscode")["run"]["id"] == run["id"]

        zed_run = run_from_zed(cli, "small")
        assert zed_run["actor"] == "zed"
        assert zed_run["outputs"][0]["text"] == "42"
    finally:
        cli.call("session", "stop", "--session", session, "--force", attach=False)


def test_notebook_preview_bounds_items_per_cell_and_for_the_notebook(cli: App) -> None:
    cli.notebook.write_text(json.dumps({
        "version": 1,
        "cells": [
            {
                "id": f"cell-{index}",
                "type": "code",
                "source": "1",
                "meta": {},
                "outputs": [{"type": "execute_result", "text": str(value)} for value in range(10)],
            }
            for index in range(9)
        ],
    }))
    cli.start()
    cells = cli.call("session", "status", "--metadata", "--previews")["cells"]
    assert [cell["outputs"]["count"] for cell in cells] == [10] * 9
    assert [len(cell.get("preview", [])) for cell in cells] == [8] * 8 + [0]
    assert [item["output"]["text"] for item in cells[0]["preview"]] == list(map(str, range(8)))


def test_zed_uses_explicit_selection_and_displays_outputs_in_order(cli: App) -> None:
    cli.notebook.write_text(json.dumps({
        "version": 1,
        "cells": [
            {
                "id": "first",
                "type": "code",
                "source": (
                    "import sys\n"
                    "sys.stdout.write('first-out')\n"
                    "sys.stderr.write('second-err')\n"
                    "display('third-result')\n"
                    "raise ValueError('fourth-error')"
                ),
                "outputs": [],
                "meta": {},
            },
            {"id": "1", "type": "code", "source": "42", "outputs": [], "meta": {}},
        ],
    }))
    cli.start()
    unspecified = zed_task(cli)
    assert unspecified.returncode == 2
    assert unspecified.stderr == "Turbobook: Set a cell ID or cell number.\n"
    assert cli.call("run", "list") == []

    failed = zed_task(cli, "--cell-number", "1")
    assert failed.returncode == 1
    assert failed.stderr == ""
    assert failed.stdout.splitlines() == [
        "Standard output", "first-out",
        "Standard error", "second-err",
        "Result", "'third-result'",
        "Python error", "ValueError: fourth-error",
        "Turbobook: Run failed.",
    ]
    assert cli.status()["pause"] is None

    numbered = zed_task(cli, selection={"TURBOBOOK_TASK_CELL_NUMBER": "2"})
    assert numbered.returncode == 0
    assert numbered.stdout == "Result\n42\nTurbobook: Run completed.\n"
    exact = run_from_zed(cli, "1")
    assert exact["cell"] == "1"
    assert exact["outcome"] == "succeeded"
    assert exact["outputs"][0]["text"] == "42"
    exact_env = zed_task(cli, "--json", selection={"TURBOBOOK_TASK_CELL": "1"})
    assert exact_env.returncode == 0
    assert json.loads(exact_env.stdout)["data"]["run"]["cell"] == "1"

    missing = zed_task(cli, "--cell-number", "3")
    assert missing.returncode == 2
    assert missing.stdout == ""
    assert missing.stderr == "Turbobook: No cell matches the selection. Check the cell number or ID in Turbobook.\n"
    json_error = zed_task(cli, "--cell-number", "3", "--json")
    assert json_error.returncode == 2
    assert json.loads(json_error.stdout)["data"]["code"] == "not_found"
    no_cli = zed_task(cli, "--cell-number", "1", "--binary", str(cli.root / "missing-executable"))
    assert no_cli.returncode == 4
    assert no_cli.stdout == ""
    assert no_cli.stderr == "Turbobook: Turbobook CLI not found. Check TURBOBOOK_TASK_BINARY.\n"


def test_run_preview_limits_large_images_and_output_count(cli: App) -> None:
    cli.start()
    source = """
import random, struct, sys, zlib

def chunk(tag: bytes, data: bytes) -> bytes:
    return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data))

class Plot:
    def __repr__(self) -> str:
        return "large image"

    def _repr_png_(self) -> bytes:
        rng = random.Random(7)
        rows = b"".join(b"\\x00" + rng.randbytes(768) for _ in range(256))
        header = struct.pack(">IIBBBBB", 256, 256, 8, 2, 0, 0, 0)
        return b"\\x89PNG\\r\\n\\x1a\\n" + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b"")

display(Plot())
for _ in range(9):
    sys.stdout.write("x")
"""
    cell = cli.call("cell", "add", "--stdin", source=source)
    result = cli.call("cell", "run", cell["id"], "--revision", "1", "--request-id", "rich", "--metadata")
    run = result["run"]
    assert run["outputs"]["count"] == 10
    preview = cli.call("run", "preview", run["id"])
    assert preview["count"] == 10
    assert len(preview["outputs"]) == 8
    assert preview["outputs"][0] == {"kind": "reference", "text": "large image"}
    assert preview["outputs"][1]["output"]["text"] == "x"
    assert len(json.dumps(preview)) < 2048
    zed_run = run_from_zed(cli, cell["id"])
    assert zed_run["output_count"] == 10
    assert zed_run["preview_limited"]
    assert len(zed_run["outputs"]) == 8
    assert zed_run["outputs"][0]["text"] == "large image\nOpen Turbobook to view the full output."


def test_push_stream_watch_cell_move_and_removed_poll_variants(cli: App) -> None:
    session = cli.start()["id"]
    c1 = cli.call("cell", "add", "--stdin", source="1")["id"]
    c2 = cli.call("cell", "add", "--stdin", source="2")["id"]

    # Subscribe receives cell_moved delta cleanly.
    with connect_socket(cli, session) as sub, sub.makefile("rb") as stream:
        send(sub, "subscribe", version=2, after=None)
        initial = frame(stream)
        assert initial["type"] == "projection"
        cli.call("cell", "move", c2, "--revision", "1", "--up")
        moved = frame(stream)
        assert moved["type"] == "change"
        assert moved["data"]["kind"] == "cell_moved"
        assert moved["data"]["cell"] == {"kind": "move", "id": c2, "index": 0}

    # Removed unused v1 poll variants are no longer accepted.
    for removed in ("snapshot_if_changed", "wait_state", "wait_run_state"):
        with connect_socket(cli, session) as conn, conn.makefile("rb") as stream:
            payload = {"event": 0} if removed == "snapshot_if_changed" else {"id": "x"}
            send(conn, removed, **payload)
            assert stream.readline() == b""

    # `turbobook watch` streams events live over a persistent subscription.
    watcher = subprocess.Popen(
        [str(BINARY), "--notebook", str(cli.notebook), "watch", "--after", str(cli.status()["event"])],
        cwd=cli.root,
        env=cli.env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        bufsize=0,
    )
    try:
        cli.call("eval", "--stdin", "--request-id", "watch-run", source="40 + 2")
        assert watcher.stdout is not None
        fd = watcher.stdout.fileno()
        buf = bytearray()
        seen = []
        deadline = time.monotonic() + 10.0
        for _ in range(10):
            while b"\n" not in buf:
                remaining = deadline - time.monotonic()
                assert remaining > 0 and select.select([fd], [], [], remaining)[0], (
                    f"watcher timed out after {seen}"
                )
                chunk = os.read(fd, 4096)
                assert chunk, f"watcher closed early after {seen}"
                buf.extend(chunk)
            nl = buf.index(b"\n")
            line = bytes(buf[:nl]).decode("utf-8")
            del buf[: nl + 1]
            event = json.loads(line)
            assert event["version"] == 1
            assert event["type"] == "event"
            seen.append(event["data"]["kind"])
            if event["data"]["kind"] == "run_finished":
                break
        assert "run_queued" in seen and "run_finished" in seen
    finally:
        watcher.terminate()
        watcher.wait(timeout=5)

    # Push-based wait completes consecutive fast runs without polling stalls.
    start = time.monotonic()
    for i in range(5):
        res = cli.call("eval", "--stdin", "--request-id", f"fast-{i}", source=f"{i} + 1")
        assert res["run"]["outcome"] == "succeeded"
    assert time.monotonic() - start < 10.0
