"""Check live MCP commands, revision conflicts, and private edit history."""

import fcntl
import json
import os
import select
import subprocess
import sys
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import Any

from regression_test import kill_session
from session_test import App, BINARY, cli
from stream_test import call


class Mcp:
    def __init__(self, process: subprocess.Popen[str]) -> None:
        self.process = process
        self.sequence = 0

    def request(self, method: str, **params: Any) -> dict[str, Any]:
        self.sequence += 1
        request = {"jsonrpc": "2.0", "id": self.sequence, "method": method, "params": params}
        assert self.process.stdin and self.process.stdout
        self.process.stdin.write(json.dumps(request) + "\n")
        self.process.stdin.flush()
        assert select.select([self.process.stdout], [], [], 10)[0], method
        result = json.loads(self.process.stdout.readline())
        assert result["id"] == self.sequence
        return result["result"]

    def tool(self, tool_name: str, *, rejects: str | None = None, **args: Any) -> dict[str, Any]:
        result = self.request("tools/call", name=tool_name, arguments=args)
        if rejects:
            assert result.get("isError") and rejects in result["content"][0]["text"], result
            return {}
        assert not result.get("isError"), result
        assert result["structuredContent"] == json.loads(result["content"][0]["text"])
        return result["structuredContent"]


@contextmanager
def mcp(app: App, scope: Path, managed: bool = False) -> Iterator[Mcp]:
    command = [str(BINARY), "mcp", "--project", str(app.root), "--scope-file", str(scope)]
    if managed:
        command.append("--managed")
    with subprocess.Popen(command, env=app.env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          text=True) as process:
        client = Mcp(process)
        result = client.request("initialize", protocolVersion="2025-06-18", capabilities={},
                                clientInfo={"name": "notebook-test", "version": "1"})
        assert result["protocolVersion"] == "2025-06-18"
        try:
            yield client
        finally:
            assert process.stdin
            process.stdin.close()
            process.wait(timeout=5)


def activate(scope: Path, **fields: Any) -> None:
    with scope.open("w", encoding="utf-8") as handle:
        os.fchmod(handle.fileno(), 0o600)
        json.dump({"actor": "agent:turn", "turn_id": "turn", **fields}, handle)


@contextmanager
def hold_turn(scope: Path) -> Iterator[None]:
    lease = scope.with_name(f"{scope.name}.turn.lock")
    with lease.open("a+b") as handle:
        os.fchmod(handle.fileno(), 0o600)
        fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield


