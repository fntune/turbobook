"""Drive the installed terminal binary and its real Python worker through tmux."""

import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import tempfile
import time
from typing import Any
import unittest
from uuid import uuid4


class TerminalTest(unittest.TestCase):
    def setUp(self) -> None:
        if shutil.which("tmux") is None:
            self.skipTest("tmux is required for terminal tests")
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
        # The captured terminal must support syntax and traceback colors.
        self.environment.pop("NO_COLOR", None)
        self.server = f"tb-{uuid4().hex[:10]}"
        self.addCleanup(self.cleanup)
        self.command = (
            f"cd {shlex.quote(str(self.root))} && before=$(stty -g) && "
            f"{shlex.join([str(self.binary), str(self.notebook)])}; rc=$?; "
            "if [ \"$before\" = \"$(stty -g)\" ]; then printf '\\nTERM_RESTORED:%s\\n' \"$rc\"; fi; "
            "while IFS= read -r _; do :; done"
        )
        self.tmux("new-session", "-d", "-x", "84", "-y", "16", "-s", "notebook", self.command)
        self.tmux("set-option", "-s", "escape-time", "10")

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
        if not result.stdout.strip():
            if check:
                self.fail(f"CLI returned empty stdout (rc={result.returncode}): {result.stderr}")
            return {}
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
        self.assert_visible("Normal · ")
        self.assertEqual(self.cli("run", "list")["data"], [])
        self.keys("/", "s")
        self.assert_visible("/s")
        self.keys("C-c")
        self.assert_visible("Normal · ")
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
        self.assert_visible("Normal · ")
        self.keys("C-d")
        self.assert_visible("Cell 2 of 2")
        self.keys("Enter", "$", "v")
        self.assert_visible("Visual")
        self.keys("r", "2")
        self.assert_visible("x + 2")
        self.keys("C-j")
        self.assert_visible("\n43", history=True)

        self.keys("Escape")
        self.assert_visible("Normal · ")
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
        self.cli("cell", "add", "--stdin", "--run", "--detach", "--request-id", "hold", source=(
            f"from pathlib import Path\nimport time\nwhile not Path({str(release)!r}).exists(): time.sleep(.01)"
        ))
        queued = self.cli("cell", "run", cell["id"], "--revision", str(cell["revision"]),
                          "--detach", "--request-id", "waiting")["data"]
        self.cli("cell", "edit", cell["id"], "--revision", str(cell["revision"]),
                 "--stdin", source="41 + 2")
        release.touch()
        choices = self.assert_visible(":resolve current", history=True)
        for text in ("Original code", "41 + 1", "Updated code", "41 + 2"):
            self.assertIn(text, choices)
        self.keys("Escape")
        self.assert_visible("Normal · ")
        self.keys(":")
        self.paste("resolve current")
        self.keys("Enter")
        self.assert_visible("\n43", history=True)
        self.assertEqual(self.cli("run", "get", queued["id"])["data"]["revision"], 2)

    def test_failed_save_and_quit_retains_source(self) -> None:
        self.assert_visible("Insert")
        self.paste("x = 41")
        self.keys("Escape")
        self.assert_visible("Normal · ")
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

    def test_markdown_cell_toggle_render_and_reopen(self) -> None:
        self.assert_visible("Insert")
        self.keys("/")
        self.assert_visible("/run")
        self.keys("m", "d", "Enter")
        self.assert_visible("New Markdown cell")
        self.paste("# Section Notes\n- **bold** with `inline_code`\n> quoted insight")
        self.assert_visible("quoted insight")
        self.assert_visible("md")
        self.keys("C-j")
        transcript = self.assert_visible("Md [1]", history=True)
        self.assertIn("Section Notes", transcript)
        self.assertIn("• bold with inline_code", transcript)
        self.assertIn("│ quoted insight", transcript)
        # Markdown submission must never attempt Python execution.
        self.assertEqual(self.cli("run", "list")["data"], [])
        cells = self.cli("cell", "list")["data"]["cells"]
        self.assertEqual(len(cells), 1)
        self.assertEqual(cells[0]["type"], "markdown")

        # Toggle existing cell Markdown -> Code -> Markdown via Cells navigation (y / m).
        self.keys("Escape")
        self.assert_visible("Normal · ")
        self.keys("C-d")
        self.assert_visible("Cell 1 of 1")
        self.keys("y")
        self.assert_visible("Switched to Code cell")
        self.assertEqual(self.cli("cell", "list")["data"]["cells"][0]["type"], "code")
        self.keys("m")
        self.assert_visible("Switched to Markdown cell")
        self.assertEqual(self.cli("cell", "list")["data"]["cells"][0]["type"], "markdown")

        self.keys(":", "w", "Enter")
        self.assert_visible("Saved")
        self.keys(":", "q", "Enter")
        self.assert_visible("TERM_RESTORED:0", history=True)

        self.tmux("respawn-pane", "-k", "-t", "notebook", self.command)
        restored = self.assert_visible("Md [1]", history=True)
        self.assertIn("Section Notes", restored)
        self.assertIn("│ quoted insight", restored)

    def test_slash_palette_restart_clear_run_all_and_export(self) -> None:
        self.assert_visible("Insert")
        self.paste("a = 10")
        self.keys("C-j")
        self.assert_visible("In [1]:", history=True)
        self.paste("a + 5")
        self.keys("C-j")
        self.assert_visible("Out [2]:", history=True)
        self.assert_visible("\n15", history=True)

        # /clear via palette clears all stored cell outputs.
        self.keys("/")
        self.assert_visible("/clear")
        self.paste("clear")
        self.keys("Enter")
        self.assert_visible("Cleared all outputs")
        cells = self.cli("cell", "list")["data"]["cells"]
        self.assertEqual(cells[1]["outputs"], [])

        # /restart via palette restarts the Python kernel (drops `a`).
        self.keys("/", "r", "e", "s", "t", "a", "r", "t", "Tab")
        self.assert_visible("Kernel restarted", history=True)
        probe = self.cli(
            "eval", "--stdin", "--request-id", "after-restart", check=False, source="a"
        )
        self.assertEqual(probe["data"]["run"]["outcome"], "failed")

        # /all via palette runs all code cells and recomputes 15.
        self.keys("/", "a", "l", "l", "Enter")
        self.assert_visible("Queued 2 cells")
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            cells = self.cli("cell", "list")["data"]["cells"]
            if cells[1]["outputs"] and cells[1]["outputs"][-1]["data"].get("text/plain") == "15":
                break
            time.sleep(0.05)
        self.assertEqual(cells[1]["outputs"][-1]["data"]["text/plain"], "15")

        # /export via palette exports a valid .ipynb file.
        export_path = self.root / "exported.ipynb"
        self.keys("/")
        self.paste(f"export {export_path}")
        self.keys("Enter")
        self.assert_visible("Exported exported.ipynb")
        exported = json.loads(export_path.read_text(encoding="utf-8"))
        self.assertEqual(exported["nbformat"], 4)
        self.assertEqual(len(exported["cells"]), 2)

        # /quit via palette exits cleanly.
        self.keys("/", "q", "u", "i", "t", "Enter")
        self.assert_visible("TERM_RESTORED:0", history=True)

    def test_dynamic_height_growth_syntax_highlight_and_error_styling(self) -> None:
        self.assert_visible("Insert")
        initial_pane = self.tmux("capture-pane", "-p", "-t", "notebook")
        self.assertEqual(
            sum(1 for line in initial_pane.splitlines() if line.startswith("┃ ")),
            1,
        )

        self.paste("def double(n):\n    # comment\n    return n * 2\ndouble(21)")
        self.assert_visible("double(21)")
        grown_plain = self.tmux("capture-pane", "-p", "-t", "notebook")
        self.assertEqual(
            sum(1 for line in grown_plain.splitlines() if line.startswith("┃ ")),
            4,
        )
        grown_ansi = self.tmux("capture-pane", "-e", "-p", "-t", "notebook")
        self.assertIn("\x1b[", grown_ansi)
        # Keyword `def` and comment `# comment` must be styled distinctly.
        self.assertRegex(grown_ansi, r"\x1b\[[0-9;]*mdef")
        self.assertRegex(grown_ansi, r"\x1b\[[0-9;]*m# comment")

        self.keys("C-j")
        self.assert_visible("\n42", history=True)
        self.assert_visible("Out [1]:", history=True)
        self.assert_visible("✓ ", history=True)
        # Dynamic growth/shrink must never leak ghost prompt chrome into scrollback history.
        history_after_exec = self.tmux("capture-pane", "-p", "-S", "-", "-t", "notebook")
        self.assertEqual(history_after_exec.count("Write Python…"), 1)

        # Prompt shrinks back to 1 rail line after submission.
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            shrunk = self.tmux("capture-pane", "-p", "-t", "notebook")
            if sum(1 for line in shrunk.splitlines() if line.startswith("┃ ")) == 1:
                break
            time.sleep(0.05)
        self.assertEqual(
            sum(1 for line in shrunk.splitlines() if line.startswith("┃ ")),
            1,
        )

        # Stderr and traceback render with red styling.
        self.paste("import sys\nprint('err-line', file=sys.stderr)\n1 / 0")
        self.keys("C-j")
        self.assert_visible("ZeroDivisionError", history=True)
        ansi_hist = self.tmux("capture-pane", "-e", "-p", "-S", "-", "-t", "notebook")
        self.assertIn("err-line", ansi_hist)
        self.assertRegex(ansi_hist, r"\x1b\[[0-9;]*38;5;1merr-line")
        self.assertRegex(ansi_hist, r"\x1b\[[0-9;]*38;5;1mZeroDivisionError")

    def test_delta_stream_cell_ops_and_recall_navigation(self) -> None:
        self.assert_visible("Insert")
        c1 = self.cli("cell", "add", "--stdin", source="first = 100\nfirst")["data"]
        c2 = self.cli("cell", "add", "--stdin", source="second = 200\nsecond")["data"]
        self.cli("cell", "run", c1["id"], "--revision", str(c1["revision"]), "--request-id", "d1")
        self.assert_visible("\n100", history=True)

        # Recall previous cells with Up/Down from an empty Insert prompt.
        self.keys("Up")
        self.assert_visible("second = 200")
        self.keys("Up")
        self.assert_visible("first = 100")
        self.keys("Down", "Down")
        self.assert_visible("second = 200")

        # Cells mode: duplicate (c), move up (K), clear single cell output (x).
        self.keys("Escape")
        self.assert_visible("Normal · ")
        self.keys("C-d")
        self.assert_visible("Cell 2 of 2")
        self.keys("c")
        self.assert_visible("Cell 3 of 3")
        self.assertEqual(len(self.cli("cell", "list")["data"]["cells"]), 3)

        self.keys("K")
        self.assert_visible("Moved to Cell 2")
        self.keys("k")
        self.assert_visible("Cell 1 of 3")
        self.keys("x")
        self.assert_visible("Cleared cell outputs")
        cells = self.cli("cell", "list")["data"]["cells"]
        self.assertEqual(cells[0]["id"], c1["id"])
        self.assertEqual(cells[0]["outputs"], [])
        self.assertEqual(cells[2]["id"], c2["id"])

        # /move with out-of-range index clamps cleanly to last cell and reports already-there on repeat.
        self.keys("/")
        self.paste("move 99")
        self.keys("Enter")
        self.assert_visible("Moved to Cell 3")
        cells = self.cli("cell", "list")["data"]["cells"]
        self.assertEqual(cells[2]["id"], c1["id"])
        self.keys("/")
        self.paste("move 99")
        self.keys("Enter")
        self.assert_visible("Already at Cell 3")

    def test_cr_progress_normalization_and_clean_save(self) -> None:
        self.assert_visible("Insert")
        self.paste(
            "import sys\n"
            "for pct in (10, 50, 100):\n"
            "    sys.stdout.write(f'Progress {pct}%\\r')\n"
            "sys.stdout.write('\\n')\n"
            "42"
        )
        self.keys("C-j")
        transcript = self.assert_visible("Progress 100%", history=True)
        self.assertNotIn("Progress 10%", transcript)
        self.assertNotIn("Progress 50%", transcript)
        self.assert_visible("\n42", history=True)

        # :w-clean writes source-only file on disk without clearing live outputs.
        self.keys("Escape")
        self.assert_visible("Normal · ")
        self.keys(":")
        self.paste("w-clean")
        self.keys("Enter")
        self.assert_visible("Saved clean")
        saved_clean = json.loads(self.notebook.read_text(encoding="utf-8"))
        self.assertEqual(len(saved_clean["cells"]), 1)
        self.assertEqual(saved_clean["cells"][0]["outputs"], [])
        # Live session still retains outputs.
        live_cells = self.cli("cell", "list")["data"]["cells"]
        self.assertTrue(live_cells[0]["outputs"])

        self.keys(":", "q", "Enter")
        self.assert_visible("TERM_RESTORED:0", history=True)

    def test_sql_commands_and_ctrl_g_overview_toggle(self) -> None:
        import sqlite3

        db_path = self.root / "term.sqlite"
        with sqlite3.connect(db_path) as conn:
            conn.execute("CREATE TABLE metrics (id INTEGER PRIMARY KEY, score INTEGER)")
            conn.execute("INSERT INTO metrics (id, score) VALUES (1, 99)")
            conn.commit()
        conns_path = self.root / "connections.toml"
        conns_path.write_text(
            f'[term_db]\ntype = "sqlite"\npath = "{db_path}"\n',
            encoding="utf-8",
        )
        # Launch a fresh notebook with TURBOBOOK_CONNECTIONS_FILE set so setUp's
        # initial daemon cannot race or reuse a stale environment.
        self.assert_visible("Insert")
        self.tmux("kill-server", check=False)
        self.cli("session", "stop", "--force", check=False)
        self.notebook = self.root / "sql terminal test.tb"
        self.environment["TURBOBOOK_CONNECTIONS_FILE"] = str(conns_path)
        self.command = (
            f"cd {shlex.quote(str(self.root))} && before=$(stty -g) && "
            f"{shlex.join([str(self.binary), str(self.notebook)])}; rc=$?; "
            "if [ \"$before\" = \"$(stty -g)\" ]; then printf '\\nTERM_RESTORED:%s\\n' \"$rc\"; fi; "
            "while IFS= read -r _; do :; done"
        )
        self.tmux("new-session", "-d", "-x", "84", "-y", "18", "-s", "notebook", self.command)
        self.tmux("set-option", "-s", "escape-time", "10")

        self.assert_visible("Insert")
        self.paste("x = 7\nx")
        self.keys("C-j")
        self.assert_visible("\n7", history=True)

        # :connections lists both implicit local and configured term_db.
        self.keys("Escape")
        self.assert_visible("Normal · ")
        self.keys(":")
        self.paste("connections")
        self.keys("Enter")
        hist = self.assert_visible("term_db (sqlite)", history=True)
        self.assertIn("local (duckdb)", hist)

        # :connect term_db switches default SQL connection and :schema displays tables/columns.
        self.keys(":")
        self.paste("connect term_db")
        self.keys("Enter")
        self.assert_visible("SQL connection: term_db")

        self.keys(":")
        self.paste("schema metrics")
        self.keys("Enter")
        schema_hist = self.assert_visible("Schema · term_db", history=True)
        self.assertIn("metrics", schema_hist)
        self.assertIn("score", schema_hist)

        # /sql switches new cell to SQL and executes against term_db.
        self.keys("i")
        self.assert_visible("Insert")
        self.keys("/", "s", "q", "l", "Enter")
        self.assert_visible("New SQL cell")
        self.paste("SELECT score FROM metrics")
        self.keys("C-j")
        self.assert_visible("99", history=True)
        cells = self.cli("cell", "list")["data"]["cells"]
        self.assertEqual(len(cells), 2)
        self.assertEqual(cells[1]["type"], "sql")
        self.assertEqual(cells[1]["sql_connection"], "term_db")

        # Ctrl+G toggles into Full-Overview TUI view showing all cells cleanly.
        self.keys("C-g")
        overview = self.assert_visible("Overview")
        self.assertIn("In [1]", overview)
        self.assertIn("SQL [2] @term_db", overview)

        # Navigate up in Overview to Cell 1, then toggle back to REPL with Ctrl+G.
        self.keys("k")
        self.assert_visible("Cell 1 of 2")
        self.keys("C-g")
        repl = self.assert_visible("REPL · Ctrl+G for Overview")
        self.assertIn("Write Python…", repl)
        # All cells and state remain intact after round-trip toggle.
        self.assertEqual(len(self.cli("cell", "list")["data"]["cells"]), 2)

        self.keys("Escape")
        self.assert_visible("Normal · ")
        self.keys(":", "w", "Enter")
        self.assert_visible("Saved")
        self.keys(":", "q", "Enter")
        self.assert_visible("TERM_RESTORED:0", history=True)


if __name__ == "__main__":
    unittest.main()
