import json
import socket
import threading

import pytest

from turbobook_runtime.protocol import encode_message, MessageReader, MessageWriter


class TestEncodeMessage:
    def test_produces_content_length_header(self) -> None:
        data = encode_message({"hello": "world"})
        header, body = data.split(b"\r\n\r\n", 1)
        assert header.startswith(b"Content-Length: ")
        length = int(header.split(b": ")[1])
        assert length == len(body)

    def test_body_is_valid_json(self) -> None:
        msg = {"key": "value", "num": 123}
        data = encode_message(msg)
        _, body = data.split(b"\r\n\r\n", 1)
        assert json.loads(body) == msg

    def test_content_length_matches_utf8_bytes(self) -> None:
        msg = {"emoji": "hello"}
        data = encode_message(msg)
        header, body = data.split(b"\r\n\r\n", 1)
        length = int(header.split(b": ")[1])
        assert length == len(body)


def make_pair() -> tuple[socket.socket, socket.socket]:
    """Create a connected socket pair for testing."""
    return socket.socketpair()


class TestRoundTrip:
    def test_single_message(self) -> None:
        s1, s2 = make_pair()
        try:
            writer = MessageWriter(s1)
            reader = MessageReader(s2)
            msg = {"method": "test", "params": {"a": 1}}
            writer.write_message(msg)
            result = reader.read_message()
            assert result == msg
        finally:
            s1.close()
            s2.close()

    def test_multiple_messages(self) -> None:
        s1, s2 = make_pair()
        try:
            writer = MessageWriter(s1)
            reader = MessageReader(s2)
            messages = [
                {"method": "first", "params": {}},
                {"method": "second", "params": {"x": 2}},
                {"method": "third", "params": {"list": [1, 2, 3]}},
            ]
            for msg in messages:
                writer.write_message(msg)
            for expected in messages:
                assert reader.read_message() == expected
        finally:
            s1.close()
            s2.close()

    def test_unicode_content(self) -> None:
        s1, s2 = make_pair()
        try:
            writer = MessageWriter(s1)
            reader = MessageReader(s2)
            msg = {"text": "unicode: \u00e9\u00e0\u00fc \u4e16\u754c \U0001f30d"}
            writer.write_message(msg)
            assert reader.read_message() == msg
        finally:
            s1.close()
            s2.close()

    def test_empty_dict(self) -> None:
        s1, s2 = make_pair()
        try:
            writer = MessageWriter(s1)
            reader = MessageReader(s2)
            writer.write_message({})
            assert reader.read_message() == {}
        finally:
            s1.close()
            s2.close()


class TestReaderEOF:
    def test_returns_none_on_eof(self) -> None:
        s1, s2 = make_pair()
        try:
            reader = MessageReader(s2)
            s1.close()
            s1 = None  # type: ignore[assignment]
            assert reader.read_message() is None
        finally:
            if s1 is not None:
                s1.close()
            s2.close()

    def test_returns_none_on_partial_message(self) -> None:
        s1, s2 = make_pair()
        try:
            reader = MessageReader(s2)
            # Send a header but close before body
            s1.sendall(b"Content-Length: 100\r\n\r\n")
            s1.close()
            s1 = None  # type: ignore[assignment]
            assert reader.read_message() is None
        finally:
            if s1 is not None:
                s1.close()
            s2.close()


class TestLargeMessage:
    def test_large_payload(self) -> None:
        s1, s2 = make_pair()
        try:
            writer = MessageWriter(s1)
            reader = MessageReader(s2)
            msg = {"data": "x" * 100_000}

            # Write in a thread to avoid blocking on full kernel buffer
            def write() -> None:
                writer.write_message(msg)

            t = threading.Thread(target=write)
            t.start()
            result = reader.read_message()
            t.join()
            assert result == msg
        finally:
            s1.close()
            s2.close()


class TestNestedJson:
    def test_nested_objects(self) -> None:
        s1, s2 = make_pair()
        try:
            writer = MessageWriter(s1)
            reader = MessageReader(s2)
            msg = {
                "method": "execute",
                "params": {
                    "id": "cell-1",
                    "code": "print('hello')",
                    "options": {"timeout": 30, "tags": ["a", "b"]},
                },
            }
            writer.write_message(msg)
            assert reader.read_message() == msg
        finally:
            s1.close()
            s2.close()
