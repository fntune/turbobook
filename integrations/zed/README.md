# Run a Turbobook cell from Zed

The stock Zed task uses the Turbobook CLI to run an existing cell in a live session. The terminal displays the cell ID, run ID, source revision, outcome, and a preview of up to eight outputs. When the preview omits data, the run record reports `preview_limited` and the total `output_count`. View the full result in Turbobook.

1. Install the Turbobook CLI and Python 3.12 or later. Open the notebook in the Mac app, or start its session with `turbobook session start analysis.tb --metadata`.
2. Use `turbobook --notebook analysis.tb session status --metadata` to get the ID of the cell to run.
3. Copy `run_cell.py` to `.zed/turbobook.py` in your Zed project. Add the entry from `tasks.json` to the project's `.zed/tasks.json`. Keep your existing tasks in that list.
4. Set `TURBOBOOK_TASK_NOTEBOOK` to the notebook path and `TURBOBOOK_TASK_CELL` to the cell ID in the task's `env` object. The task resolves relative paths from the project's root directory. If Zed cannot find the CLI, set `TURBOBOOK_TASK_BINARY` to its absolute path in the same object.
5. Open the trusted Zed project. Run **task: spawn** from the command palette, then select **Turbobook: Run Existing Cell**. To use a global task, add the entry with **zed: open tasks**.

The task reads the live cell revision when it starts. If another client changes the cell before the run is accepted, Turbobook rejects the request. A second invocation submits a new run. Save notebook changes in Turbobook.

See the [Zed tasks reference](https://zed.dev/docs/tasks) and [worktree trust reference](https://zed.dev/docs/worktree-trust).