def test_two_notebooks_runs_and_scoped_edits(cli: App) -> None:
    first = str(cli.notebook)
    second = str(cli.root / "other.tb")
    first_session = cli.start()["id"]
    cli.call("session", "start", second, "--python", sys.executable, attach=False)
    scope = cli.root / "scope.json"
    with hold_turn(scope), mcp(cli, scope) as client:
        tools = {tool["name"] for tool in client.request("tools/list")["tools"]}
        assert {
            "list_branches", "list_checkpoints", "create_checkpoint", "create_branch",
            "compare_branches", "keep_cells", "close_branch", "delete_branch",
        } <= tools
        client.tool("read_notebook", notebook=first, rejects="no active notebook tool scope")
        activate(scope, notebook=first)
        client.tool("delete_branch", notebook=first, branch="missing", confirm=False, rejects="confirmation")
        assert client.tool("list_branches", notebook=first)["current"]
        assert client.tool("list_checkpoints", notebook=first)["checkpoints"] == []
        args = {"notebook": first, "source": "n = 8", "request_id": "add"}
        change = client.tool("add_cell", **args)
        assert change["session"] == first_session
        assert client.tool("add_cell", **args) == change
        client.tool("add_cell", **{**args, "source": "bad"}, rejects="different input")
        cell = change["cell"]
        assert len(client.tool("read_notebook", notebook=first)["cells"]) == 1
        assert client.tool("read_notebook", notebook=second)["cells"] == []
        other = client.tool("add_cell", notebook=second, source="n = 99", request_id="add")
        assert change["edit"] != other["edit"]
        assert change["cell"] != other["cell"]
        assert change["session"] != other["session"]

        run = client.tool("run_cell", notebook=first, cell=cell, revision=1, request_id="run")
        cli.call("run", "wait", run["run"])
        scratch = {"notebook": first, "source": "assert 'n' not in globals()\n8 * 2", "request_id": "scratch"}
        execution = client.tool("run_scratch", **scratch)
        cli.call("run", "wait", execution["run"])
        assert client.tool("run_scratch", **scratch)["run"] == execution["run"]
        detail = client.tool("get_run", notebook=first, run=execution["run"])
        assert detail["detail"]["outcome"] == "succeeded"
        assert detail["outputs"][0]["output"]["text"] == "16"
        assert detail["detail"]["actor"]["id"] == "agent:turn"
        client.tool("get_run", notebook=second, run=execution["run"], rejects="not found")

        activate(scope, notebook=first, session=first_session, cell=cell, revision=1)
        client.tool("add_cell", **args, rejects="inline scope")
        client.tool("run_scratch", **scratch, rejects="inline scope")
        client.tool("delete_cell", notebook=first, cell=cell, revision=1,
                    request_id="delete", rejects="inline scope")
        client.tool("edit_cell", notebook=second, cell=other["cell"], revision=1,
                    source="x", request_id="wrong-notebook", rejects="another notebook")
        first_inline_run = client.tool("run_cell", notebook=first, cell=cell, revision=1, request_id="inline-run-base")
        cli.call("run", "wait", first_inline_run["run"])
        edited = {"notebook": first, "cell": cell, "revision": 1, "source": "n = 9", "request_id": "edit"}
        accepted = client.tool("edit_cell", **edited)
        assert client.tool("edit_cell", **edited) == accepted
        client.tool("edit_cell", **{**edited, "request_id": "another"}, rejects="conflict")
        detail = client.tool("get_edit", notebook=first, edit=accepted["edit"])["detail"]
        assert (detail["before"], detail["after"]) == ("n = 8", "n = 9")
        assert detail["change"]["after_revision"] == 2
        assert detail["change"]["before_revision"] == 1
        assert detail["change"]["actor"]["id"] == "agent:turn"
        own_run = client.tool("run_cell", notebook=first, cell=cell, revision=2, request_id="inline-run")
        cli.call("run", "wait", own_run["run"])
        activate(scope, notebook=first, session=first_session, cell=cell, revision=2)
        cli.call("cell", "edit", cell, "--revision", "2", "--stdin", source="n = 11")
        client.tool("run_cell", notebook=first, cell=cell, revision=3, request_id="foreign", rejects="this turn")
        client.tool("run_cell", notebook=first, cell=cell, revision=2, request_id="stale", rejects="conflict")
        scope.unlink()
        client.tool("edit_cell", **edited, rejects="no active notebook tool scope")

    receipts = scope.with_suffix(".json.turn.jsonl")
    assert receipts.stat().st_mode & 0o777 == 0o600
    links = [json.loads(line) for line in receipts.read_text().splitlines()]
    assert {row["edit"] for row in links if "edit" in row} == {
        change["edit"], other["edit"], accepted["edit"]
    }
    assert {row["run"] for row in links if "run" in row} == {run["run"], execution["run"], first_inline_run["run"], own_run["run"]}


def test_history_survives_save_reopen_and_recovery(cli: App) -> None:
    session = cli.start()["id"]
    cell = cli.call("cell", "add", "--stdin", source="private-old-value")["id"]
    cli.call("--actor", "external-editor", "cell", "edit", cell, "--revision", "1",
             "--stdin", source="new-value")
    cli.call("cell", "delete", cell, "--revision", "2")
    refs = call(cli, session, "list_edits", before=None, cell=cell, limit=100)["data"]
    assert [ref["kind"] for ref in refs] == ["delete", "edit", "add"]
    assert len({ref["id"] for ref in refs}) == 3
    assert call(cli, session, "list_edits", before=refs[1]["id"], cell=None, limit=1)["data"] == refs[2:]
    kill_session(cli, session)
    session = cli.start()["id"]
    cli.call("recover", "restore")
    assert call(cli, session, "list_edits", before=None, cell=cell, limit=100)["data"] == refs
    cli.call("save", "--revision", str(cli.status()["revision"]))
    assert "private-old-value" not in cli.notebook.read_text()
    cli.call("session", "stop")
    session = cli.start()["id"]
    for reference, values in zip(refs, [("new-value", None), ("private-old-value", "new-value"),
                                        (None, "private-old-value")], strict=True):
        detail = call(cli, session, "get_edit", id=reference["id"])["data"]
        assert detail["change"] == reference
        assert (detail["before"], detail["after"]) == values
    assert refs[1]["actor"] == {"kind": "cli", "id": "external-editor"}


