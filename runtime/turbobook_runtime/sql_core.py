"""Shared SQL splitting, DuckDB/SQLite execution, and schema helpers (local + Colab)."""

import contextlib, datetime, re, sqlite3 as _sq, sys
from collections.abc import Callable, Sequence
from dataclasses import dataclass, field
from enum import IntEnum
from typing import Any


@dataclass(slots=True)
class _SqlResult:
    columns: list[str] = field(default_factory=list)
    types: list[str] = field(default_factory=list)
    rows: list[tuple[Any, ...]] = field(default_factory=list)
    total_rows: int = 0
    exact: bool = True
    rowcount: int = -1
    ran: bool = False


def _sql_tail_state(sql: str) -> int:
    """Return 0 if whitespace/comments, 1 if unclosed --, 2 if SQL token, 3 if unclosed /*."""
    i, n = 0, len(sql)
    while i < n:
        ch = sql[i]
        if ch.isspace():
            i += 1
        elif ch == "-" and i + 1 < n and sql[i + 1] == "-":
            if (nl := sql.find("\n", i + 2)) < 0:
                return 1
            i = nl + 1
        elif ch == "/" and i + 1 < n and sql[i + 1] == "*":
            if (end := sql.find("*/", i + 2)) < 0:
                return 3
            i = end + 2
        else:
            return 2
    return 0


class _TrigState(IntEnum):
    NONE, START, CREATE, TEMP, TRIGGER, BODY, EXPLAIN, QUERY = -1, 0, 1, 2, 3, 4, 5, 6


_TRIG_HEADER = (_TrigState.START, _TrigState.CREATE, _TrigState.TEMP, _TrigState.EXPLAIN, _TrigState.QUERY)


def _split_sqlite_statements(sql: str) -> list[str]:
    """Split SQLite SQL in O(N) time by tracking CREATE TRIGGER ... BEGIN/CASE/END depth.

    Avoids calling sqlite3.complete_statement on every semicolon inside large trigger bodies.
    """
    out: list[str] = []
    n, i, start, tok, trig, depth, dot, bs = len(sql), 0, 0, False, _TrigState.START, 0, False, False
    while i < n:
        ch = sql[i]
        if ch.isspace():
            i += 1
            continue
        if ch == "-" and i + 1 < n and sql[i + 1] == "-":
            nl = sql.find("\n", i + 2)
            i = n if nl < 0 else nl + 1
            continue
        if ch == "/" and i + 1 < n and sql[i + 1] == "*":
            end = sql.find("*/", i + 2)
            tok, i = (True, n) if end < 0 else (tok, end + 2)
            continue
        if ch == ";":
            dot = False
            if tok:
                if depth == 0:
                    if _sq.complete_statement(sql[start : i + 1]):
                        out.append(sql[start:i].strip())
                        start, tok, trig, depth, bs = i + 1, False, _TrigState.START, 0, False
                    elif trig == _TrigState.BODY:
                        depth, bs = 1, True
                elif trig == _TrigState.BODY:
                    depth, bs = 1, True
            else:
                start, trig, depth, bs = i + 1, _TrigState.START, 0, False
            i += 1
            continue
        if ch.isalpha() or ch == "_":
            j = i + 1
            while j < n and (sql[j].isalnum() or sql[j] in "_$"):
                j += 1
            w, tok = sql[i:j].upper(), True
            if not dot:
                if trig == _TrigState.START:
                    trig = _TrigState.CREATE if w == "CREATE" else (_TrigState.EXPLAIN if w == "EXPLAIN" else _TrigState.NONE)
                elif trig == _TrigState.EXPLAIN:
                    trig = _TrigState.QUERY if w == "QUERY" else (_TrigState.CREATE if w == "CREATE" else _TrigState.NONE)
                elif trig == _TrigState.QUERY:
                    trig = _TrigState.START if w == "PLAN" else _TrigState.NONE
                elif trig == _TrigState.CREATE:
                    trig = _TrigState.TRIGGER if w == "TRIGGER" else (_TrigState.TEMP if w in ("TEMP", "TEMPORARY") else _TrigState.NONE)
                elif trig == _TrigState.TEMP:
                    trig = _TrigState.TRIGGER if w == "TRIGGER" else _TrigState.NONE
                elif trig == _TrigState.TRIGGER and w == "BEGIN":
                    trig, depth, bs = _TrigState.BODY, 1, True
                elif trig == _TrigState.BODY:
                    if w == "CASE":
                        depth += 1
                    elif w == "END":
                        # Only END at statement start closes BEGIN; identifiers/aliases like `SELECT end` do not.
                        if depth > 1:
                            depth -= 1
                        elif depth == 1 and bs:
                            depth = 0
                    bs = False
            else:
                bs = False
            dot, i = False, j
            continue
        tok, dot, bs = True, ch == ".", False
        if trig in _TRIG_HEADER:
            trig = _TrigState.NONE
        if ch in ("'", '"', "`"):
            i += 1
            while i < n:
                if (j := sql.find(ch, i)) < 0:
                    i = n
                    break
                i = j + 2 if j + 1 < n and sql[j + 1] == ch else j + 1
                if i == j + 1:
                    break
        elif ch == "[":
            end = sql.find("]", i + 1)
            i = n if end < 0 else end + 1
        elif ch.isdigit():
            j = i + 1
            while j < n and (sql[j].isalnum() or sql[j] == "_"):
                j += 1
            i = j
        else:
            i += 1
    if tok and start < n:
        out.append(sql[start:].strip())
    return out


