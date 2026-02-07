"""
Tests for turbobook_runtime IPC protocol.
"""

import io
import json
import pytest

from turbobook_runtime.protocol import (
    read_message,
    send_message,
    send_ready,
    send_status,
    send_stream,
    send_execute_result,
    send_error,
    send_protocol_error,
    ProtocolError,
)


def make_message(msg: dict) -> bytes:
    """Create a length-prefixed message."""
    data = json.dumps(msg).encode("utf-8")
    return f"Content-Length: {len(data)}\r\n\r\n".encode("ascii") + data


class TestReadMessage:
    def test_reads_valid_message(self):
        msg = {"type": "execute", "id": "abc", "code": "print(1)"}
        stdin = io.BytesIO(make_message(msg))

        result = read_message(stdin)

        assert result == msg

    def test_returns_none_on_eof(self):
        stdin = io.BytesIO(b"")

        result = read_message(stdin)

        assert result is None

    def test_raises_on_missing_header(self):
        stdin = io.BytesIO(b"invalid header\r\n\r\n{}")

        with pytest.raises(ProtocolError, match="expected Content-Length"):
            read_message(stdin)

    def test_raises_on_invalid_length(self):
        stdin = io.BytesIO(b"Content-Length: abc\r\n\r\n{}")

        with pytest.raises(ProtocolError, match="invalid Content-Length"):
            read_message(stdin)

    def test_raises_on_incomplete_message(self):
        stdin = io.BytesIO(b"Content-Length: 100\r\n\r\n{}")

        with pytest.raises(ProtocolError, match="incomplete message"):
            read_message(stdin)

    def test_raises_on_invalid_json(self):
        bad_json = b"not valid json"
        header = f"Content-Length: {len(bad_json)}\r\n\r\n".encode("ascii")
        stdin = io.BytesIO(header + bad_json)

        with pytest.raises(ProtocolError, match="invalid JSON"):
            read_message(stdin)

    def test_raises_on_missing_blank_line(self):
        stdin = io.BytesIO(b"Content-Length: 2\r\nno blank line{}")

        with pytest.raises(ProtocolError, match="expected blank line"):
            read_message(stdin)

    def test_handles_unicode(self):
        msg = {"text": "Hello 🌍 世界"}
        stdin = io.BytesIO(make_message(msg))

        result = read_message(stdin)

        assert result == msg

    def test_reads_multiple_messages(self):
        msg1 = {"id": "1"}
        msg2 = {"id": "2"}
        stdin = io.BytesIO(make_message(msg1) + make_message(msg2))

        result1 = read_message(stdin)
        result2 = read_message(stdin)

        assert result1 == msg1
        assert result2 == msg2


class TestSendMessage:
    def test_sends_length_prefixed_json(self):
        stdout = io.BytesIO()
        msg = {"type": "status", "state": "busy"}

        send_message(msg, stdout)

        output = stdout.getvalue()
        assert output.startswith(b"Content-Length: ")
        assert b"\r\n\r\n" in output

        # Extract and parse JSON
        header_end = output.index(b"\r\n\r\n") + 4
        json_data = output[header_end:]
        parsed = json.loads(json_data)
        assert parsed == msg

    def test_length_matches_body(self):
        stdout = io.BytesIO()
        msg = {"data": "test"}

        send_message(msg, stdout)

        output = stdout.getvalue()
        lines = output.split(b"\r\n")
        length = int(lines[0].split(b": ")[1])
        body = output.split(b"\r\n\r\n")[1]
        assert len(body) == length

    def test_handles_unicode(self):
        stdout = io.BytesIO()
        msg = {"text": "Привет 🎉 日本語"}

        send_message(msg, stdout)

        output = stdout.getvalue()
        header_end = output.index(b"\r\n\r\n") + 4
        json_data = output[header_end:]
        parsed = json.loads(json_data)
        assert parsed["text"] == "Привет 🎉 日本語"


