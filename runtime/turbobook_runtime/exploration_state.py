"""Transfer selected Python values without importing user classes."""

import base64
import binascii
import io
import json
import keyword
import math
import re
import sys
from importlib import import_module
from typing import Any


MAX_SNAPSHOT_BYTES = 6 * 1024 * 1024
MAX_VALUE_BYTES = 4 * 1024 * 1024
MAX_VARIABLES = 200
MAX_TRANSFER_NAMES = 32
MAX_ITEMS = 100_000
MAX_DEPTH = 24
_PRIMITIVE_TYPES = (type(None), bool, int, float, str, list, tuple, dict)
_SENSITIVE_NAME = re.compile(
    r"(^|_)(password|passwd|passphrase|token|secret|credentials?|authorization|cookie|"
    r"private_key|access_key|api_key|auth_key|session_key)(_|$)", re.IGNORECASE
)
_SENSITIVE_VALUE = re.compile(
    r"-----BEGIN [A-Z ]*PRIVATE KEY-----|\bBearer [A-Za-z0-9._-]+|"
    r"\b(?:sk-(?:proj-)?|gh[pousr]_|github_pat_|AIza)[A-Za-z0-9_-]{12,}|"
    r"://[^/\s@]+:[^/\s@]+@", re.IGNORECASE
)


class UnsupportedValue(ValueError):
    """The variable cannot be transferred."""


def _name_is_public(name: str) -> bool:
    if type(name) is not str or not 0 < len(name) <= 128:
        return False
    return (
        name.isidentifier()
        and not keyword.iskeyword(name)
        and name not in ("display", "get_ipython", "In", "Out")
        and not name.startswith("_")
        and _text_is_public(name)
    )


def _text_is_public(value: str) -> bool:
    normalized = re.sub(r"[\s.-]+", "_", value)
    normalized = re.sub(r"([A-Z]+)([A-Z][a-z])", r"\1_\2", normalized)
    normalized = re.sub(r"([a-z0-9])([A-Z])", r"\1_\2", normalized)
    return not (_SENSITIVE_NAME.search(normalized) or _SENSITIVE_VALUE.search(value))


def _kind(value: Any) -> str | None:
    value_type = type(value)
    if any(value_type is allowed for allowed in _PRIMITIVE_TYPES):
        return "python"
    for module_name, type_name, kind in (
        ("numpy", "ndarray", "numpy"),
        ("pandas", "DataFrame", "pandas"),
        ("polars", "DataFrame", "polars"),
        ("pyarrow", "Table", "arrow"),
    ):
        module = sys.modules.get(module_name)
        if module is not None and value_type is vars(module).get(type_name):
            return kind
    return None


def _json_bytes(value: object) -> bytes:
    return json.dumps(value, ensure_ascii=True, allow_nan=False, separators=(",", ":")).encode()


def _primitive(value: Any, budget: list[int], depth: int = 0) -> Any:
    # Each value consumes an item and an approximate byte allowance before encoding.
    budget[0] -= 1
    budget[1] -= 4
    if budget[0] < 0 or budget[1] < 0 or depth > MAX_DEPTH:
        raise UnsupportedValue("Value exceeds the transfer size or depth limit.")
    value_type = type(value)
    if value_type is str:
        if len(value) > budget[1]:
            raise UnsupportedValue("Text exceeds the transfer size limit.")
        budget[1] -= len(value)
        if _SENSITIVE_VALUE.search(value):
            raise UnsupportedValue("The value contains text that can be a credential.")
        return value
    if value_type is float:
        if not math.isfinite(value):
            raise UnsupportedValue("Non-finite Python floats are not supported.")
        return value
    if value_type is int:
        if value.bit_length() > 64:
            raise UnsupportedValue("Integers larger than 64 bits are not supported.")
        return value
    if value_type is type(None) or value_type is bool:
        return value
    if value_type is list or value_type is tuple or value_type is dict:
        if len(value) > budget[0]:
            raise UnsupportedValue("The collection exceeds the transfer item limit.")
        if value_type is dict:
            items = {}
            for key, item in value.items():
                if type(key) is not str or len(key) > 1024 or not _text_is_public(key):
                    raise UnsupportedValue("Use string keys without credential names.")
                budget[1] -= len(key)
                items[key] = _primitive(item, budget, depth + 1)
            return ["dict", items]
        tag = "tuple" if value_type is tuple else "list"
        return [tag, [_primitive(item, budget, depth + 1) for item in value]]
    raise UnsupportedValue("The value contains an unsupported type.")