def _split_sql_statements(sql: str) -> list[str]:
    stmts, buf, i, n = [], [], 0, len(sql)
    in_lc = in_bc = False
    quote = dtag = None
    while i < n:
        ch, nxt = sql[i], sql[i + 1] if i + 1 < n else ""
        if in_lc:
            buf.append(ch)
            in_lc, i = ch != "\n", i + 1
        elif in_bc:
            if ch == "*" and nxt == "/":
                buf.append("*/")
                in_bc, i = False, i + 2
            else:
                buf.append(ch)
                i += 1
        elif dtag is not None:
            if sql.startswith(dtag, i):
                buf.append(dtag)
                i, dtag = i + len(dtag), None
            else:
                buf.append(ch)
                i += 1
        elif quote is not None:
            buf.append(ch)
            if ch == quote:
                if nxt == quote:
                    buf.append(nxt)
                    i += 2
                    continue
                quote = None
            i += 1
        elif ch == "-" and nxt == "-":
            buf.append("--")
            in_lc, i = True, i + 2
        elif ch == "/" and nxt == "*":
            buf.append("/*")
            in_bc, i = True, i + 2
        elif ch in ("'", '"'):
            buf.append(ch)
            quote, i = ch, i + 1
        elif ch == "$" and (m_tag := re.match(r"^\$[A-Za-z0-9_]*\$", sql[i:])):
            dtag = m_tag.group(0)
            buf.append(dtag)
            i += len(dtag)
        elif ch == ";":
            stmt = "".join(buf).strip()
            if stmt and _sql_tail_state(stmt) >= 2:
                stmts.append(stmt)
            buf, i = [], i + 1
        else:
            buf.append(ch)
            i += 1
    if (tail := "".join(buf).strip()) and _sql_tail_state(tail) >= 2:
        stmts.append(tail)
    return stmts


def _infer_column_types(col_names: Sequence[str], rows: Sequence[Sequence[Any]]) -> list[str]:
    inferred, sample = [], rows[:100]
    for col_idx in range(len(col_names)):
        seen: set[str] = set()
        for row in sample:
            if col_idx >= len(row) or (val := row[col_idx]) is None:
                continue
            seen.add(
                "boolean" if isinstance(val, bool)
                else "integer" if isinstance(val, int)
                else "real" if isinstance(val, float)
                else "blob" if isinstance(val, (bytes, bytearray, memoryview))
                else "timestamp" if isinstance(val, (datetime.date, datetime.datetime))
                else "text"
            )
        inferred.append("null" if not seen else next(iter(seen)) if len(seen) == 1 else "real" if seen == {"integer", "real"} else "text")
    return inferred


