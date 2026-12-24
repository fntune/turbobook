"""Check session recovery, queue updates, and shutdown through the built CLI."""

import fcntl
import json
import os
import signal
import socket
import subprocess
from pathlib import Path
from typing import Any

from session_test import App, cli, result_text


def connect_socket(app: App, session: str) -> socket.socket:
    """Connect to the socket for a session in this test's runtime directory."""
    connection = socket.socket(socket.AF_UNIX)
    connection.settimeout(3)
    try:
        connection.connect(str(app.root / "sock" / f"{session}.sock"))
    except OSError:
        connection.close()
        raise
    return connection


def request(connection: socket.socket, command: str, **fields: Any) -> dict[str, Any]:
    """Send an editor or lifecycle request that the CLI does not expose directly."""
    message = {"version": 1, "actor": "test-editor", "request": {"command": command, **fields}}
    connection.sendall(json.dumps(message).encode() + b"\n")
    with connection.makefile("rb") as response:
        return json.loads(response.readline())


def find_session_pids(session: str) -> list[int]:
    """Return PIDs for the daemon process serving `session` without ps width truncation."""
    suffix = f" __serve {session}"
    proc_root = Path("/proc")
    if proc_root.is_dir():
        owners: list[int] = []
        for entry in proc_root.iterdir():
            if not entry.name.isdigit():
                continue
            try:
                raw = (entry / "cmdline").read_bytes()
            except OSError:
                continue
            args = [part.decode("utf-8", errors="replace") for part in raw.split(b"\0") if part]
            if len(args) >= 2 and args[-2] == "__serve" and args[-1] == session:
                owners.append(int(entry.name))
        return owners
    processes = subprocess.run(
        ["ps", "-axww", "-o", "pid=,command="], capture_output=True, text=True, check=True
    )
    return [
        int(line.split(None, 1)[0])
        for line in processes.stdout.splitlines()
        if line.rstrip().endswith(suffix)
    ]


def kill_session(app: App, session: str) -> None:
    """Stop the session without letting it run normal cleanup."""
    owners = find_session_pids(session)
    assert len(owners) == 1, owners
    os.kill(owners[0], signal.SIGKILL)
    app.wait_for(lambda: not app.call("session", "list", attach=False))


def test_native_recent_files_import_without_modifying_go_history(cli: App) -> None:
    state = cli.root / "state"
    state.mkdir()
    legacy = state / "recent.json"
    native = state / "native-recent.json"
    titled = cli.root / "go-titled.tb"
    path_only = cli.root / "go-path-only.tb"
    later = cli.root / "go-opened-later.tb"
    go_entries = [
        {"path": str(titled), "title": "Go notebook title", "openedAt": "2026-01-01T12:00:00Z"},
        {"path": 3, "title": "Invalid path"},
        {"path": str(path_only)},
    ]
    go_bytes = json.dumps(go_entries, indent=2).encode()
    legacy.write_bytes(go_bytes)
    blank_notebook = '{"version": 1, "cells": []}'

    cli.notebook.write_text(blank_notebook)
    cli.start()
    assert legacy.read_bytes() == go_bytes
    assert [row["path"] for row in json.loads(native.read_bytes())] == [
        str(cli.notebook), str(titled), str(path_only)
    ]

    go_entries.insert(0, {"path": str(later), "title": "Another Go title"})
    go_bytes = json.dumps(go_entries, indent=2).encode()
    legacy.write_bytes(go_bytes)
    first_native = cli.notebook
    cli.notebook = titled
    titled.write_text(blank_notebook)
    cli.start()
    assert legacy.read_bytes() == go_bytes
    assert [row["path"] for row in json.loads(native.read_bytes())] == [
        str(titled), str(first_native), str(path_only)
    ]


def test_unreadable_legacy_recent_files_can_be_imported_later(cli: App) -> None:
    state = cli.root / "state"
    state.mkdir()
    legacy = state / "recent.json"
    native = state / "native-recent.json"
    legacy.mkdir()
    blank_notebook = '{"version": 1, "cells": []}'
    cli.notebook.write_text(blank_notebook)
    cli.start()
    assert not native.exists()

    legacy.rmdir()
    imported_path = str(cli.notebook)
    old_history = json.dumps([{"path": imported_path, "title": "Restored history"}])
    legacy.write_text(old_history)
    cli.notebook = cli.root / "next.tb"
    cli.notebook.write_text(blank_notebook)
    cli.start()
    assert [row["path"] for row in json.loads(native.read_bytes())] == [
        str(cli.notebook), imported_path
    ]
    assert legacy.read_text() == old_history


