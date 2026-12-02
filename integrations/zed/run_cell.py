import argparse
import json
import logging
import os
import subprocess
import sys
from pathlib import Path
from uuid import uuid4


def main() -> int:
    """Run the current revision of an existing cell in a named session."""
    parser = argparse.ArgumentParser(description=main.__doc__)
    parser.add_argument("--notebook", default=os.environ.get("TURBOBOOK_TASK_NOTEBOOK"))
    parser.add_argument("--cell", default=os.environ.get("TURBOBOOK_TASK_CELL"))
    parser.add_argument("--binary", default=os.environ.get("TURBOBOOK_TASK_BINARY", "turbobook"))
    args = parser.parse_args()

    if not args.notebook or not args.cell:
        parser.error("supply a notebook path and an existing cell ID")
    notebook = Path(args.notebook).expanduser().absolute()
    if notebook.suffix != ".tb":
        parser.error("supply a .tb notebook path and an existing cell ID")
    cli = [args.binary, "--actor", "zed"]
    try:
        selected = subprocess.run(
            [*cli, "--notebook", str(notebook), "cell", "get", args.cell, "--metadata"],
            check=False,
            stdout=subprocess.PIPE,
        )
        if selected.returncode:
            sys.stdout.buffer.write(selected.stdout)
            return selected.returncode
        session, revision = _selection(selected.stdout, args.cell)
        run = subprocess.run(
            [
                *cli, "--session", session, "cell", "run", args.cell,
                "--revision", str(revision), "--request-id", str(uuid4()),
                "--metadata",
            ],
            check=False,
            stdout=subprocess.PIPE,
        )
        return _report_run(cli, session, run)
    except (OSError, ValueError) as error:
        logging.error("%s", error)
        return 4


def _selection(content: bytes, cell_id: str) -> tuple[str, int]:
    data = _reply_data(json.loads(content), "cell_revision")
    session = data.get("session")
    revision = data.get("revision")
    if not isinstance(session, str) or not session or data.get("id") != cell_id:
        raise ValueError("The reply did not identify the live session and requested cell.")
    if type(revision) is not int or revision < 1:
        raise ValueError(f"Cell {cell_id} has no valid revision.")
    return session, revision


def _report_run(cli: list[str], session: str, completed: subprocess.CompletedProcess[bytes]) -> int:
    reply: object = json.loads(completed.stdout)
    if completed.returncode and isinstance(reply, dict) and reply.get("type") == "error":
        sys.stdout.buffer.write(completed.stdout)
        return completed.returncode
    data = _reply_data(reply, "run_state")
    run = data.get("run")
    if not isinstance(run, dict):
        raise ValueError("The Turbobook run has no metadata.")
    run_id = run.get("id")
    output_range = run.get("outputs")
    count = output_range.get("count") if isinstance(output_range, dict) else None
    if not isinstance(run_id, str) or not run_id or type(count) is not int or count < 0:
        raise ValueError("The Turbobook run has no ID or output count.")

    outputs: list[dict[str, object]] = []
    limited = False
    if count:
        preview = subprocess.run(
            [*cli, "--session", session, "run", "preview", run_id],
            check=False,
            stdout=subprocess.PIPE,
        )
        if preview.returncode:
            sys.stdout.buffer.write(preview.stdout)
            return preview.returncode
        outputs, limited = _preview_outputs(preview.stdout, run_id)
    run["outputs"] = outputs
    run["output_count"] = count
    run["preview_limited"] = limited
    payload = {"version": 1, "type": "run", "data": data}
    sys.stdout.buffer.write(json.dumps(payload).encode() + b"\n")
    return completed.returncode


def _preview_outputs(content: bytes, run_id: str) -> tuple[list[dict[str, object]], bool]:
    data = _reply_data(json.loads(content), "run_preview")
    count, items = data.get("count"), data.get("outputs")
    if type(count) is not int or not isinstance(items, list) or count < len(items):
        raise ValueError("The Turbobook run preview has an invalid output count.")
    outputs: list[dict[str, object]] = []
    limited = count > len(items)
    for item in items:
        if not isinstance(item, dict):
            raise ValueError("The Turbobook run preview has an invalid item.")
        kind = item.get("kind")
        output = item.get("output")
        text = item.get("text")
        if kind == "complete" and isinstance(output, dict):
            outputs.append(output)
        elif kind == "reference" and isinstance(text, str):
            notice = f"Full output is available in Turbobook for run {run_id}."
            outputs.append({"type": "execute_result", "text": f"{text}\n{notice}" if text else notice})
            limited = True
        else:
            raise ValueError("The Turbobook run preview has an invalid item.")
    return outputs, limited


def _reply_data(reply: object, kind: str) -> dict[str, object]:
    if not isinstance(reply, dict) or reply.get("version") != 1 or reply.get("type") != kind:
        raise ValueError(f"Expected Turbobook CLI version 1 response {kind}.")
    data = reply.get("data")
    if not isinstance(data, dict):
        raise ValueError(f"The Turbobook response {kind} has no data.")
    return data


if __name__ == "__main__":
    raise SystemExit(main())
