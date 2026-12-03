"""Drive the installed terminal binary and its real Python worker through tmux."""

import json
import os
from pathlib import Path
import shlex
import subprocess
import tempfile
import time
from typing import Any
import unittest
from uuid import uuid4


class TerminalTest(unittest.TestCase):
    def setUp(self) -> None:
        binary = os.environ.get("TURBOBOOK_TEST_BINARY", "target/debug/turbobook")
        self.binary = Path(binary).resolve(strict=True)
        self.directory = tempfile.TemporaryDirectory(prefix="tb", dir="/tmp")
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.notebook = self.root / "terminal test.tb"
        self.environment = {
            **os.environ,
            "TURBOBOOK_RUNTIME_DIR": str(self.root / "run"),
            "TURBOBOOK_STATE_DIR": str(self.root / "state"),
        }
        self.server = f"tb-{uuid4().hex[:10]}"
        self.addCleanup(self.cleanup)
        self.command = (
            f"cd {shlex.quote(str(self.root))} && before=$(stty -g) && "
            f"{shlex.join([str(self.binary), str(self.notebook)])}; rc=$?; "
            "if [ \"$before\" = \"$(stty -g)\" ]; then printf '\\nTERM_RESTORED:%s\\n' \"$rc\"; fi; "
            "while IFS= read -r _; do :; done"
        )
        self.tmux("new-session", "-d", "-x", "84", "-y", "16", "-s", "notebook", self.command)

    def cleanup(self) -> None:
        self.tmux("kill-server", check=False)
        self.cli("session", "stop", "--force", check=False)

    def tmux(self, *arguments: str, check: bool = True) -> str:
        result = subprocess.run(
            ["tmux", "-L", self.server, "-f", "/dev/null", *arguments],
            check=check,
            capture_output=True,
            text=True,
            timeout=8,
            env=self.environment,
        )
        return result.stdout

    def cli(self, *arguments: str, check: bool = True, source: str | None = None) -> dict[str, Any]:
        result = subprocess.run(
            [str(self.binary), *arguments, "--notebook", str(self.notebook)],
            input=source,
            check=check,
            capture_output=True,
            timeout=8,
            env=self.environment,
            text=True,
        )
        return json.loads(result.stdout)

    def keys(self, *keys: str) -> None:
        self.tmux("send-keys", "-t", "notebook", *keys)

    def paste(self, text: str) -> None:
        self.tmux("set-buffer", "--", text)
        self.tmux("paste-buffer", "-p", "-t", "notebook")

    def assert_visible(self, text: str, *, history: bool = False) -> str:
        deadline = time.monotonic() + 8
        switches = ("-S", "-") if history else ()
        while True:
            pane = self.tmux("capture-pane", "-p", "-t", "notebook", *switches)
            if text in pane:
                return pane
            if time.monotonic() > deadline:
                self.fail(f"Terminal did not show {text!r}. Pane:\n{pane}")
            time.sleep(0.05)

    def test_search_and_command_restore_keyboard_focus(self) -> None:
        self.assert_visible("Insert")
        self.paste("print('search must not run')")
        self.keys("Escape", "/", "s")
        self.assert_visible("/s")
        self.keys("C-j")
        self.assert_visible("Normal")
        self.assertEqual(self.cli("run", "list")["data"], [])
        self.keys("/", "s")
        self.assert_visible("/s")
        self.keys("C-c")
        self.assert_visible("Normal")
        self.keys("C-d")
        self.assert_visible("Cell 1 of 1")
        self.keys(":", "Escape")
        self.assert_visible("Cell 1 of 1")
        self.keys(":", "h", "e", "l", "p", "Enter")
        self.assert_visible("Cell 1 of 1")

    def test_multiline_vim_rerun_and_restore(self) -> None:
        self.assert_visible("Insert")
        self.paste("x = 41")
        self.keys("Enter")
        self.paste("print('ready 🙂')\n# сохранено")
        self.assert_visible("print('ready 🙂')")
        self.keys("C-j")
        self.assert_visible("\nready 🙂", history=True)

        self.tmux("resize-window", "-t", "notebook", "-x", "58", "-y", "10")
        self.paste("x + 1")
        self.assert_visible("x + 1")
        # A terminal that supports the extended keyboard protocol sends Ctrl+Enter as CSI 13;5u.
        self.tmux("send-keys", "-H", "-t", "notebook", "1b", "5b", "31", "33", "3b", "35", "75")
        self.assert_visible("\n42", history=True)
        original = self.cli("cell", "list")["data"]["cells"][1]["id"]

        self.keys("Escape")
        self.assert_visible("Normal")
        self.keys("C-d")
        self.assert_visible("Cell 2 of 2")
        self.keys("Enter", "$", "v")
        self.assert_visible("Visual")
        self.keys("r", "2")
        self.assert_visible("x + 2")
        self.keys("C-j")
        self.assert_visible("\n43", history=True)

        self.keys("Escape")
        self.assert_visible("Normal")
        self.keys(":", "w", "Enter")
        self.assert_visible("Saved")
        document = json.loads(self.notebook.read_text(encoding="utf-8"))
        self.assertEqual(len(document["cells"]), 2)
        self.assertEqual(document["cells"][1]["id"], original)
        self.assertEqual(document["cells"][1]["source"], "x + 2")
        self.assertEqual(document["cells"][1]["outputs"][-1]["data"]["text/plain"], "43")

        self.keys(":", "q", "Enter")
        transcript = self.assert_visible("TERM_RESTORED:0", history=True)
        self.assertIn("\n42", transcript)
        self.assertIn("\n43", transcript)

        self.tmux("respawn-pane", "-k", "-t", "notebook", self.command)
        self.assert_visible("saved result", history=True)
        self.assert_visible("\n43", history=True)
        self.paste("x")
        self.keys("C-j")
        self.assert_visible("NameError", history=True)

    def test_queue_help_and_stable_scratch_numbers(self) -> None:
        self.assertNotIn("Ctrl+D Cells", self.assert_visible("Insert"))
        self.keys("Escape")
        self.assert_visible("Ctrl+D Cells")
        self.keys(":", "h", "e", "l", "p", "Enter")
        self.assert_visible(":cancel #N", history=True)
        one = self.cli("eval", "--stdin", "--request-id", "first", source="41 + 1")
        self.assertEqual(one["data"]["run"]["outcome"], "succeeded")
        self.keys(":", "h", "i", "s", "t", "o", "r", "y", "Enter")
        self.assert_visible("#1 · Scratch", history=True)
        self.keys(":")
        self.paste("keep #1")
        self.keys("Enter")
        self.assertEqual(len(self.cli("cell", "list")["data"]["cells"]), 1)

    def test_output_burst_finishes_in_scrollback_after_notifications_coalesce(self) -> None:
        self.assert_visible("Insert")
        run = self.cli("eval", "--stdin", "--request-id", "burst", source=(
            "import sys\nfor i in range(160):\n    sys.stdout.write(f'line {i}\\n')\n"
            "sys.stdout.write('last burst line\\n')"
        ))["data"]["run"]
        self.assertEqual(run["outcome"], "succeeded")
        self.assert_visible("\nlast burst line", history=True)

    def test_review_both_versions_before_resolving_a_queued_run(self) -> None:
        self.assert_visible("Insert")
        cell = self.cli("cell", "add", "--stdin", source="41 + 1")["data"]
        release = self.root / "release"
        self.cli("eval", "--stdin", "--detach", "--request-id", "hold", source=(
            f"from pathlib import Path\nimport time\nwhile not Path({str(release)!r}).exists(): time.sleep(.01)"
        ))
        queued = self.cli("cell", "run", cell["id"], "--revision", str(cell["revision"]),
                          "--detach", "--request-id", "waiting")["data"]
        self.cli("cell", "edit", cell["id"], "--revision", str(cell["revision"]),
                 "--stdin", source="41 + 2")
        release.touch()
        choices = self.assert_visible(":resolve submitted", history=True)
        for text in ("Original code", "41 + 1", "Updated code", "41 + 2"):
            self.assertIn(text, choices)
        self.keys("Escape")
        self.assert_visible("Normal")
        self.keys(":")
        self.paste("resolve current")
        self.keys("Enter")
        self.assert_visible("\n43", history=True)
        self.assertEqual(self.cli("run", "get", queued["id"])["data"]["revision"], 2)

    def test_failed_save_and_quit_retains_source(self) -> None:
        self.assert_visible("Insert")
        self.paste("x = 41")
        self.keys("Escape")
        self.assert_visible("Normal")
        self.keys(":")
        self.paste(f"wq {self.root}")
        self.keys("Enter")
        self.assert_visible("Choose a file instead of a folder")
        self.assert_visible("x = 41")
        self.assertFalse(self.notebook.exists())
        self.keys(":", "w", "Enter")
        self.assert_visible("Saved")
        saved = json.loads(self.notebook.read_text(encoding="utf-8"))
        self.assertEqual(saved["cells"][0]["source"], "x = 41")
        self.assertEqual(saved["cells"][0]["outputs"], [])
        self.keys(":", "q", "Enter")
        self.assert_visible("TERM_RESTORED:0", history=True)


if __name__ == "__main__":
    unittest.main()