def test_committed_tool_identity_and_notebook_path_after_save_as(cli: App) -> None:
    original = str(cli.notebook)
    session = cli.start()["id"]
    scope = cli.root / "scope"
    activate(scope)
    destination = cli.root / "renamed.tb"
    with hold_turn(scope), mcp(cli, scope) as client:
        args = {"notebook": original, "source": "x = 1", "request_id": "one"}
        change = client.tool("add_cell", **args)
        cli.call("save", "--revision", str(cli.status()["revision"]))
        cli.call("save", "--revision", str(cli.status()["revision"]), "--path", str(destination))
        stale = call(cli, session, "at_notebook", path=original, request={
            "command": "apply_edit", "request_id": "wrong-path",
            "operation": {"kind": "add", "source": "unexpected"},
        })
        assert stale["data"]["code"] == "conflict"
        cli.call("--notebook", str(destination), "session", "stop", attach=False)
        reopened = cli.call("session", "start", str(destination), "--python", sys.executable, attach=False)
        repeated = client.tool("add_cell", **{**args, "notebook": str(destination)})
        assert repeated["session"] == reopened["id"] != session
        assert repeated["edit"] == change["edit"]
        assert repeated["cell"] == change["cell"]
        assert len(client.tool("read_notebook", notebook=str(destination))["cells"]) == 1
        client.tool("add_cell", **{**args, "notebook": str(destination), "source": "y"}, rejects="different input")
        cli.start()
        assert client.tool("get_edit", notebook=original, edit=change["edit"])["detail"]["after"] == "x = 1"
        outside = cli.root.parent / "outside.tb"
        alias = cli.root / "alias.tb"
        alias.symlink_to(outside.parent, target_is_directory=True)
        client.tool("read_notebook", notebook=str(alias / outside.name), rejects="inside the project")


def test_inline_scope_rejects_reused_revision_after_session_restart(cli: App) -> None:
    notebook = str(cli.notebook)
    first = cli.start()["id"]
    cell = cli.call("cell", "add", "--stdin", source="x = 1")["id"]
    cli.call("save", "--revision", str(cli.status()["revision"]))
    cli.call("cell", "edit", cell, "--revision", "1", "--stdin", source="x = 2")
    scope = cli.root / "scope"
    activate(scope, notebook=notebook, session=first, cell=cell, revision=2)

    kill_session(cli, first)
    second = cli.start()["id"]
    assert second != first
    cli.call("recover", "discard")
    replacement = cli.call("cell", "edit", cell, "--revision", "1", "--stdin", source="x = 3")
    assert replacement["revision"] == 2

    rejected = call(cli, second, "at_notebook", path=notebook, expected_session=first, request={
        "command": "notebook_cells", "cell": cell,
    })
    assert rejected["type"] == "error"
    assert rejected["data"]["code"] == "conflict"

    args = {"notebook": notebook, "cell": cell, "revision": 2, "request_id": "same-revision"}
    with hold_turn(scope), mcp(cli, scope) as client:
        client.tool("edit_cell", **args, source="x = 4", rejects="earlier notebook session")
        client.tool("run_cell", **args, rejects="earlier notebook session")
        activate(scope, notebook=notebook, session=second, cell=cell, revision=2)
        current = client.tool("read_notebook", notebook=notebook, cell=cell)["cells"][0]
        assert current["source"] == "x = 3"
        assert current["revision"] == 2


def test_managed_scope_requires_a_live_turn_lease(cli: App) -> None:
    cli.start()
    scope = cli.root / "scope"
    activate(scope)
    with mcp(cli, scope) as client:
        with hold_turn(scope):
            assert client.tool("read_notebook", notebook=str(cli.notebook))["cells"] == []
        assert scope.is_file()
        client.tool("read_notebook", notebook=str(cli.notebook), rejects="turn is no longer active")