def _decode_primitive(value: Any) -> Any:
    if type(value) is not list:
        return value
    tag, items = value
    if tag == "dict":
        return {key: _decode_primitive(item) for key, item in items.items()}
    if tag == "tuple":
        return tuple(_decode_primitive(item) for item in items)
    if tag == "list":
        return [_decode_primitive(item) for item in items]
    raise UnsupportedValue("The Python value has an unknown transfer type.")


def _columns(value: Any, kind: str) -> list[str] | None:
    columns = value.column_names if kind == "arrow" else list(value.columns)
    if len(columns) > 200 or any(
        type(name) is not str or len(name) > 128 or not _text_is_public(name) for name in columns
    ):
        return None
    if len(set(columns)) != len(columns):
        return None
    return columns


def _supported_array(value: Any) -> bool:
    dtype = value.dtype
    return dtype.kind in "biufcmM" and not dtype.hasobject and not dtype.metadata


def _array_bytes(value: Any) -> bytes:
    import numpy

    if not _supported_array(value) or value.nbytes > MAX_VALUE_BYTES:
        raise UnsupportedValue("Only bounded numeric, boolean and date arrays can be copied.")
    buffer = io.BytesIO()
    numpy.save(buffer, value, allow_pickle=False)
    return buffer.getvalue()


def _arrow_text_fields(table: Any) -> list[str]:
    types = import_module("pyarrow").types
    names = []
    for field in table.schema:
        if types.is_string(field.type) or types.is_large_string(field.type):
            names.append(field.name)
        elif not any(
            predicate(field.type)
            for predicate in (
                types.is_null, types.is_boolean, types.is_integer,
                types.is_floating, types.is_temporal, types.is_decimal,
            )
        ):
            raise UnsupportedValue("The table contains an unsupported column type.")
    return names


def _pandas_dtypes(value: Any) -> list[Any]:
    pandas = import_module("pandas")
    numpy = import_module("numpy")
    if type(value.index) is not pandas.RangeIndex:
        raise UnsupportedValue("Use a default or range index for pandas transfers.")
    if value.attrs or value.index.name is not None or value.columns.name is not None:
        raise UnsupportedValue("Remove DataFrame attributes and axis names before copying.")
    supported = (
        pandas.StringDtype, pandas.BooleanDtype,
        pandas.Int8Dtype, pandas.Int16Dtype, pandas.Int32Dtype, pandas.Int64Dtype,
        pandas.UInt8Dtype, pandas.UInt16Dtype, pandas.UInt32Dtype, pandas.UInt64Dtype,
        pandas.Float32Dtype, pandas.Float64Dtype,
    )
    dtypes = list(value.dtypes)
    for dtype in dtypes:
        if any(type(dtype) is allowed for allowed in supported):
            continue
        if not isinstance(dtype, numpy.dtype) or dtype.metadata or dtype.kind not in "ObiufmM":
            raise UnsupportedValue("The pandas table contains an unsupported column type.")
    return dtypes


def _check_polars_schema(value: Any) -> None:
    polars = import_module("polars")
    if any(dtype.is_nested() or dtype == polars.Object for dtype in value.dtypes):
        raise UnsupportedValue("Use flat Polars columns without Python objects.")


def _check_arrow_metadata(value: Any) -> None:
    if value.schema.metadata or any(field.metadata for field in value.schema):
        raise UnsupportedValue("Remove application metadata before copying an Arrow table.")


def _validated_arrow_table(value: Any, kind: str, limit: int) -> Any:
    try:
        pyarrow = import_module("pyarrow")
    except ImportError as error:
        raise UnsupportedValue("Install PyArrow in both Python environments.") from error

    columns = _columns(value, kind)
    if columns is None:
        raise UnsupportedValue("Use up to 200 distinct text column names without credential names.")
    if kind == "arrow":
        _check_arrow_metadata(value)
        table = value
    elif kind == "pandas":
        numpy = import_module("numpy")
        pandas = import_module("pandas")
        string_budget = limit
        for name, dtype in zip(columns, _pandas_dtypes(value), strict=True):
            # Object columns can invoke user-defined conversion methods during serialization.
            if isinstance(dtype, numpy.dtype) and dtype.kind == "O":
                for item in value[name]:
                    if type(item) is str:
                        string_budget -= len(item)
                        if string_budget < 0:
                            raise UnsupportedValue("The table exceeds the transfer size limit.")
                    elif item is pandas.NA:
                        raise UnsupportedValue("Use the pandas string dtype for text with pd.NA.")
                    elif item is not None:
                        raise UnsupportedValue("Only plain text or null object columns can be copied.")
        table = pyarrow.Table.from_pandas(value)
    else:
        _check_polars_schema(value)
        if value.estimated_size() > limit:
            raise UnsupportedValue("The table exceeds the transfer size limit.")
        table = value.to_arrow()
    if table.nbytes > limit:
        raise UnsupportedValue("The table exceeds the transfer size limit.")
    for name in _arrow_text_fields(table):
        for chunk in table[name].chunks:
            for item in chunk:
                text = item.as_py()
                if text is not None and _SENSITIVE_VALUE.search(text):
                    raise UnsupportedValue("The table contains text that can be a credential.")
    return table


