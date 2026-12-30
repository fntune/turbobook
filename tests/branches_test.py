"""Run notebook branching against the real session server and Python worker."""

import os
import signal
from typing import Any
from uuid import uuid4

import pytest

import session_test
from regression_test import connect_socket, find_session_pids
from session_test import App, result_text
from stream_test import call, frame, send

cli = session_test.cli


def submit(book: App, source: str, *, detach: bool = False) -> dict[str, Any]:
    args = ["cell", "add", "--stdin", "--run", "--request-id", uuid4().hex]
    if detach:
        args.append("--detach")
    data = book.call(*args, source=source)
    return data if detach else data["run"]


def fork(book: App, checkpoint: str, name: str) -> tuple[App, str]:
    data = book.call("branch", "create", checkpoint, name)["opened"]
    assert data["available"], data
    child = App(book.root)
    child.env = book.env
    child.notebook = book.root / data["path"]
    assert child.notebook != book.notebook
    assert child.call("branch", "list")["current"] == data["id"]
    return child, data["id"]


def test_catalog_updates_reach_parent_and_sibling_without_a_notebook_edit(cli: App) -> None:
    parent = cli.start()["id"]
    submit(cli, "score = 4")
    with connect_socket(cli, parent) as listener, listener.makefile("rb") as stream:
        send(listener, "subscribe", version=2, after=None)
        before = frame(stream)["data"]
        point = cli.call("checkpoint", "create", "score")["checkpoints"][0]
        changed = frame(stream)["data"]
        assert changed["kind"] == "branch_catalog_changed"
        assert changed["state"] is None and changed["cell"] is None and changed["run"] is None
        child, child_id = fork(cli, point["id"], "First")
        assert frame(stream)["data"]["kind"] == "branch_catalog_changed"
        child_session = child.status()["id"]
        with connect_socket(child, child_session) as sibling, sibling.makefile("rb") as other:
            send(sibling, "subscribe", version=2, after=None)
            assert frame(other)["type"] == "projection"
            _, disposable = fork(cli, point["id"], "Second")
            assert frame(stream)["data"]["kind"] == "branch_catalog_changed"
            assert frame(other)["data"]["kind"] == "branch_catalog_changed"
            assert len(child.call("branch", "list")["branches"]) == 3
            cli.call("branch", "delete", disposable, "--confirm")
            assert frame(stream)["data"]["kind"] == "branch_catalog_changed"
            assert frame(other)["data"]["kind"] == "branch_catalog_changed"
            assert [b["id"] for b in child.call("branch", "list")["branches"]] == [
                point["branch"], child_id,
            ]
            cli.call("branch", "compare", child_id)
            cli.call("branch", "list")
            current = cli.status()
            assert current["event"] == before["cursor"]["sequence"] + 4
            assert current["revision"] == before["state"]["revision"]


def test_training_example_branches_without_retraining(cli: App) -> None:
    example = cli.call("example", "checkpoints", attach=False)
    cli.notebook = cli.root / example["path"]
    cli.start()
    cli.call("checkpoint", "mark", "training", "history")
    run = cli.call("cell", "run", "training", "--revision", "1", "--request-id", "train")["run"]
    point, = cli.call("checkpoint", "list")["checkpoints"]
    assert point["run"] == run["id"]
    first, _ = fork(cli, point["id"], "Minimum loss")
    other, _ = fork(cli, point["id"], "Near minimum")
    source = 'loss = history["val_loss"]\nbest = 1 + loss.index(min(loss))\n(best, min(loss))'
    assert result_text(submit(first, source)) == "(6, 0.34)"
    submit(first, 'history["val_loss"].clear()')
    earlier = (
        'loss = history["val_loss"]\n'
        "next(epoch for epoch, value in enumerate(loss, 1) if value <= min(loss) + 0.05)"
    )
    assert result_text(submit(other, earlier)) == "5"
    assert len(cli.status()["cells"]) == 2
    assert result_text(submit(cli, 'len(history["val_loss"])')) == "10"
    assert [r["id"] for r in cli.call("run", "history", "--cell", "training")["executions"]] == [run["id"]]


