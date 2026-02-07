"""
Tests for turbobook_runtime executor.
"""

import io
import json
import pytest

from turbobook_runtime.executor import execute_cell, _execute_ast


def parse_messages(output: bytes) -> list[dict]:
    """Parse length-prefixed JSON messages from output."""
    msgs = []
    while output:
        if not output.startswith(b"Content-Length:"):
            break
        header_end = output.index(b"\r\n\r\n")
        header = output[:header_end]
        length = int(header.split(b": ")[1])
        body_start = header_end + 4
        body = output[body_start:body_start + length]
        msgs.append(json.loads(body))
        output = output[body_start + length:]
    return msgs


class TestExecuteAst:
    def test_empty_code(self):
        globals_dict = {}
        result = _execute_ast("", globals_dict)
        assert result is None

    def test_single_expression(self):
        globals_dict = {}
        result = _execute_ast("1 + 1", globals_dict)
        assert result == 2

    def test_single_statement(self):
        globals_dict = {}
        result = _execute_ast("x = 42", globals_dict)
        assert result is None
        assert globals_dict["x"] == 42

    def test_statement_then_expression(self):
        globals_dict = {}
        result = _execute_ast("x = 10\nx * 2", globals_dict)
        assert result == 20
        assert globals_dict["x"] == 10

    def test_multiple_statements(self):
        globals_dict = {}
        result = _execute_ast("x = 1\ny = 2\nz = x + y", globals_dict)
        assert result is None
        assert globals_dict["z"] == 3

    def test_function_definition(self):
        globals_dict = {}
        result = _execute_ast("def add(a, b):\n    return a + b", globals_dict)
        assert result is None
        assert globals_dict["add"](1, 2) == 3

    def test_preserves_globals(self):
        globals_dict = {"existing": 100}
        _execute_ast("new_var = existing + 1", globals_dict)
        assert globals_dict["new_var"] == 101
        assert globals_dict["existing"] == 100

    def test_none_expression_returns_none(self):
        globals_dict = {}
        result = _execute_ast("None", globals_dict)
        assert result is None

    def test_print_returns_none(self):
        globals_dict = {}
        result = _execute_ast("print('hello')", globals_dict)
        assert result is None