def _table_bytes(value: Any, kind: str) -> bytes:
    rows, columns = value.shape
    if rows * max(columns, 1) > MAX_ITEMS:
        raise UnsupportedValue("Use a smaller table for exploration.")
    table = _validated_arrow_table(value, kind, MAX_VALUE_BYTES)
    pyarrow = import_module("pyarrow")
    sink = pyarrow.BufferOutputStream()
    with pyarrow.ipc.new_stream(sink, table.schema) as writer:
        writer.write_table(table)
    return sink.getvalue().to_pybytes()


def _encode_value(value: Any) -> dict[str, Any]:
    kind = _kind(value)
    if kind == "python":
        payload = _primitive(value, [MAX_ITEMS, MAX_VALUE_BYTES])
    elif kind == "numpy":
        payload = base64.b64encode(_array_bytes(value)).decode("ascii")
    elif kind in ("pandas", "polars"):
        payload = base64.b64encode(_table_bytes(value, kind)).decode("ascii")
    else:
        raise UnsupportedValue("Only Python data, NumPy arrays, and supported tables can be copied.")
    encoded = {"kind": kind, "payload": payload}
    if len(_json_bytes(encoded)) > MAX_VALUE_BYTES:
        raise UnsupportedValue("The encoded value exceeds the 4 MiB transfer limit.")
    return encoded


def _restore_table(table: Any, kind: str) -> Any:
    if kind == "pandas":
        frame = table.to_pandas()
        # Pandas 3 infers StringDtype for object text, changing None to NaN.
        # Reconstruct only the affected columns from the original Arrow values.
        dtypes = frame.dtypes
        for column in table.schema.pandas_metadata["columns"]:
            name = column["field_name"]
            if column["numpy_type"] == "object" and str(dtypes[name]) != "object":
                frame[name] = import_module("pandas").Series(
                    table[name].to_pylist(), index=frame.index, dtype=object
                )
        return frame
    if kind == "polars":
        return import_module("polars").from_arrow(table)
    return table


def _decode_value(encoded: dict[str, Any]) -> Any:
    kind = encoded["kind"]
    payload = encoded["payload"]
    if kind == "python":
        return _decode_primitive(payload)
    raw = base64.b64decode(payload, validate=True)
    if kind == "numpy":
        import numpy

        return numpy.load(io.BytesIO(raw), allow_pickle=False)
    if kind in ("pandas", "polars"):
        import pyarrow

        with pyarrow.ipc.open_stream(raw) as reader:
            table = reader.read_all()
        return _restore_table(table, kind)
    raise UnsupportedValue("The snapshot includes an unknown transfer type.")