def test_recovered_draft_retains_its_base_after_another_client_edits(cli: App) -> None:
    session = cli.start()["id"]
    base = "a = 1\nb = 1\n"
    draft_source = "a = 2\nb = 1\n"
    published_source = "a = 1\nb = 2\n"
    cell = cli.call("cell", "add", "--stdin", source=base)
    with connect_socket(cli, session) as attachment:
        assert request(attachment, "attach")["type"] == "ok"
        with connect_socket(cli, session) as connection:
            assert request(connection, "draft", draft={
                "cell": cell["id"], "base_revision": cell["revision"],
                "base": base, "source": draft_source,
            })["type"] == "ok"
        cli.call("cell", "edit", cell["id"], "--revision", str(cell["revision"]),
                 "--stdin", source=published_source)
        kill_session(cli, session)

    cli.start()
    restored = cli.call("recover", "restore")
    assert restored["cells"][0]["source"] == published_source
    draft, = restored["recovered_drafts"]
    assert draft["base"] == base
    assert draft["source"] == draft_source
    assert draft["base_revision"] != restored["cells"][0]["revision"]
    rejected = cli.call("cell", "edit", draft["cell"], "--revision", str(draft["base_revision"]),
                        "--stdin", source=draft["source"], code=2)
    assert rejected["code"] == "conflict"
    assert cli.call("cell", "get", cell["id"])["source"] == published_source


def test_failed_recovery_write_leaves_add_and_run_safe_to_retry(cli: App) -> None:
    cli.start()
    recovery = cli.root / "state" / "recovery"
    original = recovery.with_name("offline")
    recovery.rename(original)
    recovery.write_text("Force a write error even when the test runs as root.\n")
    add = ("cell", "add", "--stdin", "--run", "--request-id", "only-once")
    source = "print('once')"
    try:
        rejected = cli.call(*add, source=source, code=2)
        assert rejected["code"] == "session_error"
        assert cli.call("cell", "list")["cells"] == []
        assert cli.call("run", "list") == []
    finally:
        recovery.unlink()
        original.rename(recovery)

    accepted = cli.call(*add, source=source)["run"]
    repeated = cli.call(*add, source=source)["run"]
    assert accepted["id"] == repeated["id"]
    assert result_text(accepted) == "once\n"
    assert [cell["id"] for cell in cli.call("cell", "list")["cells"]] == [accepted["cell"]]
    assert [run["id"] for run in cli.call("run", "list")] == [accepted["id"]]


def test_save_as_preserves_recovery_for_a_destination_without_a_saved_file(cli: App) -> None:
    destination = App(cli.root)
    destination.notebook = cli.root / "recover-me.tb"
    previous = destination.start()
    unsaved = destination.call("cell", "add", "--stdin", source="recover me")
    kill_session(destination, previous["id"])
    assert not destination.notebook.exists()

    cli.start()
    cli.call("cell", "add", "--stdin", source="other notebook")
    rejected = cli.call("save", "--revision", str(cli.status()["revision"]),
                        "--path", str(destination.notebook), code=2)
    assert rejected["code"] == "conflict"
    assert not destination.notebook.exists()
    assert destination.start()["recovery_available"]
    restored = destination.call("recover", "restore")["cells"]
    assert [(cell["id"], cell["source"]) for cell in restored] == [(unsaved["id"], "recover me")]