def test_marked_siblings_nested_and_close(cli: App) -> None:
    cli.start()
    original = cli.call("cell", "add", "--stdin", source="total = 30\ntotal")
    cli.call("checkpoint", "mark", original["id"], "total")
    run = cli.call("cell", "run", original["id"], "--revision", "1", "--request-id", "train")["run"]
    saved = cli.call("checkpoint", "list")["checkpoints"][0]
    assert saved["run"] == run["id"]
    assert result_text(submit(cli, "total += 100\ntotal")) == "130"
    a, first = fork(cli, saved["id"], "First")
    b, second = fork(cli, saved["id"], "Second")
    assert result_text(submit(a, "total")) == result_text(submit(b, "total")) == "30"
    assert result_text(submit(a, "total += 5\ntotal")) == "35"
    assert result_text(submit(b, "total += 10\ntotal")) == "40"
    assert result_text(submit(cli, "total")) == "130"
    child_point = a.call("checkpoint", "create", "total")["checkpoints"][-1]
    nested, nested_id = fork(a, child_point["id"], "Nested")
    cli.call("branch", "close", first)
    assert result_text(submit(nested, "total")) == "35"
    cli.call("branch", "open", first)
    assert result_text(submit(a, "total")) == "35"
    assert [row["id"] for row in a.call("run", "history")["executions"]] != [run["id"]]
    assert a.call("run", "history", "--cell", original["id"])["executions"] == []
    a.call("branch", "close", nested_id)
    a.call("branch", "delete", nested_id, "--confirm")
    cli.call("branch", "close", second)
    assert b.notebook.exists()
    assert "branches" not in cli.notebook.read_text()


def test_read_only_context_and_review(cli: App) -> None:
    cli.start()
    original = submit(cli, "total = 30\ntotal")
    point = cli.call("checkpoint", "create", "total")["checkpoints"][0]["id"]
    branch, child_id = fork(cli, point, "SQL")
    session = branch.status()["id"]
    for command, fields in [
        ("edit", {"cell": original["cell"], "revision": 1, "source": "total = 1"}),
        ("run", {"cell": original["cell"], "revision": 1, "request_id": "unsafe"}),
        ("delete", {"cell": original["cell"], "revision": 1}),
        ("add", {"source": "x", "index": 0}),
        ("split_cell", {"id": original["cell"], "offset": 2}),
        ("move_cell", {"cell": branch.status()["cells"][1]["id"], "revision": 1, "target": {"kind": "up"}}),
    ]:
        reply = call(cli, session, command, **fields)
        assert reply["type"] == "error" and "Inherited" in reply["data"]["message"], reply
    runs = branch.call("cell", "run-all", "--request-id", "all")
    assert all(run["cell"] != original["cell"] for run in runs["runs"])
    result = submit(branch, "total += 5\ntotal")
    assert result_text(result) == "35"
    sql = branch.call("cell", "add", "--type", "sql", "--stdin", source="SELECT 1")
    branch.call("cell", "sql-meta", sql["id"], "--connection", "analytics", "--into", "table1")
    selection = ["branch", "preview-keep", child_id, sql["id"], result["cell"]]
    initial = cli.call(*selection)["comparison"]
    assert not initial["parent_changed"]
    branch.call("cell", "add", "--stdin", source="extra")
    cli.call("branch", "keep", initial["token"], code=2)
    token = cli.call(*selection)["comparison"]["token"]
    submit(cli, "total += 100")
    cli.call("branch", "keep", token, code=2)
    comparison = cli.call(*selection)["comparison"]
    assert comparison["parent_changed"]
    assert comparison["selected"] == [result["cell"], sql["id"]]
    kept = cli.call("branch", "keep", comparison["token"])["kept"]
    cli.call("branch", "keep", comparison["token"], code=2)
    cells = cli.status()["cells"]
    assert kept == [cell["id"] for cell in cells[-2:]]
    assert not set(kept).intersection(comparison["selected"])
    assert cells[-1]["sql_connection"] == "analytics" and cells[-1]["sql_into"] == "table1"
    assert all(not cell["outputs"] and cell["result_revision"] is None for cell in cells[-2:])
    cli.call("cell", "undo")
    assert len(cli.status()["cells"]) == 2
    assert result_text(submit(cli, "total")) == "130"


@pytest.mark.parametrize("action", ["undo", "redo"])
def test_keep_history_preserves_parent_results_and_rejects_newer_edits(cli: App, action: str) -> None:
    cli.start()
    source = "total = globals().get('total', 0) + 1\ntotal"
    original = submit(cli, source)["cell"]
    point = cli.call("checkpoint", "create", "total")["checkpoints"][0]
    branch, child = fork(cli, point["id"], "Review")
    proposed = submit(branch, "total += 5")["cell"]
    preview = cli.call("branch", "preview-keep", child, proposed)["comparison"]
    cli.call("branch", "keep", preview["token"])
    for operation, expected in [("undo", "2"), ("redo", "3")]:
        cli.call("cell", "run", original, "--revision", "1", "--request-id", operation)
        restored = cli.call("cell", operation)["cells"]
        assert restored[0]["outputs"][0]["text"] == expected
        assert not restored[0]["previous_session"]
    if action == "redo":
        cli.call("cell", "undo")
    cli.call("cell", "edit", original, "--revision", "1", "--stdin", source="total = 99")
    current = cli.status()["cells"]
    cli.call("cell", action, code=2)
    assert cli.status()["cells"] == current