def _variable(name: str, value: Any, *, preview: bool) -> dict[str, Any] | None:
    value_type = type(value)
    if value_type is type(sys) or any(
        base is type for base in type.__dict__["__mro__"].__get__(value_type)
    ):
        return None
    type_name = type.__dict__["__name__"].__get__(value_type)
    kind = _kind(value)
    # Eligibility uses type and schema only. Capture checks the selected contents and quota.
    checkpointable = kind is not None
    transferable = checkpointable and kind != "arrow"
    result: dict[str, Any] = {"name": name, "type_name": type_name}
    if kind == "python":
        result["size_bytes"] = sys.getsizeof(value)
        result["size_kind"] = "shallow"
        if value_type in (dict, list, tuple):
            result["shape"] = str((len(value),))
            checkpointable = len(value) < MAX_ITEMS
        elif value_type is float:
            checkpointable = math.isfinite(value)
        elif value_type is int:
            checkpointable = value.bit_length() <= 64
        elif value_type is str:
            checkpointable = len(value) <= MAX_VALUE_BYTES
    if kind == "numpy":
        result["shape"] = str(value.shape)
        result["size_bytes"] = int(value.nbytes)
        checkpointable = _supported_array(value)
        transferable = value.nbytes <= MAX_VALUE_BYTES
        if preview:
            result["preview"] = f"{value.dtype} array of shape {value.shape}"
    if kind in ("pandas", "polars", "arrow"):
        rows, width = value.shape
        result["shape"] = str((rows, width))
        columns = _columns(value, kind)
        checkpointable = bool(columns)
        transferable = kind != "arrow" and rows * max(1, width) <= MAX_ITEMS
        if checkpointable:
            try:
                if kind == "arrow":
                    _check_arrow_metadata(value)
                    _arrow_text_fields(value)
                    result["size_bytes"] = value.nbytes
                elif kind == "polars":
                    _check_polars_schema(value)
                    result["size_bytes"] = value.estimated_size()
                    result["size_kind"] = "estimated"
                else:
                    numpy = import_module("numpy")
                    dtypes = _pandas_dtypes(value)
                    # Extension array memory hooks can call user code.
                    if all(isinstance(dtype, numpy.dtype) for dtype in dtypes):
                        result["size_bytes"] = sum(dtype.itemsize for dtype in dtypes) * rows
                        result["size_kind"] = "shallow"
            except UnsupportedValue:
                checkpointable = False
        if preview and columns is not None and kind != "arrow":
            result["columns"] = columns
            result["preview"] = f"{rows} rows × {width} columns"
    result["transferable"] = transferable and checkpointable
    if not preview:
        result["checkpointable"] = checkpointable
    if kind == "python" and preview:
        try:
            _primitive(value, [100, 1024])
        except UnsupportedValue:
            result["preview"] = f"{type_name} value"
        else:
            result["preview"] = repr(value)[:512]
    result["operations"] = ["inspect_variable"]
    if result["transferable"]:
        result["operations"].append("import_variables")
    return result


def inspect_runtime(namespace: dict[str, Any]) -> dict[str, Any]:
    """Return metadata without displaying values or executing user code."""
    variables = []
    for name, value in namespace.items():
        if not _name_is_public(name):
            continue
        info = _variable(name, value, preview=False)
        if info is not None:
            variables.append(info)
        if len(variables) == MAX_VARIABLES:
            break
    return {"language": "python", "variables": variables}


def inspect_variable(namespace: dict[str, Any], name: str) -> dict[str, Any]:
    """Return a bounded preview of one permitted value."""
    if not _name_is_public(name) or name not in namespace:
        raise UnsupportedValue("The variable is unavailable for exploration.")
    info = _variable(name, namespace[name], preview=True)
    if info is None:
        raise UnsupportedValue("The variable is unavailable for exploration.")
    return {"variable": info}


def make_snapshot(
    namespace: dict[str, Any], names: list[str]
) -> tuple[dict[str, Any], list[dict[str, str]]]:
    """Encode the requested values and report any values that must be skipped."""
    if type(names) is not list or not 0 < len(names) <= MAX_TRANSFER_NAMES or any(
        type(name) is not str for name in names
    ):
        raise ValueError("Select 1 to 32 variable names.")
    values: dict[str, Any] = {}
    skipped = []
    remaining = MAX_SNAPSHOT_BYTES - 1024
    for name in dict.fromkeys(names):
        if not _name_is_public(name) or name not in namespace:
            skipped.append({"name": name, "reason": "The variable is unavailable for exploration."})
            continue
        try:
            encoded = _encode_value(namespace[name])
            size = len(_json_bytes({name: encoded}))
            if size > remaining:
                raise UnsupportedValue("The selected variables exceed the 6 MiB transfer limit.")
        except (ValueError, TypeError, ImportError) as error:
            message = str(error) if isinstance(error, UnsupportedValue) else "Cannot encode this value."
            skipped.append({"name": name, "reason": message})
            continue
        values[name] = encoded
        remaining -= size
    return values, skipped


def install_snapshot(namespace: dict[str, Any], values: dict[str, Any]) -> dict[str, Any]:
    """Import a copy into the exploration namespace."""
    imported = []
    skipped = []
    for name, encoded in values.items():
        if not _name_is_public(name):
            skipped.append({"name": name, "reason": "The variable is unavailable for exploration."})
            continue
        try:
            namespace[name] = _decode_value(encoded)
        except (ImportError, ValueError, binascii.Error):
            skipped.append({"name": name, "reason": "Cannot decode this value in Explore."})
            continue
        imported.append(name)
    return {"imported": imported, "skipped": skipped}
