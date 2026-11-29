# The `.tb` format

A notebook is plain JSON, written with two-space indentation so changes show up line by line in `git diff`. See [`examples/demo.tb`](../examples/demo.tb) for a complete file.

```json
{
  "version": 1,
  "metadata": {
    "title": "analysis",
    "created": "2026-01-01T11:00:00Z",
    "modified": "2026-01-01T12:00:00Z"
  },
  "cells": [
    {
      "id": "3f2a1c8b-...",
      "type": "code",
      "source": "import pandas as pd\ndf = pd.read_csv('data.csv')",
      "outputs": [],
      "meta": { "exec_count": 1, "exec_ms": 42 }
    }
  ]
}
```

| Field | Meaning |
|-------|---------|
| `version` | Format version, currently `1` |
| `metadata` | Optional `title`, `created` and `modified`. turbobook sets `modified` each time it saves |
| `cells[].id` | Random UUID, kept for the life of the cell |
| `cells[].type` | Cell type. Code is the only kind so far |
| `cells[].source` | The cell's code |
| `cells[].outputs` | Saved outputs: `stdout` / `stderr` streams, `execute_result` and `error` |
| `cells[].meta` | Optional `exec_count`, `exec_ms` and `collapsed` |

Each cell keeps its random ID for life, so moving or rerunning a cell changes only the lines that belong to it.

**Known issue.** turbobook currently saves each cell's `type` as an empty string and leaves out `metadata.created`, so it can't reopen a file it saved. The [README's Limits section](../README.md#limits) has a one-line repair until the save code is fixed.