def _dedupe_column_names(names: Sequence[str]) -> list[str]:
    counts: dict[str, int] = {}
    unique: list[str] = []
    for name in names:
        n = counts.get(name, 0)
        counts[name] = n + 1
        unique.append(name if n == 0 else f"{name}_{n}")
    return unique


def _build_bound_result(col_names: Sequence[str], col_types: Sequence[str], rows: Sequence[Sequence[Any]], *, fallback_cls: Any = None) -> Any:
    try:
        import pandas as pd  # type: ignore[import-not-found]

        return pd.DataFrame(rows, columns=list(col_names))
    except Exception:
        pass
    try:
        import polars as pl  # type: ignore[import-not-found]

        unique = _dedupe_column_names(col_names)
        return pl.DataFrame({n: [] for n in unique}) if not rows else pl.DataFrame(rows, schema=unique, orient="row", strict=False)
    except Exception:
        pass
    return fallback_cls(col_names, col_types, rows) if fallback_cls is not None else [dict(zip(col_names, r, strict=False)) for r in rows]


_SQL_KW = frozenset(
    "add all alter analyse analyze and anti any array as asc asof asymmetric at authorization autoincrement "
    "between binary both by case cast check collate collation column commit concurrently constraint create "
    "cross default deferrable delete desc describe distinct do drop else end escape except exists false fetch "
    "for foreign freeze from full glob group having ilike in index initially inner insert intersect into is "
    "isnull join lambda lateral leading left like limit natural not nothing notnull null offset on only or "
    "order outer overlaps pivot pivot_longer pivot_wider placing positional primary qualify references "
    "returning right select semi set show similar some summarize symmetric table tablesample then to trailing "
    "transaction true union unique unpack unpivot update using values variadic verbose when where window with".split()
)


def _is_plain_sql_ident(name: str) -> bool:
    return bool(name) and name[0].isascii() and (name[0].isalpha() or name[0] == "_") and all(c.isascii() and (c.isalnum() or c == "_") for c in name) and name.lower() not in _SQL_KW


def _format_sql_table_name(parts: tuple[str, ...]) -> str:
    return ".".join(p if _is_plain_sql_ident(p) else '"' + p.replace('"', '""') + '"' for p in parts)


def _namespace_dataframes(namespace: dict[str, Any]) -> dict[str, Any]:
    df_types = tuple(t for t in (getattr(sys.modules.get(m), a, None) for m, a in (("pandas", "DataFrame"), ("polars", "DataFrame"), ("pyarrow", "Table"))) if t is not None)
    return {k: v for k, v in list(namespace.items()) if k.isidentifier() and not k.startswith("_") and isinstance(v, df_types)} if df_types else {}


def _duckdb_has_tx_api(conn: Any) -> bool:
    return callable(getattr(conn, "extract_statements", None)) and callable(getattr(conn, "rollback", None))


def _duckdb_in_tx(conn: Any) -> bool:
    if not _duckdb_has_tx_api(conn):
        return False
    try:
        r1, r2 = conn.execute("SELECT txid_current()").fetchall(), conn.execute("SELECT txid_current()").fetchall()
        return len(r1) == 1 and len(r2) == 1 and r1[0][0] == r2[0][0]
    except Exception as err:
        return "transaction" in (m := str(err).lower()) or "aborted" in m


def _prune_unregistered_views(conn: Any, unreg: set[str], tracked: set[str], in_tx: bool, errors: dict[str, Exception] | None = None) -> None:
    # Inside an explicit DuckDB tx, unregister() rolls back on abort; prune only outside tx.
    if unreg and not in_tx:
        views = None
        if _duckdb_has_tx_api(conn):
            with contextlib.suppress(Exception):
                views = {str(r[0]) for r in conn.execute("SELECT view_name FROM duckdb_views() WHERE database_name='temp' AND schema_name='main'").fetchall()}
        for name in unreg:
            if views is None or name not in views:
                tracked.discard(name)
            elif errors is not None:
                errors[name] = RuntimeError("view remained registered in DuckDB catalog")


