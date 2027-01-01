import argparse
import json
import os
import subprocess
import sys
from dataclasses import dataclass
from itertools import groupby
from pathlib import Path
from uuid import uuid4


class TaskError(Exception):
    def __init__(
        self, message: str, *, status: int = 4, reply: dict[str, object] | None = None
    ) -> None:
        super().__init__(message)
        self.status = status
        self.reply = reply


@dataclass(frozen=True)
class RunPreview:
    record: dict[str, object]
    outputs: list[dict[str, object]]
    count: int
    limited: bool
    outcome: str | None
    pause_reason: str | None


def main() -> int:
    """Run the current revision of one cell in a live notebook."""
    parser = argparse.ArgumentParser(description=main.__doc__)
    parser.add_argument("--notebook", default=os.environ.get("TURBOBOOK_TASK_NOTEBOOK"))
    cells = parser.add_mutually_exclusive_group()
    cells.add_argument("--cell", help="Exact cell ID")
    cells.add_argument("--cell-number", help="Cell position, starting at 1")
    parser.add_argument("--binary", default=os.environ.get("TURBOBOOK_TASK_BINARY", "turbobook"))
    parser.add_argument("--json", action="store_true", help="Print a JSON run record")
    args = parser.parse_args()

    try:
        if not args.notebook:
            raise TaskError("Set the path of a .tb or .ipynb notebook.", status=2)
        try:
            notebook = Path(args.notebook).expanduser().absolute()
        except (OSError, RuntimeError) as error:
            raise TaskError("Could not resolve the notebook path.", status=2) from error
        if notebook.suffix.lower() not in {".tb", ".ipynb"}:
            raise TaskError("Select a .tb or .ipynb notebook.", status=2)
        cell, number = args.cell, args.cell_number
        if cell is None and number is None:
            cell = os.environ.get("TURBOBOOK_TASK_CELL")
            number = os.environ.get("TURBOBOOK_TASK_CELL_NUMBER")
        if number is not None:
            if cell is not None:
                raise TaskError("Set one cell ID or one cell number.", status=2)
            if not number.isascii() or not number.isdecimal() or not number.lstrip("0"):
                raise TaskError("Enter a cell number of 1 or greater.", status=2)
            selection = ["cell", "locate", number]
        elif cell:
            selection = ["cell", "get", "--metadata", "--", cell]
        else:
            raise TaskError("Set a cell ID or cell number.", status=2)
        cli = [args.binary, "--actor", "zed"]
        data, _ = _call([*cli, "--notebook", str(notebook), *selection], "cell_revision")
        session, cell_id, revision = _selection(data, cell)
        data, status = _call(
            [
                *cli, "--session", session, "cell", "run", "--revision", str(revision),
                "--request-id", str(uuid4()), "--metadata", "--", cell_id,
            ],
            "run_state",
        )
        run = _read_run(cli, session, cell_id, revision, data)
        if args.json:
            record = {
                **run.record,
                "outputs": run.outputs,
                "output_count": run.count,
                "preview_limited": run.limited,
            }
            _write_json({"version": 1, "type": "run", "data": {**data, "run": record}})
        else:
            _render_run(run)
        return status
    except TaskError as error:
        if args.json:
            _write_json(error.reply or {
                "version": 1,
                "type": "error",
                "data": {"code": "task_error", "message": str(error)},
            })
        else:
            sys.stderr.write(f"Turbobook: {error}\n")
        return error.status


def _call(command: list[str], expected: str) -> tuple[dict[str, object], int]:
    try:
        process = subprocess.run(command, capture_output=True, check=False)
    except FileNotFoundError as error:
        raise TaskError("Turbobook CLI not found. Check TURBOBOOK_TASK_BINARY.") from error
    except (OSError, ValueError) as error:
        raise TaskError("Could not start the Turbobook CLI. Check TURBOBOOK_TASK_BINARY.") from error
    try:
        reply: object = json.loads(process.stdout)
    except ValueError as error:
        raise TaskError("Could not read the reply from Turbobook. Check the CLI version.") from error
    if not isinstance(reply, dict) or reply.get("version") != 1 or not isinstance(reply.get("data"), dict):
        raise TaskError("Could not read the reply from Turbobook. Check the CLI version.")
    data = reply["data"]
    if reply.get("type") == "error":
        raise TaskError(_refusal(data, expected), status=process.returncode or 4, reply=reply)
    if reply.get("type") != expected or (expected != "run_state" and process.returncode):
        raise TaskError("Turbobook could not complete the selected command.")
    return data, process.returncode


def _refusal(data: dict[str, object], command: str) -> str:
    code, cause, message = data.get("code"), data.get("cause"), data.get("message")
    if code == "not_found" and command == "cell_revision":
        return "No cell matches the selection. Check the cell number or ID in Turbobook."
    if code == "not_found" and command == "run_state":
        return "The selected cell was deleted. Review the notebook before running it again."
    if command == "run_state" and (cause == "cell_changed" or (
        code == "conflict" and isinstance(message, str) and message.startswith("cell revision is ")
    )):
        return "The selected cell changed. Review the notebook before running it again."
    if code == "cli_error" and isinstance(message, str) and (
        message.startswith("no live session") or message.endswith("is unavailable")
        or message == "session ended before sending a reply"
    ):
        return "The Python session is unavailable. Open the notebook in Turbobook and try again."
    if code == "invalid_arguments":
        return "Turbobook could not read the cell selection. Check the task settings and CLI version."
    return "Turbobook could not complete the request. Open the notebook in Turbobook for details."