def test_paused_queue_offers_the_latest_cell_revision(cli: App) -> None:
    cli.start()
    cell = cli.call("cell", "add", "--stdin", source="1")
    cli.call("cell", "add", "--run", "--stdin", "--detach", "--request-id", "block", source="""
from pathlib import Path
import time
release = Path('release')
deadline = time.monotonic() + 10
while not release.exists() and time.monotonic() < deadline:
    time.sleep(0.025)
""")
    queued = cli.call("cell", "run", cell["id"], "--revision", str(cell["revision"]),
                      "--detach", "--request-id", "queued")
    second = cli.call("cell", "edit", cell["id"], "--revision", str(cell["revision"]),
                      "--stdin", source="2")
    (cli.root / "release").touch()
    pause = cli.wait_for(lambda: cli.call("queue")["pause"])
    assert pause["reason"] == "source_changed"
    assert pause["current_revision"] == second["revision"]

    latest = cli.call("cell", "edit", cell["id"], "--revision", str(second["revision"]),
                      "--stdin", source="3")
    refreshed = cli.call("queue")["pause"]
    assert refreshed["run"] == queued["id"]
    assert refreshed["current_revision"] == latest["revision"]
    cli.call("run", "resolve", refreshed["id"], "current", "--revision", str(refreshed["current_revision"]))
    finished = cli.call("run", "wait", queued["id"])["run"]
    assert result_text(finished) == "3"


def test_stop_unpublishes_session_even_while_registry_is_busy(cli: App) -> None:
    session = cli.start()["id"]
    socket_path = cli.root / "sock" / f"{session}.sock"
    with (cli.root / "sock" / "registry.lock").open("rb") as registry:
        fcntl.flock(registry, fcntl.LOCK_EX)
        with connect_socket(cli, session) as connection:
            assert request(connection, "stop", force=True)["type"] == "ok"
        assert not socket_path.exists()

    assert cli.start()["id"] != session


def test_incremental_recovery_ignores_an_incomplete_tail(cli: App) -> None:
    # A source edit on a saved cell must not write its captured output to the log.
    source = "x = 1"
    large_text = "z" * (1 << 20)
    cell = {"id": "large", "type": "code", "source": source,
            "outputs": [{"type": "stream", "text": large_text}], "meta": {}}
    cli.notebook.write_text(json.dumps({"version": 1, "metadata": {}, "cells": [cell]}))
    session = cli.start()["id"]
    cli.call("cell", "edit", "large", "--revision", "1", "--stdin", source="x = 2")
    with connect_socket(cli, session) as attachment:
        assert request(attachment, "attach")["type"] == "ok"
        with connect_socket(cli, session) as connection:
            assert request(connection, "draft", draft={
                "cell": "large", "base_revision": 2, "base": "x = 2", "source": "x = 42",
            })["type"] == "ok"
        log, = (cli.root / "state" / "recovery").iterdir()
        assert log.stat().st_size < 4096
        kill_session(cli, session)
    with log.open("ab") as handle:
        handle.write(b'{"draft":{"actor":')
    assert cli.start()["recovery_available"]
    restored = cli.call("recover", "restore")
    assert restored["cells"][0]["outputs"][0]["text"] == large_text
    assert restored["cells"][0]["source"] == "x = 2"
    assert restored["recovered_drafts"][0]["source"] == "x = 42"


def test_missing_output_owners_match_get_errors(cli: App) -> None:
    cli.start()
    for group in ("cell", "run"):
        for command, args in (("get", []), ("table", []), ("export", [str(cli.root / "missing.png")])):
            error = cli.call(group, command, "missing", *args, code=2)
            assert error["code"] == "not_found"
    assert not (cli.root / "missing.png").exists()


def test_persisted_result_names_the_submitter_after_reopen(cli: App) -> None:
    cli.start()
    cell = cli.call("cell", "add", "--stdin", source="42")
    run = cli.call("--actor", "agent-reviewer", "cell", "run", cell["id"],
                   "--revision", "1", "--request-id", "attribution")["run"]
    cli.call("save", "--revision", str(cli.status()["revision"]))
    cli.call("session", "stop")
    cli.start()
    restored = cli.call("cell", "get", cell["id"])
    assert restored["previous_session"]
    assert restored["result_revision"] == run["revision"]
    assert restored["result_actor"] == {"kind": "cli", "id": "agent-reviewer"}


def test_external_file_change_preserves_unknown_run_id(cli: App) -> None:
    cli.notebook.write_text(json.dumps({"version": 1, "metadata": {}, "cells": []}))
    session = cli.start()["id"]
    run = cli.call("cell", "add", "--run", "--stdin", "--detach", "--request-id", "uncertain",
                   source="from pathlib import Path\nimport time\nPath('started').touch()\ntime.sleep(30)")
    cli.wait_for(lambda: (cli.root / "started").exists())
    kill_session(cli, session)
    cli.notebook.write_text(json.dumps({"version": 1, "metadata": {"external": True}, "cells": []}))
    state = cli.start()
    assert run["id"] in state["unknown_runs"]
    assert cli.call("recover", "restore", code=2)["code"] == "session_error"
    cli.call("recover", "discard")