def _save_duckdb_registry(registry: dict[int, set[str]], conn: Any, tracked: set[str]) -> None:
    if tracked:
        registry[id(conn)] = tracked
    else:
        registry.pop(id(conn), None)


def _reconcile_duckdb_registry(conn: Any, registry: dict[int, set[str]], namespace: dict[str, Any] | None = None, *, clear_all: bool = False) -> None:
    if not (tracked := registry.get(id(conn))):
        return
    in_tx = _duckdb_in_tx(conn)
    keep = set() if clear_all or namespace is None else set(_namespace_dataframes(namespace))
    rem, unreg = set(tracked), set()
    for name in list(rem):
        if name not in keep:
            with contextlib.suppress(Exception):
                conn.unregister(name)
                unreg.add(name)
    _prune_unregistered_views(conn, unreg, rem, in_tx)
    _save_duckdb_registry(registry, conn, rem)


def _sync_duckdb_registry(conn: Any, registry: dict[int, set[str]], namespace: dict[str, Any], *, track: bool = True) -> None:
    current = _namespace_dataframes(namespace)
    if not track:
        for k, v in current.items():
            with contextlib.suppress(Exception):
                conn.register(k, v)
        return
    tracked, in_tx = set(registry.get(id(conn), ())), _duckdb_in_tx(conn)
    unreg, unreg_err, reg_err = set(), {}, {}
    for k in list(tracked):
        try:
            conn.unregister(k)
            unreg.add(k)
        except Exception as err:
            unreg_err[k] = err
    _prune_unregistered_views(conn, unreg, tracked, in_tx, unreg_err)
    for k, v in current.items():
        try:
            conn.register(k, v)
            tracked.add(k)
            unreg_err.pop(k, None)
        except Exception as err:
            reg_err[k] = err
    _save_duckdb_registry(registry, conn, tracked)
    if unreg_err:
        bad = next(iter(unreg_err))
        detail = reg_err.get(bad) or unreg_err[bad]
        raise RuntimeError(f"Failed to synchronize DuckDB DataFrame view {bad!r}: {detail}") from detail


def _fetch_cursor_rows(cursor: Any, *, bind_into: bool, max_rows: int = 100) -> tuple[list[tuple[Any, ...]], int, bool]:
    if not bind_into and callable(getattr(cursor, "fetchmany", None)):
        fetched = [tuple(r) for r in cursor.fetchmany(max_rows + 1)]
        preview = fetched[:max_rows]
        return preview, len(preview), len(fetched) <= max_rows
    fetched = [tuple(r) for r in cursor.fetchall()]
    return (fetched if bind_into else fetched[:max_rows]), len(fetched), True


def _execute_sqlite_statements(conn: Any, statements: Sequence[str], *, bind_into: bool, max_rows: int = 100) -> _SqlResult:
    res, cur = _SqlResult(ran=bool(statements)), conn.cursor()
    try:
        try:
            for stmt in statements:
                cur.execute(stmt)
                if cur.description:
                    res.columns = [str(d[0]) for d in cur.description]
                    res.rows, res.total_rows, res.exact = _fetch_cursor_rows(cur, bind_into=bind_into, max_rows=max_rows)
                    res.types = _infer_column_types(res.columns, res.rows)
                else:
                    res.rowcount = cur.rowcount
        finally:
            # Finalize any active statement (e.g. INSERT ... RETURNING >101 rows) before commit.
            cur.close()
        conn.commit()
    except BaseException:
        if getattr(conn, "in_transaction", False):
            with contextlib.suppress(Exception):
                conn.rollback()
        raise
    return res