def test_mcp_notebook_operations_markdown_and_inline_scope_rules(cli: App) -> None:
    notebook = str(cli.notebook)
    session = cli.start()["id"]
    scope = cli.root / "scope.json"
    activate(scope, notebook=notebook)
    with hold_turn(scope), mcp(cli, scope) as client:
        c1 = client.tool("add_cell", notebook=notebook, source="v = 10\nv", request_id="c1")["cell"]
        md = client.tool("add_cell", notebook=notebook, source="# Doc", request_id="md", type="markdown")["cell"]
        c2 = client.tool("add_cell", notebook=notebook, source="v + 5", request_id="c2")["cell"]
        cells = client.tool("read_notebook", notebook=notebook)["cells"]
        assert [c["type"] for c in cells] == ["code", "markdown", "code"]

        # run_all skips markdown and queues code cells.
        all_runs = client.tool("run_all", notebook=notebook, request_id="r-all")["runs"]
        assert [r["cell"] for r in all_runs] == [c1, c2]
        for item in all_runs:
            cli.call("run", "wait", item["run"])
        assert client.tool("get_run", notebook=notebook, run=all_runs[1]["run"])["outputs"][0]["output"]["text"] == "15"

        # run_above / run_below
        above = client.tool("run_above", notebook=notebook, cell=c2, request_id="r-above")["runs"]
        assert [r["cell"] for r in above] == [c1]
        cli.call("run", "wait", above[0]["run"])
        below = client.tool("run_below", notebook=notebook, cell=c2, request_id="r-below")["runs"]
        assert [r["cell"] for r in below] == [c2]
        cli.call("run", "wait", below[0]["run"])

        # move_cell (direction and index)
        client.tool("move_cell", notebook=notebook, cell=c2, revision=1, direction="up")
        assert [c["id"] for c in client.tool("read_notebook", notebook=notebook)["cells"]] == [c1, c2, md]
        client.tool("move_cell", notebook=notebook, cell=c2, revision=1, index=2)
        assert [c["id"] for c in client.tool("read_notebook", notebook=notebook)["cells"]] == [c1, md, c2]

        # duplicate_cell
        dup = client.tool("duplicate_cell", notebook=notebook, cell=md, revision=1)
        assert dup["cell"] != md
        assert dup["type"] == "markdown"

        # set_cell_type
        changed = client.tool("set_cell_type", notebook=notebook, cell=dup["cell"], revision=1, type="code")
        assert changed["type"] == "code"
        assert changed["revision"] == 2

        # clear_outputs (single cell and all)
        client.tool("clear_outputs", notebook=notebook, cell=c1)
        assert client.tool("read_notebook", notebook=notebook, cell=c1)["cells"][0]["outputs"]["count"] == 0
        assert client.tool("read_notebook", notebook=notebook, cell=c2)["cells"][0]["outputs"]["count"] == 1
        client.tool("clear_outputs", notebook=notebook)
        assert client.tool("read_notebook", notebook=notebook, cell=c2)["cells"][0]["outputs"]["count"] == 0

        # restart_kernel resets globals (and resolves relative python path against project root, even for subdir notebooks)
        rel_py = cli.root / "project-python"
        rel_py.symlink_to(sys.executable)
        subdir = cli.root / "nested"
        subdir.mkdir()
        sub_nb = str(subdir / "sub.tb")
        cli.call("session", "start", sub_nb, "--python", sys.executable, attach=False)
        client.tool("restart_kernel", notebook=sub_nb, python="project-python")
        cli.call("--notebook", sub_nb, "session", "stop", "--force", attach=False)

        client.tool("restart_kernel", notebook=notebook, python="project-python")
        probe = client.tool("run_scratch", notebook=notebook, source="v", request_id="after-restart")
        cli.call("run", "wait", probe["run"], code=1)
        assert client.tool("get_run", notebook=notebook, run=probe["run"])["detail"]["outcome"] == "failed"

        # Inline scope: allows clear_outputs ONLY on scoped cell, rejects all other notebook-wide tools.
        activate(scope, notebook=notebook, session=session, cell=c1, revision=1)
        client.tool("clear_outputs", notebook=notebook, cell=c1)
        client.tool("clear_outputs", notebook=notebook, rejects="inline scope")
        client.tool("clear_outputs", notebook=notebook, cell=c2, rejects="inline scope")
        client.tool("restart_kernel", notebook=notebook, rejects="inline scope")
        client.tool("run_all", notebook=notebook, request_id="bad-all", rejects="inline scope")
        client.tool("run_above", notebook=notebook, cell=c1, request_id="bad-above", rejects="inline scope")
        client.tool("run_below", notebook=notebook, cell=c1, request_id="bad-below", rejects="inline scope")
        client.tool("move_cell", notebook=notebook, cell=c1, revision=1, direction="down", rejects="inline scope")
        client.tool("duplicate_cell", notebook=notebook, cell=c1, revision=1, rejects="inline scope")
        client.tool("set_cell_type", notebook=notebook, cell=c1, revision=1, type="markdown", rejects="inline scope")