def test_worker_loss_stays_unknown_if_the_idle_session_also_crashes(cli: App) -> None:
    session = cli.start()["id"]
    run = cli.call("cell", "add", "--run", "--stdin", "--detach", "--request-id", "lost-worker",
                   source="import os\nos._exit(3)")
    cli.wait_for(lambda: cli.status()["pause"])
    assert run["id"] in cli.status()["unknown_runs"]
    kill_session(cli, session)
    reopened = cli.start()
    assert reopened["recovery_available"]
    assert run["id"] in reopened["unknown_runs"]
    assert cli.call("recover", "restore")["active"] is None


def test_save_as_overwrite_replaces_existing_file_but_still_protects_open_and_recovery(cli: App) -> None:
    # Prepare a destination with pending recovery before starting other sessions.
    rec = App(cli.root)
    rec.notebook = cli.root / "has-recovery.tb"
    rec_session = rec.start()["id"]
    rec.call("cell", "add", "--stdin", source="unsaved")
    kill_session(rec, rec_session)

    cli.start()
    cli.call("cell", "add", "--stdin", source="new_value = 1")
    existing = cli.root / "existing.tb"
    existing.write_text(json.dumps({"version": 1, "metadata": {}, "cells": []}))

    # Without --overwrite, Save As refuses with destination_exists.
    refused = cli.call("save", "--revision", str(cli.status()["revision"]), "--path", str(existing), code=2)
    assert refused["code"] == "conflict"
    assert refused["cause"] == "destination_exists"

    # With --overwrite, Save As atomically replaces the existing file.
    saved = cli.call("save", "--revision", str(cli.status()["revision"]), "--path", str(existing), "--overwrite")
    assert saved["path"] == str(existing)
    on_disk = json.loads(existing.read_text())
    assert [cell["source"] for cell in on_disk["cells"]] == ["new_value = 1"]

    # Even with --overwrite, destination open in another session is refused.
    other = App(cli.root)
    other.notebook = cli.root / "open-elsewhere.tb"
    other.start()
    existing_rev = cli.call("--notebook", str(existing), "session", "status", attach=False)["revision"]
    refused_open = cli.call(
        "--notebook", str(existing), "save", "--revision", str(existing_rev),
        "--path", str(other.notebook), "--overwrite", code=2, attach=False,
    )
    assert refused_open["code"] == "conflict"
    assert refused_open["cause"] == "destination_open"

    # Even with --overwrite, destination with pending recovery is refused.
    refused_rec = cli.call(
        "--notebook", str(existing), "save", "--revision", str(existing_rev),
        "--path", str(rec.notebook), "--overwrite", code=2, attach=False,
    )
    assert refused_rec["code"] == "conflict"
    assert refused_rec["cause"] == "destination_recovery"


def test_recovery_replays_clear_outputs_move_and_set_type(cli: App) -> None:
    session = cli.start()["id"]
    c1 = cli.call("cell", "add", "--stdin", source="10")
    c2 = cli.call("cell", "add", "--stdin", source="20")
    cli.call("cell", "run", c1["id"], "--revision", "1", "--request-id", "r1")
    cli.call("cell", "run", c2["id"], "--revision", "1", "--request-id", "r2")
    cli.call("save", "--revision", str(cli.status()["revision"]))

    cli.call("cell", "clear", c1["id"])
    cli.call("cell", "move", c2["id"], "--revision", "1", "--up")
    cli.call("cell", "set-type", c1["id"], "--revision", "1", "markdown")
    kill_session(cli, session)

    reopened = cli.start()
    assert reopened["recovery_available"]
    restored = cli.call("recover", "restore")
    assert [c["id"] for c in restored["cells"]] == [c2["id"], c1["id"]]
    assert restored["cells"][0]["outputs"][0]["text"] == "20"
    assert restored["cells"][1]["type"] == "markdown"
    assert restored["cells"][1]["outputs"] == []
    assert restored["cells"][1]["revision"] == 2