class TestSendHelpers:
    def test_send_ready(self):
        stdout = io.BytesIO()

        send_ready(pid=12345, session_id="sess-abc", stdout=stdout)

        output = stdout.getvalue()
        msg = self._parse_message(output)
        assert msg["type"] == "ready"
        assert msg["version"] == "1.0"
        assert msg["pid"] == 12345
        assert msg["session_id"] == "sess-abc"

    def test_send_status_busy(self):
        stdout = io.BytesIO()

        send_status("req-1", "busy", stdout=stdout)

        msg = self._parse_message(stdout.getvalue())
        assert msg["type"] == "status"
        assert msg["id"] == "req-1"
        assert msg["state"] == "busy"

    def test_send_status_idle(self):
        stdout = io.BytesIO()

        send_status("req-1", "idle", stdout=stdout)

        msg = self._parse_message(stdout.getvalue())
        assert msg["state"] == "idle"

    def test_send_stream_stdout(self):
        stdout = io.BytesIO()

        send_stream("req-1", "stdout", "hello world\n", stdout=stdout)

        msg = self._parse_message(stdout.getvalue())
        assert msg["type"] == "stream"
        assert msg["id"] == "req-1"
        assert msg["name"] == "stdout"
        assert msg["text"] == "hello world\n"

    def test_send_stream_stderr(self):
        stdout = io.BytesIO()

        send_stream("req-1", "stderr", "warning!\n", stdout=stdout)

        msg = self._parse_message(stdout.getvalue())
        assert msg["name"] == "stderr"

    def test_send_execute_result(self):
        stdout = io.BytesIO()

        send_execute_result("req-1", {"text/plain": "42"}, stdout=stdout)

        msg = self._parse_message(stdout.getvalue())
        assert msg["type"] == "execute_result"
        assert msg["id"] == "req-1"
        assert msg["data"] == {"text/plain": "42"}

    def test_send_error(self):
        stdout = io.BytesIO()
        traceback = ["File <cell>", "  x = 1/0", "ZeroDivisionError"]

        send_error("req-1", "ZeroDivisionError", "division by zero", traceback, stdout=stdout)

        msg = self._parse_message(stdout.getvalue())
        assert msg["type"] == "error"
        assert msg["id"] == "req-1"
        assert msg["ename"] == "ZeroDivisionError"
        assert msg["evalue"] == "division by zero"
        assert msg["traceback"] == traceback

    def test_send_protocol_error(self):
        stdout = io.BytesIO()

        send_protocol_error("unknown message type: foo", stdout=stdout)

        msg = self._parse_message(stdout.getvalue())
        assert msg["type"] == "protocol_error"
        assert msg["message"] == "unknown message type: foo"

    def _parse_message(self, output: bytes) -> dict:
        header_end = output.index(b"\r\n\r\n") + 4
        return json.loads(output[header_end:])


class TestRoundtrip:
    def test_send_then_read(self):
        """Verify messages can be sent and read back."""
        msg = {"type": "execute", "id": "test-123", "code": "x = 1\nx"}

        # Send to buffer
        buffer = io.BytesIO()
        send_message(msg, buffer)

        # Read back
        buffer.seek(0)
        result = read_message(buffer)

        assert result == msg

    def test_multiple_roundtrip(self):
        """Verify multiple messages in sequence."""
        messages = [
            {"type": "status", "id": "1", "state": "busy"},
            {"type": "stream", "id": "1", "name": "stdout", "text": "hello\n"},
            {"type": "execute_result", "id": "1", "data": {"text/plain": "42"}},
            {"type": "status", "id": "1", "state": "idle"},
        ]

        buffer = io.BytesIO()
        for msg in messages:
            send_message(msg, buffer)

        buffer.seek(0)
        results = []
        while True:
            result = read_message(buffer)
            if result is None:
                break
            results.append(result)

        assert results == messages
