# Run a Turbobook cell from Zed

The Zed task uses the Turbobook CLI to run a cell in a live notebook. The terminal shows a preview of up to eight outputs in order. It includes standard output, standard error, results, and Python errors. Open the notebook in Turbobook to see the full result.

1. Install the current Turbobook CLI and Python 3.12 or later. Open the notebook in the current Mac app, or start its session with `turbobook session start analysis.tb --metadata`.
2. Copy `run_cell.py` to `.zed/turbobook.py` in your Zed project. Add the entry from `tasks.json` to the project's `.zed/tasks.json`. Keep your existing tasks in that list.
3. Set `TURBOBOOK_TASK_NOTEBOOK` to the notebook path. The sample sets `TURBOBOOK_TASK_CELL_NUMBER` to `1` to select the first cell. To select by exact ID, replace that setting with `TURBOBOOK_TASK_CELL`. The task reads relative paths from the project root. When both terminal editors are installed or Zed cannot find the Rust CLI, set `TURBOBOOK_TASK_BINARY` to its full path. On macOS you can use the bundled helper at `Turbobook.app/Contents/Helpers/turbobook`. If Zed cannot find Python, set the task's `command` to the full path to Python.
4. Run **task: spawn** from the command palette in the trusted project. Select **Turbobook: Run Existing Cell**. To use a global task, add the entry with **zed: open tasks**.

The task selects the cell by its current position or ID and submits that version of its code. If the cell changes before the session accepts the run, review the notebook before you try again. A second invocation submits a new run. Save notebook changes in Turbobook.

For scripts, use `--cell-number` to select a position or `--cell` to select an exact ID, including IDs that contain only digits. Pass `--json` to print the run record. The record includes `output_count` for the total and `preview_limited` when the preview omits data.

See the [Zed tasks reference](https://zed.dev/docs/tasks) and [worktree trust reference](https://zed.dev/docs/worktree-trust).