def test_review_detects_runtime_changes_without_source_edits(cli: App) -> None:
    parent = cli.start()
    submit(cli, "total = 30")
    point = cli.call("checkpoint", "create", "total")["checkpoints"][0]
    branch, child = fork(cli, point["id"], "Review")
    proposed = submit(branch, "total + 5")["cell"]
    parent_id = cli.call("branch", "list")["current"]
    preview = ["branch", "preview-keep", child, proposed]
    for book in [branch, cli]:
        review = cli.call(*preview)["comparison"]
        assert not review["parent_changed"]
        book.call("session", "restart")
        cli.call("branch", "keep", review["token"], code=2)
    assert cli.call(*preview)["comparison"]["parent_changed"]
    assert branch.call("branch", "compare", parent_id)["comparison"]["parent_changed"]
    cli.call("save", "--revision", str(cli.status()["revision"]))
    cli.call("session", "stop")
    assert cli.start()["id"] != parent["id"]
    assert cli.call(*preview)["comparison"]["parent_changed"]
    assert len(cli.status()["cells"]) == 1


def test_branch_marks_survive_undo_and_restore_only_the_last_marked_run(cli: App) -> None:
    cli.start()
    original = submit(cli, "total = 30")
    point = cli.call("checkpoint", "create", "total")["checkpoints"][0]
    branch, child = fork(cli, point["id"], "Marked")
    branch.call("checkpoint", "mark", original["cell"], "total", code=2)
    cell = branch.call("cell", "add", "--stdin", source="total += 10\ntotal")["id"]
    branch.call("checkpoint", "mark", cell, "total")
    branch.call("cell", "delete", cell, "--revision", "1")
    assert not branch.call("checkpoint", "list")["marks"]
    branch.call("cell", "undo")
    cli.call("branch", "close", child)
    cli.call("branch", "open", child)
    assert branch.call("checkpoint", "list")["marks"] == {cell: ["total"]}
    # Structural undo strictly advances the deleted cell's revision to reject stale rev-1 runs.
    branch.call("cell", "run", cell, "--revision", "1", "--request-id", "stale", code=2)
    saved = branch.call("cell", "run", cell, "--revision", "2", "--request-id", "save")["run"]
    assert result_text(saved) == "40"
    branch.call("checkpoint", "unmark", cell)
    later = branch.call("cell", "run", cell, "--revision", "2", "--request-id", "later")["run"]
    assert result_text(later) == "50"
    cli.call("branch", "close", child)
    cli.call("branch", "open", child)
    state = branch.call("checkpoint", "list")
    assert not state["marks"]
    assert state["checkpoints"][-1]["run"] == saved["id"]
    assert branch.status()["cells"][-1]["previous_session"]
    assert result_text(submit(branch, "total")) == "40"
    branch.call("checkpoint", "mark", cell, "total")
    branch.call("cell", "delete", cell, "--revision", "2")
    cli.call("branch", "close", child)
    cli.call("branch", "open", child)
    assert not branch.call("checkpoint", "list")["marks"]


def test_delete_refuses_unsaved_branch_but_close_saves_it(cli: App) -> None:
    cli.start()
    submit(cli, "total = 30")
    point, = cli.call("checkpoint", "create", "total")["checkpoints"]
    branch, child = fork(cli, point["id"], "Unsaved")
    session = branch.status()["id"]
    saved = branch.notebook.read_bytes()
    branch.call("cell", "add", "--stdin", source="total += 5")
    refused = cli.call("branch", "delete", child, "--confirm", code=2)
    assert "unsaved" in refused["message"]
    assert branch.status()["id"] == session
    assert branch.notebook.read_bytes() == saved
    cli.call("branch", "close", child)
    cli.call("branch", "open", child)
    assert branch.status()["cells"][-1]["source"] == "total += 5"
    cli.call("branch", "delete", child, "--confirm")
    assert not branch.notebook.exists()


