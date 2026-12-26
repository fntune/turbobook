"""Exercise managed notebook tool permissions against the session server."""

import json
import sys
from collections.abc import Iterator
from concurrent.futures import Future, ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
from typing import Any

import pytest

from branches_test import fork
from mcp_test import Mcp, activate, cli, hold_turn, mcp
from session_test import App
from stream_test import call as session_call


def _scope(
    app: App,
    path: Path,
    session: str,
    mode: str,
    *,
    explore_turbo: bool = False,
    live_turbo: bool = False,
    actor: str = "agent:turn",
) -> None:
    activate(
        path,
        notebook=str(app.notebook),
        session=session,
        actor=actor,
        policy={"mode": mode, "explore_turbo": explore_turbo, "live_turbo": live_turbo},
    )


def _pending_review(
    app: App, request_id: str, call: Future[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    def pending() -> dict[str, Any] | None:
        if call is not None and call.done():
            pytest.fail(f"{request_id} returned before review. Result {call.result()}")
        return next(
            (review for review in app.call("review") if review["item"]["request_id"] == request_id),
            None,
        )

    return app.wait_for(pending)


@contextmanager
def _managed_turn(app: App, path: Path) -> Iterator[Mcp]:
    with mcp(app, path, managed=True) as agent, hold_turn(path):
        try:
            yield agent
        except BaseException:
            # A failed assertion can leave a tool waiting for a decision.
            agent.process.kill()
            raise


def _call_with_review(
    app: App,
    agent: Mcp,
    pool: ThreadPoolExecutor,
    tool: str,
    request_id: str,
    decision: str | None,
    **args: Any,
) -> dict[str, Any]:
    if decision is None:
        result = agent.tool(tool, request_id=request_id, **args)
        assert app.call("review") == []
        return result

    before_cells = app.call("cell", "list")
    before_runs = app.call("run", "list")
    call = pool.submit(agent.tool, tool, request_id=request_id, **args)
    review = _pending_review(app, request_id, call)
    assert review["decision"] is None
    assert not call.done()
    assert app.call("cell", "list") == before_cells
    assert app.call("run", "list") == before_runs
    receipt = app.call("review", review["id"], "--decision", decision)
    result = call.result(timeout=10)
    assert app.call("review", review["id"], "--decision", decision) == receipt
    return result


@pytest.mark.parametrize("explore_turbo,live_turbo", [(False, False), (False, True), (True, False), (True, True)])
def test_explore_and_live_turbo_require_separate_approval(
    cli: App, explore_turbo: bool, live_turbo: bool,
) -> None:
    session = cli.start()["id"]
    seed = cli.call("cell", "add", "--run", "--stdin", "--request-id", "seed", source="seed = 40")["run"]
    scope = cli.root / "scope.json"
    _scope(cli, scope, session, "explore", explore_turbo=explore_turbo, live_turbo=live_turbo)
    with ThreadPoolExecutor(1) as pool, _managed_turn(cli, scope) as agent:
        exploration = agent.tool("create_exploration")["id"]
        explore_decision = None if explore_turbo else "allow"
        imported = _call_with_review(
            cli, agent, pool, "import_variables", "import", explore_decision,
            exploration=exploration, names=["seed"],
        )
        assert imported["imported"] == ["seed"]

        experiment = _call_with_review(
            cli, agent, pool, "run_experiment", "experiment", explore_decision,
            exploration=exploration, source="seed += 2\nseed",
        )
        scratch, = experiment["results"]
        assert scratch["cell"] is None
        assert scratch["detail"]["outcome"] == "succeeded"
        assert scratch["outputs"][0]["output"]["text"] == "42"
        assert [row["id"] for row in cli.call("run", "history")["executions"]] == [seed["id"]]

        proposed_source = "seed += 3\nseed"
        proposal = agent.tool("propose_cells", request_id="offer", cells=[{"source": proposed_source}])
        assert proposal["status"] == "awaiting_user"
        assert _pending_review(cli, "offer")["id"] == proposal["proposal"]
        assert len(cli.call("cell", "list")["cells"]) == 1
        accepted = cli.call("review", proposal["proposal"], "--decision", "add")
        assert accepted["runs"] == []
        (cell_id, revision), = accepted["cells"]
        unexecuted = cli.call("cell", "get", cell_id)
        assert unexecuted["source"] == proposed_source
        assert unexecuted["outputs"] == []
        assert unexecuted.get("result_revision") is None
        saved = json.loads(cli.notebook.read_text(encoding="utf-8"))["cells"][-1]
        assert saved["id"] == cell_id
        assert saved["source"] == proposed_source
        assert saved["outputs"] == []
        assert cli.call("review", proposal["proposal"], "--decision", "add") == accepted
        assert len(cli.call("cell", "list")["cells"]) == 2
        agent.tool("close_exploration", exploration=exploration)

        _scope(cli, scope, session, "live", explore_turbo=explore_turbo, live_turbo=live_turbo)
        live_args = {
            "cells": [{"cell": cell_id, "revision": revision, "source": proposed_source}],
            "run": True,
        }
        result = _call_with_review(
            cli, agent, pool, "propose_cells", "live", None if live_turbo else "run",
            **live_args,
        )
        live, = result["results"]
        assert live["cell"] == cell_id
        assert live["detail"]["outcome"] == "succeeded"
        assert live["outputs"][0]["output"]["text"] == "43"
        disk = json.loads(cli.notebook.read_text(encoding="utf-8"))
        saved = next(cell for cell in disk["cells"] if cell["id"] == cell_id)
        assert saved["source"] == proposed_source
        assert cli.call("run", "history", live["run"])["source"] == proposed_source
        replay = agent.tool("propose_cells", request_id="live", **live_args)
        assert replay == result
        assert [row["id"] for row in cli.call("run", "history")["executions"]] == [live["run"], seed["id"]]


def test_untitled_experiment_links_to_the_open_session(cli: App) -> None:
    session = cli.call("session", "start", "--python", sys.executable, attach=False)["id"]
    scope = cli.root / "scope.json"
    activate(scope, session=session, policy={"mode": "explore", "explore_turbo": True})
    with _managed_turn(cli, scope) as agent:
        exploration = agent.tool("create_exploration")["id"]
        result = agent.tool("run_experiment", request_id="answer", exploration=exploration, source="6 * 7")
        link = json.loads((cli.root / "scope.json.turn.jsonl").read_text(encoding="utf-8"))
        assert link == {"session": session, "run": result["results"][0]["run"], "interactive_chart": False}
        assert result["results"][0]["interactive_chart"] is False
        assert result["results"][0]["outputs"][0]["output"]["text"] == "42"
        agent.tool("close_exploration", exploration=exploration)


def test_stale_live_review_cannot_run_and_rejection_is_final(cli: App) -> None:
    session = cli.start()["id"]
    original = cli.call("cell", "add", "--stdin", source="10")
    scope = cli.root / "scope.json"
    _scope(cli, scope, session, "live")
    candidate = {"cell": original["id"], "revision": original["revision"], "source": "20"}
    with ThreadPoolExecutor(1) as pool, _managed_turn(cli, scope) as agent:
        call = pool.submit(
            agent.tool, "propose_cells", request_id="replace", cells=[candidate], run=True,
            rejects="user rejected",
        )
        review = _pending_review(cli, "replace", call)
        forbidden = cli.call("--actor", "agent:turn", "review", review["id"], "--decision", "run", code=2)
        assert "requires a user decision" in forbidden["message"]
        assert not call.done()

        current = cli.call(
            "cell", "edit", original["id"], "--revision", str(original["revision"]), "--stdin", source="30",
        )
        refused = cli.call("review", review["id"], "--decision", "run", code=2)
        assert "changed" in refused["message"]
        assert cli.call("review", review["id"])["decision"] is None
        rejected = cli.call("review", review["id"], "--decision", "reject")
        assert rejected["runs"] == rejected["cells"] == []
        call.result(timeout=10)
        assert cli.call("review", review["id"], "--decision", "reject") == rejected
        cli.call("review", review["id"], "--decision", "run", code=2)
        agent.tool("propose_cells", request_id="replace", cells=[candidate], run=True, rejects="user rejected")
        assert cli.call("run", "list") == []
        assert cli.call("cell", "get", original["id"]) == current


def test_kernel_restart_cancels_pending_experiment_review(cli: App) -> None:
    session = cli.start()["id"]
    scope = cli.root / "scope.json"
    _scope(cli, scope, session, "explore")
    with ThreadPoolExecutor(1) as pool, _managed_turn(cli, scope) as agent:
        exploration = agent.tool("create_exploration")["id"]
        call = pool.submit(
            agent.tool, "run_experiment", exploration=exploration, request_id="pending",
            source="42", rejects="kernel changed",
        )
        review = _pending_review(cli, "pending", call)
        assert not call.done()
        cli.call("session", "restart")
        call.result(timeout=10)
        assert cli.call("review") == []
        cli.call("review", review["id"], "--decision", "allow", code=2)
        assert cli.call("run", "list") == []


def test_reviewed_data_replay_uses_the_first_copy_and_preview(cli: App) -> None:
    session = cli.start()["id"]
    cli.call(
        "cell", "add", "--run", "--stdin", "--request-id", "setup",
        source="seed = 40\nunshared = 41",
    )
    scope = cli.root / "scope.json"
    _scope(cli, scope, session, "explore")
    with ThreadPoolExecutor(1) as pool, _managed_turn(cli, scope) as agent:
        exploration = agent.tool("create_exploration")["id"]
        selection = {"exploration": exploration, "names": ["seed"]}
        transferring = pool.submit(agent.tool, "import_variables", request_id="copy", **selection)
        review = _pending_review(cli, "copy", transferring)
        cli.call("review", review["id"], "--decision", "allow")
        imported = transferring.result(timeout=10)
        assert imported["imported"] == ["seed"]
        withheld = session_call(cli, session, "reviewed_data", id=review["id"])
        assert withheld["type"] == "error"
        assert "another agent turn" in withheld["data"]["message"]

        preview = _call_with_review(cli, agent, pool, "inspect_variable", "preview", "allow", name="seed")
        assert preview["variable"]["preview"] == "40"
        changed_preview = pool.submit(
            agent.tool, "inspect_variable", request_id="pending-preview", name="seed",
            rejects="user rejected",
        )
        pending = _pending_review(cli, "pending-preview", changed_preview)
        cli.call("cell", "add", "--run", "--stdin", "--request-id", "change", source="seed = 99")
        refused = cli.call("review", pending["id"], "--decision", "allow", code=2)
        assert "runtime changed" in refused["message"]
        cli.call("review", pending["id"], "--decision", "reject")
        changed_preview.result(timeout=10)

        assert agent.tool("import_variables", request_id="copy", **selection) == imported
        assert agent.tool("inspect_variable", request_id="preview", name="seed") == preview
        agent.tool(
            "import_variables", exploration=exploration, names=["unshared"],
            request_id="copy", rejects="different input",
        )
        agent.tool("inspect_variable", request_id="preview", name="unshared", rejects="different input")
        experiment = _call_with_review(
            cli, agent, pool, "run_experiment", "verify", "allow",
            exploration=exploration, source="seed, 'unshared' in globals()",
        )
        assert experiment["results"][0]["outputs"][0]["output"]["text"] == "(40, False)"


def test_live_turbo_add_only_saves_and_refuses_a_disk_conflict(cli: App) -> None:
    session = cli.start()["id"]
    scope = cli.root / "scope.json"
    _scope(cli, scope, session, "live", live_turbo=True)
    with _managed_turn(cli, scope) as agent:
        source = "raise AssertionError('only add this cell')"
        accepted = agent.tool("propose_cells", request_id="add", cells=[{"source": source}], run=False)
        assert accepted["decision"] == "add"
        assert accepted["results"] == []
        (cell_id, _), = accepted["cells"]
        saved_bytes = cli.notebook.read_bytes()
        saved, = json.loads(saved_bytes)["cells"]
        assert saved["id"] == cell_id
        assert saved["source"] == source
        assert saved["outputs"] == []

        cli.notebook.write_bytes(saved_bytes + b"\n")
        agent.tool(
            "propose_cells", request_id="conflict", cells=[{"source": "2"}],
            run=False, rejects="file changed on disk",
        )
        assert cli.notebook.read_bytes() == saved_bytes + b"\n"
        live_cell, = cli.call("cell", "list")["cells"]
        assert live_cell["id"] == cell_id
        assert cli.call("run", "list") == []


def test_undo_restores_a_complete_proposal_without_erasing_execution_history(cli: App) -> None:
    session = cli.start()["id"]
    original = cli.call("cell", "add", "--stdin", source="value = 1")
    scope = cli.root / "scope.json"
    _scope(cli, scope, session, "live", live_turbo=True)
    with _managed_turn(cli, scope) as agent:
        accepted = agent.tool(
            "propose_cells", request_id="batch", run=True, cells=[
                {"cell": original["id"], "revision": original["revision"], "source": "value = 2"},
                {"source": "value * 21"},
            ],
        )
        assert accepted["results"][1]["outputs"][0]["output"]["text"] == "42"
        cli.call("cell", "undo")
        restored, = cli.call("cell", "list")["cells"]
        assert restored["id"] == original["id"]
        assert cli.call("cell", "get", original["id"])["source"] == "value = 1"
        assert len(cli.call("run", "history")["executions"]) == 2
        copied = cli.call("eval", "--import", "value", "--request-id", "after-undo", "--stdin", source="value")
        assert copied["run"]["outputs"][0]["text"] == "2"


def test_managed_tools_refuse_raw_execution_and_scope_other_explorations(cli: App) -> None:
    session = cli.start()["id"]
    scope = cli.root / "scope.json"
    _scope(cli, scope, session, "ask", explore_turbo=True, live_turbo=True)
    with _managed_turn(cli, scope) as agent:
        tools = {tool["name"] for tool in agent.request("tools/list")["tools"]}
        assert {"inspect_runtime", "create_exploration", "propose_cells", "list_branches", "list_checkpoints"} <= tools
        assert {
            "create_checkpoint", "create_branch", "compare_branches", "keep_cells", "close_branch", "delete_branch",
        } <= tools
        assert not {"open_branch", "restore_downloaded", "delete_checkpoint"} & tools
        agent.tool("list_branches", rejects="Ask can only use")
        assert not {"run_scratch", "run_cell", "add_cell", "edit_cell", "restart_kernel"} & tools
        agent.tool("inspect_runtime", rejects="Ask can only use the supplied context")
        agent.tool("propose_cells", request_id="ask", cells=[{"source": "1"}], rejects="Ask can only use")

        _scope(cli, scope, session, "live", explore_turbo=True, live_turbo=True)
        agent.tool("list_branches", branch="other", rejects="unknown field")
        agent.tool("create_branch", rejects="missing field")
        assert agent.tool("list_checkpoints")["checkpoints"] == []
        agent.tool("create_exploration", rejects="Only Explore")
        agent.tool("run_scratch", source="1", request_id="raw", rejects="unknown variant")

        _scope(cli, scope, session, "explore", explore_turbo=True, live_turbo=True)
        agent.tool(
            "propose_cells", request_id="live-from-explore", cells=[{"source": "1"}],
            run=True, rejects="Only the reviewer",
        )
        exploration = agent.tool("create_exploration")["id"]
        other_scope = cli.root / "other-scope.json"
        _scope(cli, other_scope, session, "explore", actor="agent:other", explore_turbo=True)
        with _managed_turn(cli, other_scope) as other:
            other.tool(
                "run_experiment", exploration=exploration, request_id="other",
                source="1", rejects="exploration",
            )
        agent.tool("close_exploration", exploration=exploration)
        assert cli.call("review") == []
        assert cli.call("run", "list") == []

    with mcp(cli, scope, managed=True) as inactive:
        inactive.tool("inspect_runtime", rejects="agent turn is no longer active")


def test_live_reports_native_chart_after_preview_limit_and_static_fallback(cli: App) -> None:
    pytest.importorskip("matplotlib")
    session = cli.start()["id"]
    scope = cli.root / "scope.json"
    _scope(cli, scope, session, "live", live_turbo=True)
    comparison = """
import matplotlib.pyplot as plt
for index in range(10):
    display(index)
fig, ax = plt.subplots()
ax.plot([1, 2, 3], [0.4, 0.15191152691841125, 0.3], label="Baseline")
ax.plot([1, 2, 3], [0.3, 0.1, 0.2], label="Trial")
ax.legend()
plt.show()"""
    with _managed_turn(cli, scope) as agent:
        reply = agent.tool(
            "propose_cells", request_id="compare", run=True, cells=[
                {"source": comparison},
                {"source": "plt.figure()\nplt.bar([1, 2], [0.2, 0.4])\nplt.show()"},
            ],
        )
    native, static = reply["results"]
    assert native["interactive_chart"] is True and len(native["outputs"]) == 8
    assert static["interactive_chart"] is False
    encoded = json.dumps(reply)
    assert "0.15191152691841125" not in encoded
    assert "application/vnd.turbobook.chart+json" not in encoded and "image/png" not in encoded


@pytest.mark.parametrize("suffix", [".tb", ".ipynb"])
def test_charts_stay_on_host_and_only_saved_cell_outputs_reopen(cli: App, suffix: str) -> None:
    pytest.importorskip("matplotlib")
    cli.notebook = cli.notebook.with_suffix(suffix)
    mime = "application/vnd.turbobook.chart+json"

    def figure(record: dict[str, Any]) -> dict[str, str]:
        # The font cache can emit a diagnostic before the figure.
        data, = [out["data"] for out in record["outputs"] if "image/png" in out.get("data", {})]
        return data

    session = cli.start()["id"]
    scope = cli.root / "scope.json"
    _scope(cli, scope, session, "explore", explore_turbo=True)
    source = """
import matplotlib.pyplot as plt
fig, ax = plt.subplots()
ax.plot([1, 2, 3], [0.4, 0.15191152691841125, 0.3], label="Validation")
ax.scatter([2], [0.15191152691841125], label="Best")
plt.show()"""
    with _managed_turn(cli, scope) as agent:
        exploration = agent.tool("create_exploration")["id"]
        experiment = agent.tool(
            "run_experiment", exploration=exploration, request_id="plot", source=source,
        )
        agent.tool("close_exploration", exploration=exploration)
    reply = json.dumps(experiment)
    assert mime not in reply and "image/png" not in reply and "plt.subplots" not in reply
    assert experiment["results"][0]["interactive_chart"] is True
    assert "0.15191152691841125" not in reply
    receipt = json.loads((cli.root / "scope.json.turn.jsonl").read_text(encoding="utf-8"))
    assert receipt["interactive_chart"] is True
    run, = cli.call("run", "list")
    assert run["cell"] is None and run["outcome"] == "succeeded"
    assert cli.call("cell", "list")["cells"] == []
    data = figure(run)
    assert data["image/png"].startswith("iVBOR")
    chart = json.loads(data[mime])
    assert chart["series"][0]["values"][1] == 0.15191152691841125
    assert chart["marker"] == {"index": 1, "label": "Best", "series": 0}

    live = cli.call("cell", "add", "--run", "--stdin", "--request-id", "live", source=source)["run"]
    assert json.loads(figure(live)[mime]) == chart
    cli.call("save", "--revision", str(cli.status()["revision"]))
    cli.call("session", "stop")
    cell, = cli.start()["cells"]
    assert cell["id"] == live["cell"]
    assert cell["previous_session"]
    assert json.loads(figure(cell)[mime]) == chart
    assert figure(cell)["image/png"] == figure(live)["image/png"]


def test_managed_branch_tools_hide_parent_and_sibling_metadata(cli: App) -> None:
    cli.start()
    cli.call("cell", "add", "--stdin", "--run", "--request-id", "seed", source="score = 10")
    point = cli.call("checkpoint", "create", "score")["checkpoints"][0]
    child = cli.call("branch", "create", point["id"], "Chosen")["opened"]
    sibling = cli.call("branch", "create", point["id"], "Private sibling")["opened"]
    scope = cli.root / "branch-scope"
    activate(scope, notebook=child["path"], session=child["session"], policy={"mode": "live", "live_turbo": True})
    book = App(cli.root)
    book.notebook = Path(child["path"])
    with ThreadPoolExecutor(1) as pool, _managed_turn(cli, scope) as agent:
        assert agent.tool("list_branches") == {
            "current": child["id"],
            "branches": [{"id": child["id"], "name": "Chosen", "inherited": 1}],
        }
        assert agent.tool("list_checkpoints") == {"current": child["id"], "checkpoints": []}
        agent.tool(
            "propose_cells",
            request_id="edit-inherited",
            cells=[{"cell": point["cell"], "revision": 1, "source": "score = 0"}],
            run=True,
            rejects="Inherited cells are read-only",
        )
        agent.tool("keep_cells", branch=child["id"], cells=["origin"], token="forged", rejects="unknown field")
        agent.tool("delete_branch", branch=child["id"], confirm=True, rejects="unknown field")
        denied = pool.submit(
            agent.tool, "compare_branches", request_id="sibling", branch=sibling["id"], rejects="rejected",
        )
        review = _pending_review(book, "sibling", denied)
        error = book.call("review", review["id"], "--decision", "allow", code=2)
        assert "direct child" in error["message"]
        denied.result(timeout=10)
        assert book.call("review") == []


@pytest.mark.parametrize("change", ["dirty", "saved", "saved_later", "reopened", "closed"])
def test_agent_cannot_delete_a_changed_branch(cli: App, change: str) -> None:
    session = cli.start()["id"]
    cli.call("cell", "add", "--stdin", "--run", "--request-id", "seed", source="score = 10")
    point, = cli.call("checkpoint", "create", "score")["checkpoints"]
    book, branch = fork(cli, point["id"], "Trial")
    if change == "closed":
        cli.call("branch", "close", branch)
    if change == "saved_later":
        book.call("cell", "add", "--stdin", source="score += 7")
    scope = cli.root / "branch-scope"
    _scope(cli, scope, session, "live", live_turbo=True)
    with ThreadPoolExecutor(1) as pool, _managed_turn(cli, scope) as agent:
        pending = pool.submit(
            agent.tool, "delete_branch", request_id="delete", branch=branch, rejects="rejected",
        )
        review = _pending_review(cli, "delete", pending)
        if change == "reopened":
            cli.call("branch", "close", branch)
        if change in ("closed", "reopened"):
            cli.call("branch", "open", branch)
        current = book.status()["id"]
        if change in ("dirty", "saved", "closed"):
            book.call("cell", "add", "--stdin", source="score += 7")
        if change in ("saved", "saved_later"):
            book.call("save", "--revision", str(book.status()["revision"]))
        if change == "closed":
            cli.call("branch", "close", branch)
        allow = ("review", review["id"], "--decision", "allow")
        cli.call(*allow, code=2)
        pending.result(timeout=10)
        assert cli.call("review") == []
        assert "already been decided" in cli.call(*allow, code=2)["message"]
        assert book.notebook.exists()
        if change == "closed":
            cli.call("branch", "open", branch)
        else:
            assert book.status()["id"] == current
        if change != "reopened":
            assert book.status()["cells"][-1]["source"] == "score += 7"


@pytest.mark.parametrize("mode", ["explore", "live"])
def test_only_the_reviewer_can_act_on_branches_even_with_turbo(cli: App, mode: str) -> None:
    session = cli.start()["id"]
    cli.call("cell", "add", "--stdin", "--run", "--request-id", "seed", source="score = 10")
    scope = cli.root / "branch-scope"
    _scope(cli, scope, session, mode, explore_turbo=True, live_turbo=True)
    with ThreadPoolExecutor(1) as pool, _managed_turn(cli, scope) as agent:
        def approve(tool: str, **args: Any) -> dict[str, Any]:
            call = pool.submit(agent.tool, tool, request_id=tool, **args)
            review = _pending_review(cli, tool, call)
            assert review["item"]["action"] == {"kind": "branch", "proposal": {"op": tool, **args}}
            refused = cli.call("--actor", "agent:turn", "review", review["id"], "--decision", "allow", code=2)
            assert "user decision" in refused["message"]
            result = cli.call("review", review["id"], "--decision", "allow")
            assert call.result(timeout=10) == {"decision": "allow"}
            assert agent.tool(tool, request_id=tool, **args) == {"decision": "allow"}
            assert cli.call("review") == []
            return result

        pending = pool.submit(
            agent.tool, "create_checkpoint", names=["score"], request_id="stale", rejects="rejected",
        )
        review = _pending_review(cli, "stale", pending)
        cli.call("cell", "add", "--stdin", source="# changed while waiting")
        refused = cli.call("review", review["id"], "--decision", "allow", code=2)
        assert "notebook or runtime changed" in refused["message"]
        cli.call("review", review["id"], "--decision", "reject")
        pending.result(timeout=10)
        assert agent.tool("list_checkpoints")["checkpoints"] == []
        point, = approve("create_checkpoint", names=["score"])["checkpoints"]
        child = approve("create_branch", checkpoint=point["id"], name="Trial")["opened"]
        branch = child["id"]
        assert len(cli.call("branch", "list")["branches"]) == 2
        assert len(agent.tool("list_branches")["branches"]) == 1
        assert len(agent.tool("list_checkpoints")["checkpoints"]) == 1
        private = cli.call(
            "--session", child["session"], "cell", "add", "--stdin",
            source="private_result = 73", attach=False,
        )
        before = cli.call("cell", "list")
        comparison = approve("compare_branches", branch=branch)["comparison"]
        assert any(c["source"] == "private_result = 73" for c in comparison["other"])
        preview = approve("keep_cells", branch=branch, cells=[private["id"]])["comparison"]
        assert preview["token"] and preview["selected"] == [private["id"]]
        assert cli.call("cell", "list") == before
        assert len(cli.call("run", "list")) == 1
        approve("close_branch", branch=branch)
        denied = pool.submit(agent.tool, "delete_branch", request_id="deny", branch=branch, rejects="rejected")
        review = _pending_review(cli, "deny", denied)
        cli.call("review", review["id"], "--decision", "reject")
        denied.result(timeout=10)
        assert len(cli.call("branch", "list")["branches"]) == 2
        assert len(approve("delete_branch", branch=branch)["branches"]) == 1
