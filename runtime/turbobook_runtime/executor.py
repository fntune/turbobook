import ast
import sys
import io
import traceback
import contextlib
from typing import Callable


class CellExecutor:
    """Executes Python code cells with persistent globals."""

    def __init__(self, globals_dict: dict) -> None:
        self.globals = globals_dict

    def execute(self, code: str, cell_id: str, send_fn: Callable[[dict], None]) -> None:
        """Execute code. Calls send_fn with output messages as they happen.

        Messages sent via send_fn:
        - {"method": "stream", "params": {"id": cell_id, "name": "stdout"|"stderr", "text": "..."}}
        - {"method": "execute_result", "params": {"id": cell_id, "data": {"text/plain": "..."}}}
        - {"method": "error", "params": {"id": cell_id, "ename": "...", "evalue": "...", "traceback": [...]}}
        """
        try:
            tree = ast.parse(code, mode="exec")
        except SyntaxError as e:
            send_fn({
                "method": "error",
                "params": {
                    "id": cell_id,
                    "ename": type(e).__name__,
                    "evalue": str(e),
                    "traceback": traceback.format_exception(e),
                },
            })
            return

        # Split: if last statement is an expression, eval it separately
        expr_node = None
        if tree.body and isinstance(tree.body[-1], ast.Expr):
            expr_node = tree.body.pop()

        stmts_code = compile(tree, "<cell>", "exec") if tree.body else None
        eval_code = None
        if expr_node is not None:
            eval_code = compile(ast.Expression(body=expr_node.value), "<cell>", "eval")

        stdout_buf = io.StringIO()
        stderr_buf = io.StringIO()

        try:
            with contextlib.redirect_stdout(stdout_buf), contextlib.redirect_stderr(stderr_buf):
                if stmts_code is not None:
                    exec(stmts_code, self.globals)

                result = None
                if eval_code is not None:
                    result = eval(eval_code, self.globals)
        except Exception as e:
            # Flush any partial output before sending error
            self._flush_streams(stdout_buf, stderr_buf, cell_id, send_fn)
            send_fn({
                "method": "error",
                "params": {
                    "id": cell_id,
                    "ename": type(e).__name__,
                    "evalue": str(e),
                    "traceback": traceback.format_exception(e),
                },
            })
            return

        self._flush_streams(stdout_buf, stderr_buf, cell_id, send_fn)

        if eval_code is not None and result is not None:
            send_fn({
                "method": "execute_result",
                "params": {
                    "id": cell_id,
                    "data": {"text/plain": repr(result)},
                },
            })

    def _flush_streams(
        self,
        stdout_buf: io.StringIO,
        stderr_buf: io.StringIO,
        cell_id: str,
        send_fn: Callable[[dict], None],
    ) -> None:
        """Send any captured stdout/stderr as stream messages."""
        stdout_text = stdout_buf.getvalue()
        if stdout_text:
            send_fn({
                "method": "stream",
                "params": {"id": cell_id, "name": "stdout", "text": stdout_text},
            })

        stderr_text = stderr_buf.getvalue()
        if stderr_text:
            send_fn({
                "method": "stream",
                "params": {"id": cell_id, "name": "stderr", "text": stderr_text},
            })
