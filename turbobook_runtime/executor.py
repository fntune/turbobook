"""
Python code execution with AST-based result handling.
"""

import ast
import sys
import traceback
from contextlib import redirect_stdout, redirect_stderr
from io import StringIO
from typing import Any, Callable

from turbobook_runtime.protocol import send_context_snapshot, send_error, send_execute_result, send_stream


def execute_cell(
    code: str,
    globals_dict: dict[str, Any],
    req_id: str,
    ipc_stdout=None,
) -> None:
    """
    Execute a cell of Python code.

    - Captures stdout/stderr
    - Handles multi-statement code
    - Emits execute_result for last expression

    Args:
        ipc_stdout: Optional binary stream for IPC output (for testing).
    """
    stdout_capture = StringIO()
    stderr_capture = StringIO()
    result = None
    error = None

    try:
        with redirect_stdout(stdout_capture), redirect_stderr(stderr_capture):
            result = _execute_ast(code, globals_dict)

    except KeyboardInterrupt:
        error = ("Interrupted", "Execution interrupted", [])

    except Exception as e:
        tb_lines = traceback.format_exception(type(e), e, e.__traceback__)
        error = (type(e).__name__, str(e), tb_lines)

    # Send captured stdout (outside redirect)
    stdout_text = stdout_capture.getvalue()
    if stdout_text:
        send_stream(req_id, "stdout", stdout_text, ipc_stdout)

    # Send captured stderr (outside redirect)
    stderr_text = stderr_capture.getvalue()
    if stderr_text:
        send_stream(req_id, "stderr", stderr_text, ipc_stdout)

    # Send error or result (outside redirect)
    if error:
        send_error(req_id, *error, ipc_stdout)
    elif result is not None:
        _emit_result(req_id, result, ipc_stdout)

    # Send context snapshot for AI features
    _send_context_snapshot(req_id, globals_dict, ipc_stdout)


def _execute_ast(code: str, globals_dict: dict[str, Any]) -> Any:
    """
    AST-based execution: exec all but last statement, eval last if expression.

    This correctly handles code like "x = 1; x" where the last expression
    should be evaluated and returned.

    Returns the result of the last expression, or None.
    """
    tree = ast.parse(code, mode="exec")

    if not tree.body:
        return None

    last = tree.body[-1]

    # Execute all statements except last
    if len(tree.body) > 1:
        exec_tree = ast.Module(body=tree.body[:-1], type_ignores=[])
        exec(compile(exec_tree, "<cell>", "exec"), globals_dict)

    # If last statement is an expression, eval and return result
    if isinstance(last, ast.Expr):
        result = eval(
            compile(ast.Expression(body=last.value), "<cell>", "eval"),
            globals_dict,
        )
        return result
    else:
        # Execute the last statement normally
        exec_tree = ast.Module(body=[last], type_ignores=[])
        exec(compile(exec_tree, "<cell>", "exec"), globals_dict)
        return None


def _emit_result(req_id: str, result: Any, ipc_stdout=None) -> None:
    """Format and send an execution result."""
    data = {"text/plain": repr(result)}

    # Try to get a nicer representation for common types
    try:
        # Check for pandas DataFrame/Series
        if hasattr(result, "to_string") and hasattr(result, "shape"):
            data["text/plain"] = _format_dataframe(result)
        # Check for list of dicts (common tabular data)
        elif isinstance(result, list) and result and isinstance(result[0], dict):
            data["text/plain"] = _format_table(result)
    except Exception:
        pass

    send_execute_result(req_id, data, ipc_stdout)


def _format_dataframe(df: Any) -> str:
    """Format a pandas DataFrame for terminal output."""
    rows, cols = df.shape
    max_rows = 20

    try:
        # Try tabulate for nicer output
        import tabulate
        if rows <= max_rows:
            return tabulate.tabulate(df, headers="keys", tablefmt="simple")
        else:
            head = tabulate.tabulate(df.head(10), headers="keys", tablefmt="simple")
            return f"{head}\n... ({rows} rows × {cols} cols)"
    except ImportError:
        # Fall back to pandas to_string
        if rows <= max_rows:
            return df.to_string()
        else:
            return f"{df.head(10).to_string()}\n... ({rows} rows × {cols} cols)"


def _format_table(data: list[dict]) -> str:
    """Format a list of dicts as a table."""
    try:
        import tabulate
        return tabulate.tabulate(data, headers="keys", tablefmt="simple")
    except ImportError:
        # Simple fallback
        if not data:
            return "[]"
        keys = list(data[0].keys())
        lines = [" | ".join(str(k) for k in keys)]
        lines.append("-" * len(lines[0]))
        for row in data[:20]:
            lines.append(" | ".join(str(row.get(k, "")) for k in keys))
        if len(data) > 20:
            lines.append(f"... ({len(data)} rows)")
        return "\n".join(lines)


def _send_context_snapshot(req_id: str, globals_dict: dict[str, Any], ipc_stdout=None) -> None:
    """Introspect globals and send context snapshot for AI features."""
    variables = []
    for name, value in globals_dict.items():
        if name.startswith("_") or name == "__builtins__":
            continue

        try:
            var_info: dict[str, Any] = {"name": name, "type": type(value).__name__}

            # DataFrame introspection (pandas)
            if hasattr(value, "shape") and hasattr(value, "columns") and hasattr(value, "dtypes"):
                try:
                    var_info["shape"] = list(value.shape)
                    cols = list(value.columns)
                    var_info["columns"] = cols[:50]
                    if len(cols) > 50:
                        var_info["columns_truncated"] = len(cols)
                    var_info["dtypes"] = {str(k): str(v) for k, v in list(value.dtypes.items())[:50]}
                except Exception:
                    var_info["repr"] = f"<DataFrame {getattr(value, 'shape', '?')}>"
            # NumPy array introspection
            elif hasattr(value, "shape") and hasattr(value, "dtype"):
                try:
                    var_info["shape"] = list(value.shape)
                    var_info["dtype"] = str(value.dtype)
                except Exception:
                    var_info["repr"] = "<numpy array>"
            else:
                try:
                    r = repr(value)
                    var_info["repr"] = r[:200] if len(r) <= 200 else r[:200] + "..."
                except Exception:
                    var_info["repr"] = "<unable to repr>"

            variables.append(var_info)
        except Exception:
            # Skip variables that cause any issues during introspection
            continue

    send_context_snapshot(req_id, variables, ipc_stdout)
