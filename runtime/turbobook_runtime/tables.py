"""Bounded table previews shared by local and Colab interpreters."""

import datetime
import json
import math
import numbers
import sys
from collections.abc import Iterable, Sequence
from typing import Any


MAX_TABLE_ROWS = 100
MAX_TABLE_COLUMNS = 32
MAX_TABLE_BYTES = 256 * 1024
MAX_VALUE_BYTES = 1024
TABLE_MIME = "application/vnd.turbobook.table+json"


def _encode(value: object) -> bytes:
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode(
        "utf-8", errors="replace"
    )


def _clip(text: str, limit: int) -> tuple[str, bool]:
    # Limit the input to the encoder as a Unicode character uses at least one byte.
    encoded = text[:limit].encode("utf-8", errors="replace")
    if len(text) > limit or len(encoded) > limit:
        return encoded[: max(limit - 3, 0)].decode("utf-8", errors="ignore") + "…", True
    return encoded.decode("utf-8"), False


def _scalar(value: Any) -> tuple[str | float | int | bool | None, bool]:
    pandas = sys.modules.get("pandas")
    if value is None or value is getattr(pandas, "NA", None) or value is getattr(pandas, "NaT", None):
        return None, False
    numpy = sys.modules.get("numpy")
    if isinstance(value, bool) or isinstance(value, getattr(numpy, "bool_", ())):
        return bool(value), False
    if isinstance(value, numbers.Integral):
        integer = int(value)
        if -(2**53 - 1) <= integer <= 2**53 - 1:
            return integer, False
        # JSON clients can represent large integers precisely as strings.
        if integer.bit_length() <= 4096:
            return _clip(str(integer), MAX_VALUE_BYTES)
        return ("-…" if integer < 0 else "…"), True
    if isinstance(value, numbers.Real):
        number = float(value)
        return (number if math.isfinite(number) else None), False
    decimal_mod = sys.modules.get("decimal")
    if isinstance(value, getattr(decimal_mod, "Decimal", ())):
        return _clip(str(value), MAX_VALUE_BYTES)
    if isinstance(value, (datetime.date, datetime.time)):
        return _clip(value.isoformat(), MAX_VALUE_BYTES)
    if isinstance(value, (bytes, bytearray, memoryview)):
        raw = value if isinstance(value, bytes) else bytes(value)
        clipped = raw[: MAX_VALUE_BYTES // 4]
        text, truncated = _clip(repr(clipped), MAX_VALUE_BYTES)
        return text, truncated or len(raw) > len(clipped)
    return _clip(value if isinstance(value, str) else repr(value), MAX_VALUE_BYTES)


def _capture_table(
    total_rows: int,
    total_columns: int,
    names: Iterable[object],
    types: Iterable[object],
    rows: Iterable[Sequence[object]],
    *,
    row_count_exact: bool = True,
) -> tuple[str, str]:
    columns = [
        {"name": _clip(str(name), 256)[0], "dtype": _clip(str(dtype), 128)[0]}
        for name, dtype in zip(names, types, strict=True)
    ]
    values: list[list[str | float | int | bool | None]] = []
    preview: dict[str, Any] = {
        "total_rows": total_rows,
        "total_columns": total_columns,
        "columns": columns,
        "rows": values,
        "omitted_rows": total_rows,
        "omitted_columns": total_columns - len(columns),
        "truncated_values": 0,
        "row_count_exact": row_count_exact,
        "has_more": not row_count_exact,
    }
    available = MAX_TABLE_BYTES - len(_encode(preview)) - 32
    for row in rows:
        scalars = [_scalar(value) for value in row]
        converted = [value for value, _ in scalars]
        available -= len(_encode(converted)) + 1
        if available < 0:
            break
        values.append(converted)
        preview["truncated_values"] += sum(truncated for _, truncated in scalars)
    preview["omitted_rows"] = max(0, total_rows - len(values))

    row_label = f"{total_rows:,}" if row_count_exact else f"{len(values):,}+"
    heading = f"{row_label} rows × {total_columns:,} columns"
    text_rows = [" | ".join(_clip(column["name"], 24)[0] for column in columns[:8])]
    text_rows.extend(
        " | ".join(_clip("null" if value is None else str(value), 24)[0] for value in row[:8])
        for row in values[:8]
    )
    if not row_count_exact or total_rows > 8 or total_columns > 8 or preview["truncated_values"]:
        text_rows.append("… (preview)")
    return "\n".join([heading, *text_rows]), _encode(preview).decode("utf-8")


def _pandas_table(value: Any) -> tuple[str, str]:
    count, width = value.shape
    index = value.index
    default = (
        isinstance(index, sys.modules["pandas"].RangeIndex)
        and index.name is None and index.start == 0 and index.step == 1
    )
    levels = 0 if default else index.nlevels
    # Slice first. Converting an entire index can materialize millions of labels.
    subset = value.iloc[:MAX_TABLE_ROWS, :max(0, MAX_TABLE_COLUMNS - levels)]
    if levels:
        subset = subset.reset_index(allow_duplicates=True).iloc[:, :MAX_TABLE_COLUMNS]
    rows = subset.itertuples(index=False, name=None) if len(subset.columns) else ([] for _ in range(len(subset)))
    return _capture_table(count, width + levels, subset.columns, subset.dtypes, rows)


def _polars_table(value: Any) -> tuple[str, str]:
    count, width = value.shape
    subset = value.head(MAX_TABLE_ROWS).select(value.columns[:MAX_TABLE_COLUMNS])
    return _capture_table(count, width, subset.columns, subset.dtypes, subset.iter_rows())


def register_table_formatter(shell: Any) -> None:
    """Add a native preview alongside the kernel's normal plain-text result."""
    from IPython.core.formatters import BaseFormatter

    class TableFormatter(BaseFormatter):
        def __call__(self, obj: Any) -> dict[str, Any] | None:
            if not self.enabled:
                return None
            if isinstance(obj, getattr(sys.modules.get("pandas"), "DataFrame", ())):
                return json.loads(_pandas_table(obj)[1])
            if isinstance(obj, getattr(sys.modules.get("polars"), "DataFrame", ())):
                return json.loads(_polars_table(obj)[1])
            return None

    shell.display_formatter.formatters[TABLE_MIME] = TableFormatter(format_type=TABLE_MIME)