def _selection(data: dict[str, object], requested_id: str | None) -> tuple[str, str, int]:
    session, cell_id, revision = data.get("session"), data.get("id"), data.get("revision")
    if not isinstance(session, str) or not session or not isinstance(cell_id, str) or not cell_id:
        raise TaskError("Could not confirm the selected cell in the live notebook.")
    if (requested_id is not None and cell_id != requested_id) or type(revision) is not int or revision < 1:
        raise TaskError("Could not confirm the selected cell in the live notebook.")
    return session, cell_id, revision


def _read_run(
    cli: list[str], session: str, cell_id: str, revision: int, data: dict[str, object],
) -> RunPreview:
    run = data.get("run")
    if not isinstance(run, dict) or run.get("cell") != cell_id or run.get("revision") != revision:
        raise TaskError("Could not confirm the result for the selected cell.")
    run_id = run.get("id")
    output_range = run.get("outputs")
    count = output_range.get("count") if isinstance(output_range, dict) else None
    if not isinstance(run_id, str) or not run_id or type(count) is not int or count < 0:
        raise TaskError("Could not read the result for the selected cell.")
    outcome = run.get("outcome")
    pause = data.get("pause")
    reason = pause.get("reason") if isinstance(pause, dict) else None
    if (outcome is not None and not isinstance(outcome, str)) or (
        pause is not None and not isinstance(reason, str)
    ):
        raise TaskError("Could not read the run status.")

    outputs: list[dict[str, object]] = []
    limited = False
    if count:
        preview, _ = _call([*cli, "--session", session, "run", "preview", run_id], "run_preview")
        count, outputs, limited = _preview_outputs(preview)
    return RunPreview(run, outputs, count, limited, outcome, reason)


def _preview_outputs(data: dict[str, object]) -> tuple[int, list[dict[str, object]], bool]:
    count, items = data.get("count"), data.get("outputs")
    if type(count) is not int or not isinstance(items, list) or count < len(items):
        raise TaskError("Could not read the output preview.")
    outputs: list[dict[str, object]] = []
    limited = count > len(items)
    for item in items:
        if not isinstance(item, dict):
            raise TaskError("Could not read an item in the output preview.")
        kind, output, text = item.get("kind"), item.get("output"), item.get("text")
        if kind == "complete" and isinstance(output, dict):
            outputs.append(output)
        elif kind == "reference" and isinstance(text, str):
            notice = "Open Turbobook to view the full output."
            outputs.append({"type": "execute_result", "text": f"{text}\n{notice}" if text else notice})
            limited = True
        else:
            raise TaskError("Could not read an item in the output preview.")
    return count, outputs, limited


def _render_run(run: RunPreview) -> None:
    for kind, group in groupby(run.outputs, _output_kind):
        if kind in ("stdout", "stderr"):
            text = "".join(_output_text(output) for output in group)
            _write_block("Standard output" if kind == "stdout" else "Standard error", text)
        else:
            for output in group:
                _write_block("Python error" if kind == "error" else "Result", _output_text(output))
    if run.count > len(run.outputs):
        sys.stdout.write(
            f"Showing {len(run.outputs)} of {run.count} outputs. "
            "Open Turbobook to view all outputs.\n"
        )

    status = {
        "succeeded": "Run completed.",
        "failed": "Run failed.",
        "interrupted": "Run interrupted.",
        "canceled": "Run canceled.",
        "unknown": "The run outcome is unknown.",
        None: "Run queued.",
    }.get(run.outcome, "Could not confirm the run outcome.")
    if run.pause_reason is not None:
        status = {
            "run_failed": "Run failed. Open Turbobook to resume the queue.",
            "source_changed": "Queue paused. A cell changed. Review it in Turbobook.",
            "worker_lost": "Queue paused. Python stopped.",
        }.get(run.pause_reason, "Queue paused. Open Turbobook for details.")
    sys.stdout.write(f"Turbobook: {status}\n")


def _output_kind(output: dict[str, object]) -> object:
    kind = output.get("type")
    return output.get("name") if kind == "stream" else kind


def _output_text(output: dict[str, object]) -> str:
    text, data = output.get("text"), output.get("data")
    if isinstance(text, str):
        return text
    if isinstance(data, dict):
        plain = data.get("text/plain")
        if isinstance(plain, str):
            return plain
        if "image/png" in data:
            return "Open Turbobook to view the image."
    if output.get("type") == "error":
        name, message = output.get("ename"), output.get("evalue")
        if isinstance(name, str):
            return f"{name}: {message}" if isinstance(message, str) and message else name
        traceback = output.get("traceback")
        if isinstance(traceback, list) and all(isinstance(line, str) for line in traceback):
            return "".join(traceback)
    return ""


def _write_block(label: str, text: str) -> None:
    if text:
        sys.stdout.write(f"{label}\n{text}")
        if not text.endswith("\n"):
            sys.stdout.write("\n")


def _write_json(payload: dict[str, object]) -> None:
    sys.stdout.write(json.dumps(payload) + "\n")


if __name__ == "__main__":
    raise SystemExit(main())