def _execute_duckdb_statements(conn: Any, sql: str, namespace: dict[str, Any], registry: dict[int, set[str]], *, bind_into: bool, track_views: bool, max_rows: int = 100) -> _SqlResult:
    res = _SqlResult()
    try:
        _sync_duckdb_registry(conn, registry, namespace, track=track_views)
        in_tx = track_views and _duckdb_in_tx(conn)
        parsed = [(st.query, getattr(getattr(st, "type", None), "name", "")) for st in conn.extract_statements(sql)] if callable(getattr(conn, "extract_statements", None)) else [(st, "") for st in _split_sql_statements(sql)]
        if not parsed:
            return res
        res.ran = True
        for stmt, st_type in parsed:
            rel = conn.execute(stmt)
            if rel is not None and getattr(rel, "description", None):
                res.columns = [str(d[0]) for d in rel.description]
                res.types = [str(d[1]) if len(d) > 1 and d[1] is not None else "ANY" for d in rel.description]
                res.rows, res.total_rows, res.exact = _fetch_cursor_rows(rel, bind_into=bind_into, max_rows=max_rows)
                if not res.exact and callable(getattr(rel, "abort", None)):
                    with contextlib.suppress(Exception):
                        rel.abort()
            elif rel is not None:
                res.rowcount = getattr(rel, "rowcount", -1)
            # Reconcile tracked temp views when a same-cell COMMIT/ROLLBACK closes a transaction.
            if track_views and (in_tx or st_type == "TRANSACTION"):
                if not (now_tx := _duckdb_in_tx(conn)):
                    _reconcile_duckdb_registry(conn, registry, namespace, clear_all=True)
                    _sync_duckdb_registry(conn, registry, namespace, track=True)
                in_tx = now_tx
    except BaseException:
        rolled_back = False
        with contextlib.suppress(Exception):
            conn.rollback()
            rolled_back = True
        if track_views:
            _reconcile_duckdb_registry(conn, registry, namespace, clear_all=rolled_back)
        raise
    return res


def _introspect_sqlite_schema(conn: Any, *, include_temp: bool) -> list[dict[str, Any]]:
    cur, raw_tbls = conn.cursor(), []
    srcs = (("main", "sqlite_master"), ("temp", "sqlite_temp_master")) if include_temp else (("main", "sqlite_master"),)
    try:
        for src, mst in srcs:
            cur.execute(f"SELECT name FROM {mst} WHERE type IN ('table','view') AND name NOT LIKE 'sqlite_%' ORDER BY name")
            for (r,) in cur.fetchall():
                tbl = str(r)
                cur.execute(f'PRAGMA {src}.table_info("{tbl.replace(chr(34), chr(34) * 2)}")')
                raw_tbls.append((src, tbl, [{"name": str(c[1]), "dtype": str(c[2] or "ANY")} for c in cur.fetchall()]))
    finally:
        cur.close()
    m_set, t_set = {t.lower() for s, t, _ in raw_tbls if s == "main"}, {t.lower() for s, t, _ in raw_tbls if s == "temp"}
    return [
        {"name": _format_sql_table_name((src, tbl) if ((src == "main" and tbl.lower() in t_set) or (src == "temp" and tbl.lower() in m_set)) else (tbl,)), "catalog": None, "schema": src, "table": tbl, "columns": cols}
        for src, tbl, cols in raw_tbls
    ]


