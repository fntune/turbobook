"""Assemble the Python sources in the same order as the Rust host."""

from pathlib import Path


RUNTIME = Path(__file__).resolve().parents[1] / "turbobook_runtime"
WORKER_SOURCE = "\n".join(
    (RUNTIME / name).read_text()
    for name in ("deadlines.py", "tables.py", "sql_core.py", "worker.py")
)
