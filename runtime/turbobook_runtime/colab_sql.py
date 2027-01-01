"""Remote Colab kernel SQL execution and schema helpers (appended to sql_core.py)."""

import json as _json
import os as _os
import urllib.parse as _urllib_parse


def _reconcile_ddb(conn, ns, clear_all=False):
    _reconcile_duckdb_registry(conn, ns.setdefault("__turbobook_duckdb_reg__", {}), ns, clear_all=clear_all)


def _sync_ddb(conn, ns, track=True):
    _sync_duckdb_registry(conn, ns.setdefault("__turbobook_duckdb_reg__", {}), ns, track=track)


def _open_remote_sql(kind, path, ns, *, cid=":memory:", create=True, readonly=False):
    conns = ns.setdefault("__turbobook_sql_conns__", {})
    if path == ":memory:":
        key = (kind, cid)
        conn = conns.get(key)
        if conn is None and create:
            if kind == "sqlite":
                conn = _sq.connect(":memory:")
            else:
                import duckdb

                conn = duckdb.connect(":memory:")
            conns[key] = conn
        return conn, False
    if readonly and not _os.path.exists(path):
        return None, False
    if kind == "sqlite":
        if readonly:
            return _sq.connect("file:" + _urllib_parse.quote(path, safe="/") + "?mode=ro", uri=True), True
        return _sq.connect(path), True
    import duckdb

    return (duckdb.connect(path, read_only=True) if readonly else duckdb.connect(path)), True


def _run_remote_sql(req_json, notebook_ns):
    from IPython.display import display as _disp

    req = _json.loads(req_json)
    spec = req["connection"]
    kind, path, cid, into = spec["type"], spec["path"], spec["id"], req.get("into")
    bind = bool(into and into.isidentifier())
    stmts = _split_sqlite_statements(req["sql"]) if kind == "sqlite" else None
    if kind != "duckdb" and not stmts:
        return
    conn, should_close = _open_remote_sql(kind, path, notebook_ns, cid=cid)
    try:
        if kind == "sqlite":
            res = _execute_sqlite_statements(conn, stmts, bind_into=bind, max_rows=MAX_TABLE_ROWS)
        else:
            reg = notebook_ns.setdefault("__turbobook_duckdb_reg__", {})
            res = _execute_duckdb_statements(
                conn, req["sql"], notebook_ns, reg, bind_into=bind, track_views=not should_close, max_rows=MAX_TABLE_ROWS
            )
    finally:
        if should_close:
            conn.close()
    if res.columns:
        txt, tbl = _capture_table(
            res.total_rows,
            len(res.columns),
            res.columns[:MAX_TABLE_COLUMNS],
            res.types[:MAX_TABLE_COLUMNS],
            (r[:MAX_TABLE_COLUMNS] for r in res.rows[:MAX_TABLE_ROWS]),
            row_count_exact=res.exact,
        )
        _disp({TABLE_MIME: tbl, "text/plain": txt}, raw=True)
        if bind:
            notebook_ns[into] = _build_bound_result(res.columns, res.types, res.rows)
    elif res.ran:
        print(f"OK ({res.rowcount} rows affected)" if res.rowcount >= 0 else "OK")
        if bind:
            notebook_ns[into] = []


def _introspect_remote_sql(spec_json, notebook_ns):
    spec = _json.loads(spec_json)
    kind, path, cid = spec["type"], spec["path"], spec["id"]
    conn, should_close = _open_remote_sql(kind, path, notebook_ns, cid=cid, create=False, readonly=True)
    tables = []
    if kind == "sqlite":
        if conn is not None:
            try:
                tables = _introspect_sqlite_schema(conn, include_temp=not should_close)
            finally:
                if should_close:
                    conn.close()
    else:
        try:
            if conn is not None:
                _sync_ddb(conn, notebook_ns, track=not should_close)
            tables = _introspect_duckdb_schema(conn, notebook_ns, include_namespace_dfs=(path == ":memory:"))
        finally:
            if conn is not None and should_close:
                conn.close()
    print("__TB_SCHEMA__" + _json.dumps(tables))


# Short aliases preserved for existing remote SQL unit tests.
_sql_st, _split_sq, _infer_t, _ns_dfs, _fmt_tbl = (
    _sql_tail_state,
    _split_sqlite_statements,
    _infer_column_types,
    _namespace_dataframes,
    _format_sql_table_name,
)
