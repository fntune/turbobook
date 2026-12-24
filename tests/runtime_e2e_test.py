"""End-to-end tests exercising the compiled turbobook daemon + embedded Python worker."""

from __future__ import annotations

import json
import sqlite3
from pathlib import Path

from session_test import App, cli, result_text
from stream_test import call


def test_top_level_await_e2e(cli: App) -> None:
    cli.start()
    result = cli.call(
        "cell",
        "add",
        "--stdin",
        "--run",
        "--request-id",
        "await-1",
        source="import asyncio\nawait asyncio.sleep(0.01)\n42",
    )
    run = result["run"]
    assert run["outcome"] == "succeeded", run
    assert result_text(run) == "42"
    assert run["outputs"][-1]["data"]["text/plain"] == "42"


def test_shell_escape_and_magics_e2e(cli: App) -> None:
    cli.start()

    # Shell escape (!echo hello)
    shell = cli.call(
        "cell",
        "add",
        "--stdin",
        "--run",
        "--request-id",
        "magic-shell",
        source="!echo hello",
    )["run"]
    assert shell["outcome"] == "succeeded", shell
    assert "hello" in result_text(shell)

    # %time line magic
    timed = cli.call(
        "cell",
        "add",
        "--stdin",
        "--run",
        "--request-id",
        "magic-time",
        source="%time 21 + 21",
    )["run"]
    assert timed["outcome"] == "succeeded", timed
    timed_out = result_text(timed)
    assert "Wall time:" in timed_out or "CPU times:" in timed_out, timed_out
    assert "42" in timed_out

    # %env line magic sets environment variable visible in Python
    env_run = cli.call(
        "cell",
        "add",
        "--stdin",
        "--run",
        "--request-id",
        "magic-env",
        source="%env TB_E2E_KEY=turbobook_magic_val\nimport os\nos.environ['TB_E2E_KEY']",
    )["run"]
    assert env_run["outcome"] == "succeeded", env_run
    assert "turbobook_magic_val" in result_text(env_run)

    # %whos reports user namespace variables
    cli.call(
        "cell",
        "add",
        "--stdin",
        "--run",
        "--request-id",
        "magic-var",
        source="whos_target = 9876",
    )
    whos_run = cli.call(
        "cell",
        "add",
        "--stdin",
        "--run",
        "--request-id",
        "magic-whos",
        source="%whos",
    )["run"]
    assert whos_run["outcome"] == "succeeded", whos_run
    whos_out = result_text(whos_run)
    assert "whos_target" in whos_out
    assert "int" in whos_out


def test_interactive_input_stdin_prompt_and_reply_e2e(cli: App) -> None:
    session_id = cli.start()["id"]
    run = cli.call(
        "cell",
        "add",
        "--run",
        "--stdin",
        "--detach",
        "--request-id",
        "stdin-1",
        source="answer = input('Enter name: ')\nf'hello {answer}'",
    )
    run_id = run["id"]

    prompt = cli.wait_for(lambda: cli.status().get("stdin_prompt"))
    assert prompt["run"] == run_id
    assert prompt["prompt"] == "Enter name: "
    assert prompt["password"] is False

    reply = call(cli, session_id, "stdin_reply", run=run_id, text="Ada")
    assert reply["type"] == "ok", reply

    finished = cli.call("run", "wait", run_id)["run"]
    assert finished["outcome"] == "succeeded", finished
    assert result_text(finished) == "'hello Ada'"
    assert cli.status().get("stdin_prompt") is None


def test_vars_and_complete_live_runtime_e2e(cli: App) -> None:
    cli.start()
    setup = cli.call(
        "cell",
        "add",
        "--stdin",
        "--run",
        "--request-id",
        "vars-setup",
        source='alpha_count = 42\nalpha_map = {"revenue": 100, "region": "west", "other": 1}',
    )["run"]
    assert setup["outcome"] == "succeeded", setup

    # turbobook vars inspects live Python kernel variables
    variables = cli.call("vars")
    by_name = {v["name"]: v for v in variables}
    assert "alpha_count" in by_name
    assert by_name["alpha_count"]["type_name"] == "int"
    assert by_name["alpha_count"]["preview"] == "42"
    assert "alpha_map" in by_name
    assert by_name["alpha_map"]["type_name"] == "dict"

    # turbobook complete returns live globals
    glob_cell = cli.call("cell", "add", "--stdin", source="alpha_")["id"]
    glob_items = cli.call("complete", glob_cell, "0", "6")
    glob_labels = {item["label"] for item in glob_items}
    assert {"alpha_count", "alpha_map"}.issubset(glob_labels), glob_items
    assert all(item["source"] == "runtime" for item in glob_items)

    # turbobook complete returns live dict keys
    key_cell = cli.call("cell", "add", "--stdin", source='alpha_map["re')["id"]
    key_items = cli.call("complete", key_cell, "0", "13")
    key_labels = {item["label"] for item in key_items}
    assert {"revenue", "region"}.issubset(key_labels), key_items
    assert "other" not in key_labels