class TestExecuteCell:
    def _run(self, code: str, globals_dict: dict, req_id: str = "test-req") -> list[dict]:
        """Execute cell and return collected IPC messages."""
        ipc_stdout = io.BytesIO()
        execute_cell(code, globals_dict, req_id, ipc_stdout)
        return parse_messages(ipc_stdout.getvalue())

    def test_captures_stdout(self):
        globals_dict = {}
        messages = self._run("print('hello world')", globals_dict)

        stream_msgs = [m for m in messages if m["type"] == "stream"]
        assert len(stream_msgs) == 1
        assert stream_msgs[0]["name"] == "stdout"
        assert stream_msgs[0]["text"] == "hello world\n"

    def test_captures_stderr(self):
        globals_dict = {}
        messages = self._run("import sys; sys.stderr.write('warning\\n')", globals_dict)

        stream_msgs = [m for m in messages if m["type"] == "stream" and m["name"] == "stderr"]
        assert len(stream_msgs) == 1
        assert stream_msgs[0]["text"] == "warning\n"

    def test_emits_execute_result(self):
        globals_dict = {}
        messages = self._run("42", globals_dict)

        result_msgs = [m for m in messages if m["type"] == "execute_result"]
        assert len(result_msgs) == 1
        assert result_msgs[0]["data"]["text/plain"] == "42"

    def test_emits_error_on_exception(self):
        globals_dict = {}
        messages = self._run("1 / 0", globals_dict)

        error_msgs = [m for m in messages if m["type"] == "error"]
        assert len(error_msgs) == 1
        assert error_msgs[0]["ename"] == "ZeroDivisionError"
        assert "division" in error_msgs[0]["evalue"].lower()
        assert len(error_msgs[0]["traceback"]) > 0

    def test_emits_error_on_name_error(self):
        globals_dict = {}
        messages = self._run("undefined_variable", globals_dict)

        error_msgs = [m for m in messages if m["type"] == "error"]
        assert len(error_msgs) == 1
        assert error_msgs[0]["ename"] == "NameError"

    def test_emits_error_on_syntax_error(self):
        globals_dict = {}
        messages = self._run("def broken(", globals_dict)

        error_msgs = [m for m in messages if m["type"] == "error"]
        assert len(error_msgs) == 1
        assert error_msgs[0]["ename"] == "SyntaxError"

    def test_no_result_for_assignment(self):
        globals_dict = {}
        messages = self._run("x = 100", globals_dict)

        result_msgs = [m for m in messages if m["type"] == "execute_result"]
        assert len(result_msgs) == 0
        assert globals_dict["x"] == 100

    def test_stdout_and_result(self):
        globals_dict = {}
        messages = self._run("print('output')\n'result'", globals_dict)

        stream_msgs = [m for m in messages if m["type"] == "stream"]
        result_msgs = [m for m in messages if m["type"] == "execute_result"]

        assert len(stream_msgs) == 1
        assert stream_msgs[0]["text"] == "output\n"
        assert len(result_msgs) == 1
        assert result_msgs[0]["data"]["text/plain"] == "'result'"

    def test_req_id_in_messages(self):
        globals_dict = {}
        messages = self._run("42", globals_dict, req_id="my-request-id")

        for msg in messages:
            if msg["type"] != "protocol_error":
                assert msg["id"] == "my-request-id"

    def test_multiline_code(self):
        globals_dict = {}
        code = """
def factorial(n):
    if n <= 1:
        return 1
    return n * factorial(n - 1)

factorial(5)
"""
        messages = self._run(code.strip(), globals_dict)

        result_msgs = [m for m in messages if m["type"] == "execute_result"]
        assert len(result_msgs) == 1
        assert result_msgs[0]["data"]["text/plain"] == "120"

    def test_globals_persist_between_calls(self):
        globals_dict = {}

        # First cell
        self._run("x = 10", globals_dict)
        assert globals_dict["x"] == 10

        # Second cell uses x
        messages = self._run("x * 2", globals_dict)

        result_msgs = [m for m in messages if m["type"] == "execute_result"]
        assert result_msgs[0]["data"]["text/plain"] == "20"

    def test_import_works(self):
        globals_dict = {}
        messages = self._run("import math\nmath.pi", globals_dict)

        result_msgs = [m for m in messages if m["type"] == "execute_result"]
        assert "3.14" in result_msgs[0]["data"]["text/plain"]

    def test_list_result(self):
        globals_dict = {}
        messages = self._run("[1, 2, 3]", globals_dict)

        result_msgs = [m for m in messages if m["type"] == "execute_result"]
        assert result_msgs[0]["data"]["text/plain"] == "[1, 2, 3]"

    def test_dict_result(self):
        globals_dict = {}
        messages = self._run("{'a': 1, 'b': 2}", globals_dict)

        result_msgs = [m for m in messages if m["type"] == "execute_result"]
        assert "a" in result_msgs[0]["data"]["text/plain"]


class TestDataFrameFormatting:
    def test_list_of_dicts_formatted(self):
        """List of dicts should be formatted as table."""
        globals_dict = {}
        ipc_stdout = io.BytesIO()
        execute_cell(
            "[{'name': 'Alice', 'age': 30}, {'name': 'Bob', 'age': 25}]",
            globals_dict,
            "test-req",
            ipc_stdout
        )
        messages = parse_messages(ipc_stdout.getvalue())

        result_msgs = [m for m in messages if m["type"] == "execute_result"]
        assert len(result_msgs) == 1
        # Should contain column names
        text = result_msgs[0]["data"]["text/plain"]
        assert "name" in text or "Alice" in text