def test_pending_branch_recovery_preserves_marks_on_unsaved_cells(cli: App) -> None:
    cli.start()
    submit(cli, "total = 30")
    point = cli.call("checkpoint", "create", "total")["checkpoints"][0]
    branch, child = fork(cli, point["id"], "Recovery")
    session = branch.status()["id"]
    cell = branch.call("cell", "add", "--stdin", source="total += 1\ntotal")["id"]
    branch.call("checkpoint", "mark", cell, "total")
    owner, = find_session_pids(session)
    os.kill(owner, signal.SIGKILL)
    cli.wait_for(lambda: all(s["id"] != session for s in cli.call("session", "list", attach=False)))
    refused = cli.call("branch", "delete", child, "--confirm", code=2)
    assert "recovery" in refused["message"]
    assert branch.notebook.exists()
    cli.call("branch", "open", child)
    assert branch.status()["recovery_available"]
    refused = cli.call("branch", "delete", child, "--confirm", code=2)
    assert "recovery" in refused["message"]
    cli.call("branch", "close", child, code=2)
    branch.call("recover", "restore")
    assert branch.call("checkpoint", "list")["marks"] == {cell: ["total"]}
    run = branch.call("cell", "run", cell, "--revision", "1", "--request-id", "recovered")["run"]
    assert result_text(run) == "31"
    assert branch.call("checkpoint", "list")["checkpoints"][-1]["run"] == run["id"]


def test_family_queue_and_failure(cli: App) -> None:
    cli.start()
    submit(cli, "total = 30")
    point = cli.call("checkpoint", "create", "total")["checkpoints"][0]
    branch, child = fork(cli, point["id"], "Waiting")
    release = cli.root / "family-release"
    submit(
        cli,
        "from pathlib import Path\nimport time\nPath('family-started').touch()\n"
        "deadline = time.monotonic() + 10\n"
        "while not Path('family-release').exists() and time.monotonic() < deadline:\n"
        "    time.sleep(0.025)",
        detach=True,
    )
    cli.wait_for(lambda: (cli.root / "family-started").is_file())
    queued = submit(branch, "total", detach=True)
    state = branch.call("branch", "list")
    assert state["queue"] == [child] and state["running"] == state["branches"][0]["id"]
    branch.call("cell", "add", "--stdin", source="# edit while waiting")
    release.touch()
    run = branch.call("run", "wait", queued["id"])["run"]
    assert result_text(run) == "30"
    cli.call("checkpoint", "delete", point["id"], code=2)
    cli.call("branch", "close", child)
    folder = next((cli.root / "state").glob(f"branches/*/*/data/{point['id']}"))
    data = next(file for file in folder.iterdir() if file.name != "manifest.json")
    data.write_bytes(b"corrupt")
    assert not cli.call("branch", "open", child)["opened"]["available"]
    assert not cli.call("branch", "list")["branches"][-1]["available"]
    assert branch.status()["cells"][0]["source"] == "total = 30"
    failed = branch.call("cell", "add", "--stdin", "--run", "--request-id", "invalid", source="99", code=1)
    assert not failed["run"]["started"]
    assert result_text(submit(cli, "total")) == "30"


def test_mark_requires_success_and_a_matching_revision(cli: App) -> None:
    cli.start()
    added = cli.call("cell", "add", "--stdin", source="score = 4\n1 / 0")
    cell = added["id"]
    cli.call("checkpoint", "mark", cell, "score")
    failed = cli.call("cell", "run", cell, "--revision", "1", "--request-id", "fail", code=1)
    assert failed["run"]["outcome"] == "failed"
    assert cli.call("checkpoint", "list")["checkpoints"] == []
    cli.call("checkpoint", "create", "score", code=2)
    cli.call("cell", "edit", cell, "--revision", "1", "--stdin", source="score = 5")
    cli.call("cell", "run", cell, "--revision", "2", "--request-id", "ok")
    point, = cli.call("checkpoint", "list")["checkpoints"]
    cli.call("cell", "edit", cell, "--revision", "2", "--stdin", source="score = 6")
    cli.call("checkpoint", "create", "score", code=2)
    cli.call("checkpoint", "pin", point["id"])
    cli.call("checkpoint", "delete", point["id"], code=2)
    cli.call("checkpoint", "unpin", point["id"])
    cli.call("checkpoint", "delete", point["id"])
    assert cli.call("checkpoint", "list")["checkpoints"] == []


