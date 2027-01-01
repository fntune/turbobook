"""Shared host-anchored monotonic inspection deadline helpers."""

import math
import time
from typing import Any

INSPECTION_TIMEOUTS = {"inspect_vars": 8.0, "complete": 8.0, "introspect_schema": 10.0}
INSPECTION_TIMEOUT_ERROR = "Kernel inspection timed out."


def _now() -> float:
    return time.monotonic()


def _finite_float(value: Any) -> float | None:
    """Return finite float or None (rejects bool, NaN, +/-inf, and OverflowError ints)."""
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        try:
            numeric = float(value)
        except OverflowError:
            return None
        if math.isfinite(numeric):
            return numeric
    return None


def _inspection_deadline(message: dict[str, Any], default_s: float, anchor_t0: float | None = None) -> float:
    """Clamp deadline by timeout_ms and host-anchored deadline_offset_ms (negative finite clamps to now)."""
    now = _now()
    timeout_ms = _finite_float(message.get("timeout_ms"))
    deadline = now + (min(default_s, max(0.0, timeout_ms / 1000.0)) if timeout_ms is not None else default_s)
    offset_ms = _finite_float(message.get("deadline_offset_ms"))
    if anchor_t0 is not None and offset_ms is not None:
        deadline = min(deadline, now if offset_ms <= 0 else anchor_t0 + offset_ms / 1000.0)
    return deadline


def _expired_inspection_event(command: str, request_id: str) -> dict[str, Any]:
    if command == "inspect_vars":
        return {"event": "variables", "request_id": request_id, "variables": []}
    if command == "complete":
        return {"event": "completions", "request_id": request_id, "items": []}
    return {"event": "schema", "request_id": request_id, "tables": [], "error": INSPECTION_TIMEOUT_ERROR}


_INSP_TTL, _INSP_TO = INSPECTION_TIMEOUTS, INSPECTION_TIMEOUT_ERROR
_fin = _finite_num = _finite_float
_insp_dl, _insp_exp = _inspection_deadline, _expired_inspection_event
