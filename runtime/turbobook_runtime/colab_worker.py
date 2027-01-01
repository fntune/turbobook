"""Combined Google Colab & Drive worker facade for Turbobook.

Production Rust launches embed only the slice each mode needs:
- ``src/colab.rs`` embeds ``colab_http.py`` + ``colab_api.py`` (``--api`` mode)
- ``src/worker.rs`` embeds ``deadlines.py`` + ``colab_http.py`` + ``colab_bridge.py``
  plus ``sql_core.py`` and ``tables.py`` (kernel bridge mode)

This facade executes those exact modules into a single shared namespace so
``python -m turbobook_runtime.colab_worker``, direct CLI runs, and tests that
import or monkeypatch ``colab_worker`` behave identically to Rust's embedded scripts.
"""

from pathlib import Path
import sys

_RUNTIME_DIR = Path(__file__).resolve().parent
_TB_FACADE_LOAD = True
for _part in ("deadlines.py", "colab_http.py", "colab_api.py", "colab_bridge.py"):
    _part_path = _RUNTIME_DIR / _part
    exec(compile(_part_path.read_text(encoding="utf-8"), str(_part_path), "exec"), globals())
del _TB_FACADE_LOAD, _part, _part_path


def main() -> None:
    if len(sys.argv) >= 2 and sys.argv[1] == "--api":
        raise SystemExit(run_api_mode())  # type: ignore[name-defined]
    if len(sys.argv) < 2:
        raise SystemExit("Usage: colab_worker.py [--api | <socket_fd>]")
    run_bridge_main()  # type: ignore[name-defined]


if __name__ == "__main__":
    main()
