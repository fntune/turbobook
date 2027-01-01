import io
import json
import os
import stat
import sys
import tempfile
import textwrap
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_cell  # noqa: E402


class RefusalTests(unittest.TestCase):
    def test_maps_known_and_unknown_refusals(self) -> None:
        cases = [
            ({"code": "not_found"}, "cell_revision", "No cell matches the selection."),
            ({"code": "not_found"}, "run_state", "The selected cell was deleted."),
            ({"code": "conflict", "cause": "cell_changed"}, "run_state", "The selected cell changed."),
            (
                {"code": "conflict", "message": "cell revision is 4, expected 3"},
                "run_state",
                "The selected cell changed.",
            ),
            (
                {"code": "cli_error", "message": "no live session for /tmp/a.tb"},
                "cell_revision",
                "The Python session is unavailable.",
            ),
            (
                {"code": "cli_error", "message": "session abc is unavailable"},
                "run_state",
                "The Python session is unavailable.",
            ),
            (
                {"code": "cli_error", "message": "session ended before sending a reply"},
                "run_state",
                "The Python session is unavailable.",
            ),
            ({"code": "invalid_arguments"}, "cell_revision", "could not read the cell selection"),
            ({"code": "internal", "message": "boom"}, "run_state", "could not complete the request"),
        ]
        for detail, command, expected in cases:
            with self.subTest(detail=detail, command=command):
                self.assertIn(expected, run_cell._refusal(detail, command))


class SelectionTests(unittest.TestCase):
    def test_accepts_valid_selection(self) -> None:
        data = {"session": "sess-1", "id": "cell-a", "revision": 3}
        self.assertEqual(run_cell._selection(data, "cell-a"), ("sess-1", "cell-a", 3))
        self.assertEqual(run_cell._selection(data, None), ("sess-1", "cell-a", 3))

    def test_rejects_malformed_or_mismatched_selection(self) -> None:
        invalid_cases = [
            ({"session": "", "id": "c1", "revision": 1}, None),
            ({"session": "s1", "id": "", "revision": 1}, None),
            ({"session": "s1", "id": "c1", "revision": 1}, "c2"),
            ({"session": "s1", "id": "c1", "revision": True}, None),
            ({"session": "s1", "id": "c1", "revision": 0}, None),
            ({"session": "s1", "id": "c1", "revision": "1"}, None),
        ]
        for data, requested in invalid_cases:
            with self.subTest(data=data, requested=requested):
                with self.assertRaises(run_cell.TaskError):
                    run_cell._selection(data, requested)


class PreviewOutputsTests(unittest.TestCase):
    def test_parses_complete_and_reference_items(self) -> None:
        count, outputs, limited = run_cell._preview_outputs({
            "count": 2,
            "outputs": [
                {"kind": "complete", "output": {"type": "stdout", "text": "hi\n"}},
                {"kind": "complete", "output": {"type": "execute_result", "text": "42"}},
            ],
        })
        self.assertEqual(count, 2)
        self.assertFalse(limited)
        self.assertEqual(outputs[1]["text"], "42")

        count, outputs, limited = run_cell._preview_outputs({
            "count": 4,
            "outputs": [
                {"kind": "reference", "text": "big table"},
                {"kind": "reference", "text": ""},
            ],
        })
        self.assertEqual(count, 4)
        self.assertTrue(limited)
        self.assertEqual(outputs[0]["text"], "big table\nOpen Turbobook to view the full output.")
        self.assertEqual(outputs[1]["text"], "Open Turbobook to view the full output.")

    def test_rejects_malformed_preview_payload(self) -> None:
        bad_payloads = [
            {"count": True, "outputs": []},
            {"count": 0, "outputs": [{"kind": "complete", "output": {}}]},
            {"count": 1, "outputs": "not-a-list"},
            {"count": 1, "outputs": ["bad-item"]},
            {"count": 1, "outputs": [{"kind": "unknown", "text": "x"}]},
        ]
        for payload in bad_payloads:
            with self.subTest(payload=payload):
                with self.assertRaises(run_cell.TaskError):
                    run_cell._preview_outputs(payload)


