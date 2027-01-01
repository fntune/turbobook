"""Check a packaged Turbobook binary from inside Linux ARM64."""

import argparse
import json
import logging
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile
from typing import Any


class Notebook:
    """Run the installed CLI against a temporary local session."""

    def __init__(self, root: Path, binary: Path) -> None:
        self.binary = binary
        self.root = root
        self.path = root / "training.tb"
        self.env = {
            **os.environ, "DO_NOT_TRACK": "1",
            "TURBOBOOK_RUNTIME_DIR": str(root / "sock"),
            "TURBOBOOK_STATE_DIR": str(root / "state"),
        }
        self.cli("session", "start", "--python", sys.executable)

    def cli(self, *args: str, source: str = "") -> dict[str, Any]:
        completed = subprocess.run(
            [str(self.binary), "--notebook", str(self.path), *args],
            cwd=self.root,
            env=self.env,
            input=source,
            text=True,
            capture_output=True,
            timeout=45,
            check=False,
        )
        if completed.returncode != 0:
            raise RuntimeError(f"{args}: {completed.stdout}\n{completed.stderr}")
        return json.loads(completed.stdout).get("data") or {}

    def submit(self, *args: str, source: str) -> dict[str, Any]:
        receipt = self.cli(*args, source=source)
        run = receipt["run"]
        assert run["outcome"] == "succeeded", receipt
        return run

    def switch_to_sandbox(self) -> None:
        settings = self.cli("session", "start", "--sandbox")
        assert settings["backend"]["kind"] == "sandbox", settings


def output_text(run: dict[str, Any]) -> str:
    """Return the textual output of a completed run."""
    return "".join(output.get("text", "") for output in run["outputs"])


def check_local(notebook: Notebook) -> None:
    """Verify that source exists on disk before live execution and that Explore copies values."""
    saved_source = """
import json
from pathlib import Path
history = [0.87, 0.69, 0.54, 0.43, 0.38, 0.34, 0.36, 0.41, 0.47, 0.58]
disk = json.loads(Path("training.tb").read_text())
assert "history =" in disk["cells"][0]["source"]
len(history)
""".lstrip()
    setup = notebook.submit("cell", "add", "--run", "--stdin", "--request-id", "setup", source=saved_source)
    assert output_text(setup) == "10", setup
    copied = notebook.submit(
        "eval", "--import", "history", "--stdin", "--request-id", "demo",
        source="epoch = 1 + history.index(min(history))\nhistory.clear()\nepoch",
    )
    assert output_text(copied) == "6" and copied["cell"] is None, copied
    check = notebook.submit(
        "cell", "add", "--run", "--stdin", "--request-id", "check-live",
        source='len(history), "epoch" in globals()',
    )
    assert output_text(check) == "(10, False)", check
    logging.info("Saved cell executed and Explore returned epoch 6. Live history still has 10 values.")


def check_sandbox(notebook: Notebook) -> None:
    """Verify the native binary can run cells and experiments through Docker."""
    notebook.switch_to_sandbox()
    source = """
import os
from pathlib import Path
assert os.geteuid() != 0
assert not Path("/package/turbobook").exists()
assert not Path("/var/run/docker.sock").exists()
assert os.listdir("/sys/class/net") == ["lo"]
history = [0.87, 0.69, 0.54, 0.43, 0.38, 0.34, 0.36, 0.41, 0.47, 0.58]
len(history)
""".lstrip()
    live = notebook.submit("cell", "add", "--run", "--stdin", "--request-id", "sandbox-live", source=source)
    assert output_text(live) == "10", live
    copied = notebook.submit(
        "eval", "--import", "history", "--stdin", "--request-id", "sandbox-explore",
        source="1 + history.index(min(history))",
    )
    assert output_text(copied) == "6" and copied["cell"] is None, copied
    logging.info("The sandbox has no host files or network interfaces except loopback. Explore returned epoch 6.")


def main() -> None:
    """Run the package tests with an isolated notebook directory."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument(
        "--arch",
        choices=("arm64", "x86_64"),
        default="arm64",
        help="expected Linux architecture (default: arm64)",
    )
    parser.add_argument("--sandbox", action="store_true", help="also test Docker on this Linux host")
    args = parser.parse_args()
    logging.basicConfig(level=logging.INFO, format="%(message)s")
    expected_machines = ("aarch64", "arm64") if args.arch == "arm64" else ("x86_64", "amd64")
    assert platform.system() == "Linux" and platform.machine() in expected_machines
    assert sys.version_info >= (3, 12)
    binary = args.binary.resolve(strict=True)
    logging.info(subprocess.check_output([str(binary), "--version"], text=True).strip())
    with tempfile.TemporaryDirectory(prefix="tb-package-") as directory:
        notebook = Notebook(Path(directory), binary)
        try:
            check_local(notebook)
            if args.sandbox:
                check_sandbox(notebook)
        finally:
            notebook.cli("session", "stop", "--force")


if __name__ == "__main__":
    main()