def test_capture_fails_before_publication(cli: App) -> None:
    cli.start()
    submit(cli, "total = 30")
    cli.call("checkpoint", "budget", "1")
    result = call(cli, cli.status()["id"], "branch", action={"op": "create_checkpoint", "names": ["total"]})
    assert result["type"] == "error", result
    assert cli.call("checkpoint", "list")["checkpoints"] == []
    assert result_text(submit(cli, "total")) == "30"


def test_large_table_sql_into(cli: App) -> None:
    pytest.importorskip("duckdb")
    pytest.importorskip("pyarrow")
    pytest.importorskip("pandas")
    cli.start()
    submit(cli, "import pandas as pd\nscores = pd.DataFrame({'epoch': range(13_200_000)})")
    point = cli.call("checkpoint", "create", "scores")["checkpoints"][0]
    assert point["size_bytes"] > 100 * 1024 * 1024
    branch, _ = fork(cli, point["id"], "Large")
    sql = branch.call("cell", "add", "--stdin", "--type", "sql", source="SELECT count(*) AS n FROM scores")
    branch.call("cell", "sql-meta", sql["id"], "--into", "counts")
    target = branch.status()["cells"][-1]
    branch.call("cell", "run", sql["id"], "--revision", str(target["revision"]), "--request-id", "query")
    assert result_text(submit(branch, "int(counts.iloc[0, 0])")) == "13200000"
    sql_result = branch.call("checkpoint", "create", "counts")["checkpoints"][-1]
    nested, _ = fork(branch, sql_result["id"], "Named SQL result")
    assert result_text(submit(nested, "int(counts.iloc[0, 0])")) == "13200000"


def test_queue_recovers_when_owner_and_waiter_exit(cli: App) -> None:
    parent = cli.start()["id"]
    submit(cli, "total = 30")
    point = cli.call("checkpoint", "create", "total")["checkpoints"][0]
    first, child = fork(cli, point["id"], "Paused")
    second, _ = fork(cli, point["id"], "Next")
    owners = find_session_pids(parent)
    assert len(owners) == 1
    submit(
        cli,
        "from pathlib import Path\nimport time\nPath('owner-started').touch()\n"
        "deadline = time.monotonic() + 20\n"
        "while not Path('owner-release').exists() and time.monotonic() < deadline:\n"
        "    time.sleep(0.025)",
        detach=True,
    )
    cli.wait_for(lambda: (cli.root / "owner-started").is_file())
    submit(first, "total += 10", detach=True)
    pending = submit(second, "total + 1", detach=True)
    cli.wait_for(lambda: cli.call("branch", "list")["queue"] == [child, second.call("branch", "list")["current"]])
    worker = first.status()["kernel_pid"]
    assert worker and worker != os.getpid()
    os.kill(worker, signal.SIGKILL)
    first.wait_for(lambda: first.status()["pause"])
    assert child not in cli.call("branch", "list")["queue"]
    os.kill(owners[0], signal.SIGKILL)
    assert result_text(second.call("run", "wait", pending["id"])["run"]) == "31"


def test_save_as_preserves_only_one_parent_and_keeps_branches_private(cli: App) -> None:
    cli.start()
    submit(cli, "total = 30")
    point = cli.call("checkpoint", "create", "total")["checkpoints"][0]
    child, branch = fork(cli, point["id"], "Private")
    submit(child, "total += 5")
    recent = cli.root / "state" / "native-recent.json"
    assert str(child.notebook) not in recent.read_text()
    destination = cli.root / "renamed.ipynb"
    cli.call("save", "--path", str(destination), "--revision", str(cli.status()["revision"]))
    cli.start()
    assert cli.call("checkpoint", "list")["checkpoints"] == []
    cli.notebook = destination
    assert cli.call("branch", "list")["branches"][1]["id"] == branch
    cli.call("session", "stop")
    cli.start()
    assert cli.call("checkpoint", "list")["checkpoints"][0]["id"] == point["id"]


@pytest.mark.skipif(os.environ.get("TB_TEST_DOCKER") != "1", reason="Requires Docker")
def test_sandbox_branch_runs_in_a_fresh_container(cli: App) -> None:
    cli.call("session", "start", "--sandbox")
    submit(cli, "total = 30\nother = 100")
    point = cli.call("checkpoint", "create", "total")["checkpoints"][0]
    child, _ = fork(cli, point["id"], "Restricted")
    assert child.status()["backend"]["kind"] == "sandbox"
    assert result_text(submit(child, "total += 5\n(total, 'other' in globals())")) == "(35, False)"
    assert result_text(submit(cli, "total")) == "30"