class MainCliIntegrationTests(unittest.TestCase):
    def _make_stub(self, directory: Path, script_body: str) -> Path:
        stub = directory / "fake-turbobook"
        stub.write_text("#!/usr/bin/env python3\n" + textwrap.dedent(script_body), encoding="utf-8")
        stub.chmod(stat.S_IRWXU)
        return stub

    def _run_main(self, argv: list[str], env: dict[str, str] | None = None) -> tuple[int, str, str]:
        out, err = io.StringIO(), io.StringIO()
        clean_env = {k: v for k, v in os.environ.items() if not k.startswith("TURBOBOOK_TASK_")}
        if env:
            clean_env.update(env)
        with (
            mock.patch.object(sys, "argv", ["run_cell.py", *argv]),
            mock.patch.dict(os.environ, clean_env, clear=True),
            redirect_stdout(out),
            redirect_stderr(err),
        ):
            status = run_cell.main()
        return status, out.getvalue(), err.getvalue()

    def test_text_and_json_modes_and_exit_code_propagation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            log_file = root / "calls.jsonl"
            notebook = root / "demo.tb"
            notebook.write_text("{}", encoding="utf-8")
            stub = self._make_stub(
                root,
                f"""
                import json, os, sys
                from pathlib import Path
                args = sys.argv[1:]
                with Path({str(log_file)!r}).open("a", encoding="utf-8") as f:
                    f.write(json.dumps(args) + "\\n")
                if "locate" in args:
                    print(json.dumps({{"version": 1, "type": "cell_revision", "data": {{"session": "sess-9", "id": "cell-1", "revision": 5}}}}))
                    sys.exit(0)
                if "cell" in args and "run" in args:
                    mode = os.environ.get("FAKE_MODE", "ok")
                    if mode == "refusal":
                        print(json.dumps({{"version": 1, "type": "error", "data": {{"code": "conflict", "cause": "cell_changed", "message": "stale"}}}}))
                        sys.exit(5)
                    outcome = "failed" if mode == "failed" else "succeeded"
                    pause = {{"id": "p1", "reason": "run_failed"}} if mode == "failed" else None
                    print(json.dumps({{"version": 1, "type": "run_state", "data": {{
                        "run": {{"id": "run-7", "cell": "cell-1", "revision": 5, "outcome": outcome, "outputs": {{"count": 3}}}},
                        "pause": pause,
                    }}}}))
                    sys.exit(3 if mode == "failed" else 0)
                if "preview" in args:
                    print(json.dumps({{"version": 1, "type": "run_preview", "data": {{
                        "count": 3,
                        "outputs": [
                            {{"kind": "complete", "output": {{"type": "stream", "name": "stdout", "text": "hello "}}}},
                            {{"kind": "complete", "output": {{"type": "stream", "name": "stdout", "text": "world\\n"}}}},
                        ],
                    }}}}))
                    sys.exit(0)
                sys.exit(9)
                """,
            )

            # 1. Text mode succeeds (status 0) and renders grouped stdout, truncation notice, and status.
            status, stdout, stderr = self._run_main(
                ["--binary", str(stub), "--notebook", str(notebook), "--cell-number", "1"]
            )
            self.assertEqual(status, 0)
            self.assertEqual(stderr, "")
            self.assertIn("Standard output\nhello world\n", stdout)
            self.assertIn("Showing 2 of 3 outputs.", stdout)
            self.assertIn("Turbobook: Run completed.", stdout)
            calls = [json.loads(line) for line in log_file.read_text(encoding="utf-8").splitlines()]
            self.assertEqual(calls[0][:2], ["--actor", "zed"])
            self.assertIn("--revision", calls[1])
            self.assertIn("--metadata", calls[1])
            self.assertEqual(calls[2][-3:], ["run", "preview", "run-7"])

            # 2. --json mode propagates non-zero exit code (3) and merges preview fields.
            status, stdout, stderr = self._run_main(
                ["--binary", str(stub), "--notebook", str(notebook), "--cell-number", "1", "--json"],
                env={"FAKE_MODE": "failed"},
            )
            self.assertEqual(status, 3)
            self.assertEqual(stderr, "")
            payload = json.loads(stdout)
            self.assertEqual(payload["type"], "run")
            self.assertEqual(payload["data"]["run"]["output_count"], 3)
            self.assertTrue(payload["data"]["run"]["preview_limited"])
            self.assertEqual(len(payload["data"]["run"]["outputs"]), 2)

            # 3. Server refusal preserves exit code (5) in both text and --json modes.
            status, stdout, stderr = self._run_main(
                ["--binary", str(stub), "--notebook", str(notebook), "--cell-number", "1"],
                env={"FAKE_MODE": "refusal"},
            )
            self.assertEqual(status, 5)
            self.assertEqual(stdout, "")
            self.assertIn("The selected cell changed.", stderr)

            status, stdout, stderr = self._run_main(
                ["--binary", str(stub), "--notebook", str(notebook), "--cell-number", "1", "--json"],
                env={"FAKE_MODE": "refusal"},
            )
            self.assertEqual(status, 5)
            self.assertEqual(stderr, "")
            self.assertEqual(json.loads(stdout)["data"]["cause"], "cell_changed")

    def test_argument_validation_errors(self) -> None:
        status, stdout, _ = self._run_main(["--notebook", "/tmp/bad.py", "--cell", "c1", "--json"])
        self.assertEqual(status, 2)
        self.assertEqual(json.loads(stdout)["data"]["code"], "task_error")

        status, _, stderr = self._run_main(["--notebook", "/tmp/ok.ipynb", "--cell-number", "0"])
        self.assertEqual(status, 2)
        self.assertIn("cell number of 1 or greater", stderr)

        status, _, stderr = self._run_main(
            ["--notebook", "/tmp/ok.tb"],
            env={"TURBOBOOK_TASK_CELL": "c1", "TURBOBOOK_TASK_CELL_NUMBER": "1"},
        )
        self.assertEqual(status, 2)
        self.assertIn("one cell ID or one cell number", stderr)


if __name__ == "__main__":
    unittest.main()