def test_sqlite_sql_cell_into_binding_connections_and_schema_e2e(cli: App) -> None:
    db_path = cli.root / "warehouse.sqlite"
    conns_path = cli.root / "connections.toml"
    conns_path.write_text(
        f"""
[demo_sqlite]
type = "sqlite"
path = "{db_path}"

[secret_pg]
type = "postgres"
path = "postgres://alice:ultra-secret-pw@db.internal.example.com:5432/prod"
password_env = "DO_NOT_LEAK_PG_ENV"
""".strip()
        + "\n",
        encoding="utf-8",
    )
    cli.env["TURBOBOOK_CONNECTIONS_FILE"] = str(conns_path)
    cli.start()

    # turbobook connections returns redacted metadata only (never secrets)
    conns = cli.call("connections")
    conns_json = json.dumps(conns)
    assert "ultra-secret-pw" not in conns_json
    assert "DO_NOT_LEAK_PG_ENV" not in conns_json
    by_name = {c["name"]: c for c in conns}
    assert by_name["local"]["kind"] == "duckdb"
    assert by_name["demo_sqlite"]["kind"] == "sqlite"
    assert by_name["demo_sqlite"]["detail"] == str(db_path)
    assert by_name["secret_pg"]["kind"] == "postgres"
    assert "[REDACTED]" in by_name["secret_pg"]["detail"]

    # Create a CellKind::Sql cell, bind connection + target variable, and execute
    sql_cell = cli.call(
        "cell",
        "add",
        "--type",
        "sql",
        "--stdin",
        source=(
            "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT, qty INTEGER);\n"
            "INSERT INTO items (id, label, qty) VALUES (1, 'widget', 10), (2, 'gadget', 25);\n"
            "SELECT id, label, qty FROM items ORDER BY id;"
        ),
    )
    updated = cli.call(
        "cell",
        "sql-meta",
        sql_cell["id"],
        "--connection",
        "demo_sqlite",
        "--into",
        "items_tbl",
    )
    assert updated["sql_connection"] == "demo_sqlite"
    assert updated["sql_into"] == "items_tbl"

    sql_run = cli.call(
        "cell",
        "run",
        sql_cell["id"],
        "--revision",
        str(updated["revision"]),
        "--request-id",
        "sql-run-1",
    )["run"]
    assert sql_run["outcome"] == "succeeded", sql_run
    table_payload = json.loads(
        sql_run["outputs"][-1]["data"]["application/vnd.turbobook.table+json"]
    )
    assert table_payload["total_rows"] == 2
    assert [col["name"] for col in table_payload["columns"]] == ["id", "label", "qty"]
    assert table_payload["rows"] == [[1, "widget", 10], [2, "gadget", 25]]

    # Bound `into` variable is live in the Python namespace (Pandas/Polars DataFrame or _TableResult)
    py_check = cli.call(
        "cell",
        "add",
        "--run",
        "--stdin",
        "--request-id",
        "sql-into-check",
        source=(
            "if hasattr(items_tbl, 'to_dicts'):\n"
            "    rows = items_tbl.to_dicts()\n"
            "elif hasattr(items_tbl, 'to_dict'):\n"
            "    rows = items_tbl.to_dict(orient='records')\n"
            "else:\n"
            "    rows = list(items_tbl)\n"
            "[(r['label'], int(r['qty'])) for r in rows]"
        ),
    )["run"]
    assert py_check["outcome"] == "succeeded", py_check
    assert result_text(py_check) == "[('widget', 10), ('gadget', 25)]"

    # turbobook schema introspects SQLite tables/columns and persists disk cache
    schema = cli.call("schema", "demo_sqlite")
    assert schema["connection"] == "demo_sqlite"
    assert [t["name"] for t in schema["tables"]] == ["items"]
    assert [c["name"] for c in schema["tables"][0]["columns"]] == ["id", "label", "qty"]
    cache_file = Path(cli.env["TURBOBOOK_STATE_DIR"]) / "schemas" / "demo_sqlite.json"
    assert cache_file.is_file()

    # Add a second table directly to SQLite to verify cache hit vs --refresh
    with sqlite3.connect(db_path) as conn:
        conn.execute("CREATE TABLE orders (order_id INTEGER PRIMARY KEY, amount REAL)")
        conn.commit()

    cached_schema = cli.call("schema", "demo_sqlite")
    assert [t["name"] for t in cached_schema["tables"]] == ["items"]

    refreshed_schema = cli.call("schema", "demo_sqlite", "--refresh")
    assert [t["name"] for t in refreshed_schema["tables"]] == ["items", "orders"]


def test_tb_slider_widget_output_and_update_e2e(cli: App) -> None:
    session_id = cli.start()["id"]
    created = cli.call(
        "cell",
        "add",
        "--stdin",
        "--run",
        "--request-id",
        "widget-create",
        source="threshold = _tb.slider('Threshold', min=0, max=100, step=5, value=25)\nthreshold",
    )["run"]
    assert created["outcome"] == "succeeded", created

    widget_mime = "application/vnd.turbobook.widget+json"
    widget_outputs = [out for out in created["outputs"] if widget_mime in out.get("data", {})]
    assert widget_outputs, created["outputs"]
    payload = json.loads(widget_outputs[0]["data"][widget_mime])
    assert payload["kind"] == "slider"
    assert payload["label"] == "Threshold"
    assert payload["value"] == 25
    assert payload["min"] == 0
    assert payload["max"] == 100
    widget_id = payload["widget_id"]
    assert widget_id

    before_gen = cli.status()["vars_generation"]
    update = call(cli, session_id, "widget_update", widget_id=widget_id, value=75)
    assert update["type"] == "ok", update
    assert cli.status()["vars_generation"] > before_gen

    read_back = cli.call(
        "cell",
        "add",
        "--run",
        "--stdin",
        "--request-id",
        "widget-read",
        source="threshold.value",
    )["run"]
    assert read_back["outcome"] == "succeeded", read_back
    assert result_text(read_back) == "75"
