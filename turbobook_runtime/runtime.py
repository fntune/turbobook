"""
TurbobookRuntime: manages Python execution state.
"""

import logging
from typing import Any

from turbobook_runtime.executor import execute_cell

log = logging.getLogger(__name__)


class TurbobookRuntime:
    """
    Manages the Python execution environment.

    Holds the globals dict and handles code execution.
    For Phase 1, runs in the same process (single-threaded).
    Later phases will add worker subprocess for interruption.
    """

    def __init__(self, session_id: str) -> None:
        self.session_id = session_id
        self.globals: dict[str, Any] = {"_tb": self}
        self._pending_input: dict[str, str] = {}

    def execute(self, req_id: str, code: str) -> None:
        """Execute a cell of Python code."""
        log.debug("executing cell %s: %s", req_id, code[:50])
        execute_cell(code, self.globals, req_id)

    def handle_input_reply(self, req_id: str, value: str) -> None:
        """Handle input reply from user (for _tb.input())."""
        self._pending_input[req_id] = value

    # === User-facing API (_tb object) ===

    def input(self, prompt: str = "") -> str:
        """
        Request input from the user.

        For Phase 1, this is not implemented (would need async).
        """
        raise NotImplementedError("_tb.input() not yet implemented")