def _introspect_duckdb_schema(conn: Any, namespace: dict[str, Any], *, include_namespace_dfs: bool, column_extractor: Callable[[Any], Sequence[Sequence[str]]] | None = None) -> list[dict[str, Any]]:
    grouped: dict[tuple[str, str, str], list[dict[str, str]]] = {}
    cur_cat, cur_sch, all_cats, def_sch, tmp_sch = "memory", "main", set(), set(), set()
    if conn is not None:
        cur = conn.execute(
            "SELECT table_catalog, table_schema, table_name, column_name, data_type, current_catalog(), current_schema() "
            "FROM information_schema.columns WHERE table_schema NOT IN ('information_schema','pg_catalog') "
            "ORDER BY table_catalog, table_schema, table_name, ordinal_position"
        )
        for r in cur.fetchall():
            if len(r) >= 5:
                cat, sch, tbl, col, dt = str(r[0]), str(r[1]), str(r[2]), str(r[3]), str(r[4])
                if len(r) >= 6 and r[5] is not None:
                    cur_cat = str(r[5])
                if len(r) >= 7 and r[6] is not None:
                    cur_sch = str(r[6])
            else:
                cat, sch, tbl, col, dt = cur_cat, cur_sch, str(r[0]), str(r[1]), str(r[2])
            grouped.setdefault((cat, sch, tbl), []).append({"name": col, "dtype": dt})
        all_cats = {c.lower() for c, _, _ in grouped} | {cur_cat.lower(), "temp"}
        def_sch = {s.lower() for c, s, _ in grouped if c == cur_cat}
        tmp_sch = {s.lower() for c, s, _ in grouped if c == "temp"}
        if callable(getattr(conn, "rollback", None)):
            with contextlib.suppress(Exception):
                for sc, ss in conn.execute("SELECT catalog_name, schema_name FROM information_schema.schemata").fetchall():
                    scl, ssl = str(sc).lower(), str(ss).lower()
                    all_cats.add(scl)
                    if scl == cur_cat.lower():
                        def_sch.add(ssl)
                    elif scl == "temp":
                        tmp_sch.add(ssl)
    cur_tbls = {t.lower() for c, s, t in grouped if c == cur_cat and (s or "main") == cur_sch}
    main_tbls = {t.lower() for c, s, t in grouped if c == cur_cat and (s or "main") == "main"}
    tmp_main = {t.lower() for c, s, t in grouped if c == "temp" and (s or "main") == "main"}
    tmp_pairs = {((s or "main").lower(), t.lower()) for c, s, t in grouped if c == "temp"}
    seen_tmp: set[str] = set()
    tmp_parts = lambda t: ("temp", "main", t) if "temp" in def_sch else (("temp", t) if t.lower() in (cur_tbls | main_tbls) else (t,))
    tables: list[dict[str, Any]] = []
    for (cat, sch, tbl), cols in grouped.items():
        sn = sch or "main"
        if cat == cur_cat:
            if sn == cur_sch and tbl.lower() in tmp_main:
                parts: tuple[str, ...] = (cat, sn, tbl)
            elif sn == cur_sch and not (cur_sch != "main" and tbl.lower() in main_tbls):
                parts = (tbl,)
            else:
                parts = (cat, sn, tbl) if (sn.lower() in all_cats or (sn.lower(), tbl.lower()) in tmp_pairs) else (sn, tbl)
        elif cat == "temp":
            if sn == "main":
                seen_tmp.add(tbl.lower())
                parts = tmp_parts(tbl)
            else:
                parts = ("temp", sn, tbl)
        else:
            parts = ((cat, sn, tbl) if cat.lower() in (def_sch | tmp_sch) else (cat, tbl)) if sn == "main" else (cat, sn, tbl)
        tables.append({"name": _format_sql_table_name(parts), "catalog": cat, "schema": sn, "table": tbl, "columns": cols})
    if include_namespace_dfs:
        seen = {t["name"].lower() for t in tables} | seen_tmp
        for name, val in sorted(namespace.items()):
            if name.lower() not in seen and name.isidentifier() and not name.startswith("_"):
                if column_extractor is not None:
                    df_cols = column_extractor(val)
                elif hasattr(val, "schema") and hasattr(val.schema, "items"):
                    df_cols = [(str(n), str(d)) for n, d in list(val.schema.items())[:200]]
                elif hasattr(val, "dtypes") and hasattr(val, "columns"):
                    df_cols = [(str(n), str(d)) for n, d in zip(list(val.columns)[:200], list(val.dtypes)[:200])]
                else:
                    df_cols = ()
                if df_cols:
                    tables.append({"name": _format_sql_table_name(tmp_parts(name)), "catalog": "temp", "schema": "main", "table": name, "columns": [{"name": str(c[0]), "dtype": str(c[1])} for c in df_cols]})
    return tables
