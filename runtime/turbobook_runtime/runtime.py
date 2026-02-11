from typing import Callable

from turbobook_runtime.executor import CellExecutor


class TurbobookRuntime:
    """Persistent Python runtime with shared globals across cells."""

    def __init__(self) -> None:
        self.globals: dict = {"__name__": "__main__", "__builtins__": __builtins__}
        self.executor = CellExecutor(self.globals)
        self.exec_count = 0

    def execute(self, cell_id: str, code: str, send_fn: Callable[[dict], None]) -> None:
        """Execute a code cell."""
        self.exec_count += 1
        self.executor.execute(code, cell_id, send_fn)
