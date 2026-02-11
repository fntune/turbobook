import pytest

from turbobook_runtime.executor import CellExecutor


def make_executor() -> tuple[CellExecutor, dict]:
    """Create a fresh executor with empty globals."""
    globals_dict: dict = {"__name__": "__main__", "__builtins__": __builtins__}
    return CellExecutor(globals_dict), globals_dict


def collect(executor: CellExecutor, code: str, cell_id: str = "c1") -> list[dict]:
    """Execute code and return all messages sent."""
    messages: list[dict] = []
    executor.execute(code, cell_id, messages.append)
    return messages


class TestSimpleExpression:
    def test_expression_returns_result(self) -> None:
        executor, _ = make_executor()
        msgs = collect(executor, "1 + 1")
        assert len(msgs) == 1
        assert msgs[0]["method"] == "execute_result"
        assert msgs[0]["params"]["data"]["text/plain"] == "2"

    def test_expression_uses_cell_id(self) -> None:
        executor, _ = make_executor()
        msgs = collect(executor, "42", cell_id="abc")
        assert msgs[0]["params"]["id"] == "abc"


class TestPrint:
    def test_print_sends_stdout_stream(self) -> None:
        executor, _ = make_executor()
        msgs = collect(executor, 'print("hello")')
        assert len(msgs) == 1
        assert msgs[0]["method"] == "stream"
        assert msgs[0]["params"]["name"] == "stdout"
        assert msgs[0]["params"]["text"] == "hello\n"

    def test_stderr_capture(self) -> None:
        executor, _ = make_executor()
        msgs = collect(executor, 'import sys; print("err", file=sys.stderr)')
        assert any(
            m["method"] == "stream" and m["params"]["name"] == "stderr" and "err" in m["params"]["text"]
            for m in msgs
        )


class TestMultiLine:
    def test_multiline_with_last_expression(self) -> None:
        executor, _ = make_executor()
        code = "x = 10\ny = 20\nx + y"
        msgs = collect(executor, code)
        assert len(msgs) == 1
        assert msgs[0]["method"] == "execute_result"
        assert msgs[0]["params"]["data"]["text/plain"] == "30"

    def test_print_and_expression(self) -> None:
        executor, _ = make_executor()
        code = 'print("hi")\n42'
        msgs = collect(executor, code)
        assert len(msgs) == 2
        assert msgs[0]["method"] == "stream"
        assert msgs[0]["params"]["text"] == "hi\n"
        assert msgs[1]["method"] == "execute_result"
        assert msgs[1]["params"]["data"]["text/plain"] == "42"


class TestPersistence:
    def test_variable_persists_across_executions(self) -> None:
        executor, _ = make_executor()
        collect(executor, "x = 99")
        msgs = collect(executor, "x")
        assert msgs[0]["method"] == "execute_result"
        assert msgs[0]["params"]["data"]["text/plain"] == "99"

    def test_import_persists(self) -> None:
        executor, _ = make_executor()
        collect(executor, "import math")
        msgs = collect(executor, "math.pi")
        assert msgs[0]["method"] == "execute_result"
        assert "3.14" in msgs[0]["params"]["data"]["text/plain"]


class TestErrors:
    def test_syntax_error(self) -> None:
        executor, _ = make_executor()
        msgs = collect(executor, "def f(")
        assert len(msgs) == 1
        assert msgs[0]["method"] == "error"
        assert msgs[0]["params"]["ename"] == "SyntaxError"

    def test_name_error(self) -> None:
        executor, _ = make_executor()
        msgs = collect(executor, "undefined_var")
        assert len(msgs) == 1
        assert msgs[0]["method"] == "error"
        assert msgs[0]["params"]["ename"] == "NameError"

    def test_zero_division_error(self) -> None:
        executor, _ = make_executor()
        msgs = collect(executor, "1 / 0")
        assert len(msgs) == 1
        assert msgs[0]["method"] == "error"
        assert msgs[0]["params"]["ename"] == "ZeroDivisionError"
        assert len(msgs[0]["params"]["traceback"]) > 0

    def test_runtime_error_in_statements(self) -> None:
        executor, _ = make_executor()
        msgs = collect(executor, 'raise ValueError("boom")')
        assert msgs[0]["method"] == "error"
        assert msgs[0]["params"]["ename"] == "ValueError"
        assert msgs[0]["params"]["evalue"] == "boom"


class TestNoResult:
    def test_assignment_only_no_result(self) -> None:
        executor, _ = make_executor()
        msgs = collect(executor, "x = 5")
        assert len(msgs) == 0

    def test_none_expression_no_result(self) -> None:
        executor, _ = make_executor()
        msgs = collect(executor, "None")
        assert len(msgs) == 0
