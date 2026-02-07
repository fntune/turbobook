"""
Length-prefixed JSON protocol for IPC with Node/TypeScript.
"""

import json
import sys


def read_message(stdin=None) -> dict | None:
    """
    Read a length-prefixed JSON message from stdin.

    Format: Content-Length: N\r\n\r\n{json}
    Returns None on EOF.
    """
    if stdin is None:
        stdin = sys.stdin.buffer

    # Read header line
    header = stdin.readline()
    if not header:
        return None

    header = header.strip()
    if not header.startswith(b"Content-Length:"):
        preview = header[:50].decode("utf-8", errors="replace")
        raise ProtocolError(f"expected Content-Length header, got: {preview}")

    # Parse length
    try:
        length = int(header.split(b":", 1)[1].strip())
    except (ValueError, IndexError) as e:
        preview = header[:200].decode("utf-8", errors="replace")
        raise ProtocolError(f"invalid Content-Length: {preview}") from e

    # Read blank line
    blank = stdin.readline()
    if blank.strip():
        preview = blank[:50].decode("utf-8", errors="replace")
        raise ProtocolError(f"expected blank line after header, got: {preview}")

    # Read JSON body
    data = stdin.read(length)
    if len(data) < length:
        raise ProtocolError(f"incomplete message: expected {length} bytes, got {len(data)}")

    try:
        return json.loads(data)
    except json.JSONDecodeError as e:
        raise ProtocolError(f"invalid JSON: {e}") from e


def send_message(msg: dict, stdout=None) -> None:
    """
    Send a length-prefixed JSON message to stdout.

    Format: Content-Length: N\r\n\r\n{json}
    """
    if stdout is None:
        stdout = sys.stdout.buffer

    data = json.dumps(msg, ensure_ascii=True).encode("utf-8")
    stdout.write(f"Content-Length: {len(data)}\r\n\r\n".encode("ascii"))
    stdout.write(data)
    stdout.flush()


def send_ready(pid: int, session_id: str, version: str = "1.0", stdout=None) -> None:
    """Send the ready handshake message."""
    send_message({
        "type": "ready",
        "version": version,
        "pid": pid,
        "session_id": session_id,
    }, stdout)


def send_status(req_id: str, state: str, stdout=None) -> None:
    """Send execution status (busy/idle)."""
    send_message({
        "id": req_id,
        "type": "status",
        "state": state,
    }, stdout)


def send_stream(req_id: str, name: str, text: str, stdout=None) -> None:
    """Send stdout/stderr output."""
    send_message({
        "id": req_id,
        "type": "stream",
        "name": name,
        "text": text,
    }, stdout)


def send_execute_result(req_id: str, data: dict[str, str], stdout=None) -> None:
    """Send execution result (last expression value)."""
    send_message({
        "id": req_id,
        "type": "execute_result",
        "data": data,
    }, stdout)


def send_error(req_id: str, ename: str, evalue: str, traceback: list[str], stdout=None) -> None:
    """Send error with traceback."""
    send_message({
        "id": req_id,
        "type": "error",
        "ename": ename,
        "evalue": evalue,
        "traceback": traceback,
    }, stdout)


def send_protocol_error(message: str, stdout=None) -> None:
    """Send protocol-level error."""
    send_message({
        "type": "protocol_error",
        "message": message,
    }, stdout)


def send_context_snapshot(req_id: str, variables: list[dict], stdout=None) -> None:
    """Send variable introspection after execution."""
    send_message({
        "id": req_id,
        "type": "context_snapshot",
        "variables": variables,
    }, stdout)


class ProtocolError(Exception):
    """Raised when the IPC protocol is violated."""
    pass
