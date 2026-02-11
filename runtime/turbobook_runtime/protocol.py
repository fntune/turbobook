import json
import socket


def encode_message(msg: dict) -> bytes:
    """Encode a message with Content-Length header (vscode-jsonrpc wire format)."""
    body = json.dumps(msg).encode("utf-8")
    header = f"Content-Length: {len(body)}\r\n\r\n".encode("ascii")
    return header + body


class MessageReader:
    """Reads Content-Length framed JSON messages from a socket."""

    def __init__(self, sock: socket.socket) -> None:
        self._sock = sock
        self._buf = b""

    def _read_bytes(self, n: int) -> bytes | None:
        """Read exactly n bytes from the socket, buffering as needed."""
        while len(self._buf) < n:
            chunk = self._sock.recv(4096)
            if not chunk:
                return None
            self._buf += chunk
        result = self._buf[:n]
        self._buf = self._buf[n:]
        return result

    def _read_until(self, delimiter: bytes) -> bytes | None:
        """Read until delimiter is found in the buffer."""
        while delimiter not in self._buf:
            chunk = self._sock.recv(4096)
            if not chunk:
                return None
            self._buf += chunk
        idx = self._buf.index(delimiter)
        result = self._buf[:idx]
        self._buf = self._buf[idx + len(delimiter):]
        return result

    def read_message(self) -> dict | None:
        """Read one Content-Length framed message. Returns None on EOF/error."""
        header_line = self._read_until(b"\r\n\r\n")
        if header_line is None:
            return None

        prefix = b"Content-Length: "
        if not header_line.startswith(prefix):
            return None

        try:
            length = int(header_line[len(prefix):])
        except ValueError:
            return None

        body = self._read_bytes(length)
        if body is None:
            return None

        try:
            return json.loads(body.decode("utf-8"))
        except (json.JSONDecodeError, UnicodeDecodeError):
            return None


class MessageWriter:
    """Writes Content-Length framed JSON messages to a socket."""

    def __init__(self, sock: socket.socket) -> None:
        self._sock = sock

    def write_message(self, msg: dict) -> None:
        """Encode and send a message."""
        data = encode_message(msg)
        self._sock.sendall(data)