def test_mcp_connections_and_schema_tools(cli: App) -> None:
    import sqlite3

    db_path = cli.root / "mcp_demo.sqlite"
    with sqlite3.connect(db_path) as conn:
        conn.execute("CREATE TABLE customers (id INTEGER PRIMARY KEY, email TEXT)")
        conn.commit()
    conns_path = cli.root / "connections.toml"
    conns_path.write_text(
        f"""
[mcp_db]
type = "sqlite"
path = "{db_path}"

[pg_redacted]
type = "postgres"
path = "postgres://bob:mcp-secret-999@pg.internal/app"
password_env = "MCP_SECRET_ENV"
""".strip()
        + "\n",
        encoding="utf-8",
    )
    cli.env["TURBOBOOK_CONNECTIONS_FILE"] = str(conns_path)

    notebook = str(cli.notebook)
    session = cli.start()["id"]
    c1 = cli.call("cell", "add", "--stdin", source="1 + 1")["id"]
    scope = cli.root / "scope.json"
    activate(scope, notebook=notebook)
    with hold_turn(scope), mcp(cli, scope) as client:
        conns_resp = client.tool("connections", notebook=notebook)
        raw = json.dumps(conns_resp)
        assert "mcp-secret-999" not in raw
        assert "MCP_SECRET_ENV" not in raw
        names = {c["name"] for c in conns_resp["connections"]}
        assert {"local", "mcp_db", "pg_redacted"}.issubset(names)

        schema_resp = client.tool("schema", notebook=notebook, connection="mcp_db")
        assert schema_resp["connection"] == "mcp_db"
        assert [t["name"] for t in schema_resp["tables"]] == ["customers"]
        assert [c["name"] for c in schema_resp["tables"][0]["columns"]] == ["id", "email"]

        # Read-only connections and schema tools are also permitted under inline scope.
        activate(scope, notebook=notebook, session=session, cell=c1, revision=1)
        assert client.tool("connections", notebook=notebook)["connections"]
        with sqlite3.connect(db_path) as conn:
            conn.execute("CREATE TABLE invoices (inv_id INTEGER PRIMARY KEY)")
            conn.commit()
        refreshed = client.tool("schema", notebook=notebook, connection="mcp_db", refresh=True)
        assert [t["name"] for t in refreshed["tables"]] == ["customers", "invoices"]


def test_external_branch_review_never_inserts_or_runs_a_cell(cli: App) -> None:
    cli.start()
    notebook = str(cli.notebook)
    cli.call("cell", "add", "--stdin", "--run", "--request-id", "start", source="score = 12")
    scope = cli.root / "project-scope"
    with scope.open("w", encoding="utf-8") as handle:
        os.fchmod(handle.fileno(), 0o600)
        json.dump({"actor": "trusted-client"}, handle)
    with mcp(cli, scope) as client:
        point = client.tool("create_checkpoint", notebook=notebook, names=["score"])["checkpoints"][0]
        opened = client.tool("create_branch", notebook=notebook, checkpoint=point["id"], name="Trial")["opened"]
        child = opened["id"]
        cell = cli.call(
            "--session", opened["session"], "cell", "add", "--stdin", source="score += 1", attach=False,
        )["id"]
        assert client.tool("compare_branches", notebook=notebook, branch=child)["comparison"]
        preview = client.tool("keep_cells", notebook=notebook, branch=child, cells=[cell])["comparison"]
        assert preview["selected"] == [cell]
        assert preview["token"] is None
        assert len(cli.status()["cells"]) == 1
        assert len(cli.call("run", "list")) == 1
