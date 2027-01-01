# The `.tb` Format & `.ipynb` Bridge

A Turbobook notebook (`.tb`) is indented two-space JSON with a stable UUID per cell, so reordering, editing, or rerunning cells keeps `git diff` clean and reviewable. See [`examples/demo.tb`](../examples/demo.tb) for a sample file.

## Schema (version 1)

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
      "id": "11111111-1111-4111-8111-111111111101",
      "type": "markdown",
      "source": "# Revenue summary\nQuarterly metrics from `sales.csv`.",
      "outputs": [],
      "meta": {
        "turbobook_source_revision": 1
      }
    },
    {
      "id": "3f2a1c8b-7a91-4d32-9b10-0e8f4c6b1a02",
      "type": "code",
      "source": "import pandas as pd\ndf = pd.read_csv('sales.csv')\ndf.head()",
      "outputs": [
        {
          "type": "execute_result",
          "text": "5 rows × 3 columns\n...",
          "data": {
            "text/plain": "5 rows × 3 columns\n...",
            "application/vnd.turbobook.table+json": "{...}"
          }
        }
      ],
      "meta": {
        "exec_count": 1,
        "exec_ms": 42,
        "turbobook_source_revision": 1,
        "turbobook_result_revision": 1,
        "turbobook_result_actor": { "id": "terminal-1", "kind": "terminal" }
      }
    }
  ]
}
```

### Top-level fields

| Field | Meaning |
| --- | --- |
| `version` | Format version, currently `1` (both integer `1` and string `"1"` are accepted on read). |
| `metadata` | Optional object holding `title`, `created`, and `modified` (RFC 3339 timestamps; Turbobook sets `created` if absent and updates `modified` on save), plus optional `ipynb` metadata preserved across `.ipynb` round-trips. |
| `cells` | Ordered array of cell objects. Unknown extra top-level and cell-level fields are preserved on save. |

### Cell fields (`cells[]`)

| Field | Meaning |
| --- | --- |
| `id` | Unique non-empty string (random UUID v4 by default), preserved for the lifetime of the cell. |
| `type` | `"code"` (default when omitted), `"markdown"`, or `"sql"`. |
| `source` | Cell source text (Python code, Markdown, or SQL). |
| `outputs` | Saved output array (always empty for Markdown cells). Output kinds: `stream` (`name`: `"stdout"` or `"stderr"`, `text`), `execute_result` / `display_data` (`text` and MIME `data` map including `text/plain`, `image/png`, `application/vnd.turbobook.table+json`, `application/vnd.turbobook.chart+json`, and `application/vnd.turbobook.widget+json`), and `error` (`ename`, `evalue`, `traceback`, `text`). |
| `meta` | Optional execution, layout, SQL, and provenance metadata (see below). |

### Cell metadata (`cells[].meta`)

| Key | Meaning |
| --- | --- |
| `exec_count` | 1-based execution counter from the last run within the kernel lifetime (reset to `0` on kernel restart). |
| `exec_ms` | Execution duration in milliseconds of the last completed run. |
| `turbobook_source_revision` | Monotonic source revision integer for optimistic concurrency (`>= 1`). |
| `turbobook_result_revision` | Cell source revision that produced the stored `outputs`. |
| `turbobook_result_actor` | Actor object (`{"id": "...", "kind": "terminal" \| "mac" \| "cli" \| "editor"}`) that executed the cell. |
| `connection` | Optional named SQL connection (from `connections.toml` or `local`) for `"sql"` cells. |
| `into` | Optional Python variable name receiving the result of a `"sql"` cell: a pandas or Polars DataFrame when available locally (or a pandas DataFrame on Colab), falling back to a list-based table (`_TableResult`, a `list` of row dicts) locally or a plain `list` of dicts on Colab when pandas is unavailable. |
| `collapsed` | Boolean (`true` when present): cell source is folded in the editor. |
| `output_collapsed` | Boolean (`true` when present): cell output is collapsed in the editor. |
| `ipynb` / `ipynb_cell_type` | Preserved Jupyter cell metadata (including `ipynb_cell_type: "raw"` so nbformat raw cells preserve their cell type on round-trip, and `ipynb.cellView` such as `"form"` for Colab `#@param` form cells). |

Clearing outputs (`cell clear`, `/clear`, or converting a cell to Markdown) removes `outputs`, `exec_count`, `exec_ms`, `turbobook_result_revision`, and `turbobook_result_actor`.

The session saves the notebook before executing a live cell. The metadata field `turbobook_execution_history` identifies private run history on the host. The notebook file contains this identifier and its current cells. The host keeps past source revisions, results and bounded output previews in its private state directory. To display them, run `turbobook run history` in a session.

Saves are written through atomic temporary-file replacement + `fsync`, preserving file permissions.

---

## Jupyter `.ipynb` Import & Multi-Format Export

Turbobook includes an **nbformat v4** bridge plus multi-format export (`py`, `md`, `html`, `ipynb`) in the CLI and inline terminal:

```sh
# Import a Jupyter notebook (.ipynb -> .tb)
turbobook import report.ipynb                    # writes report.tb
turbobook import report.ipynb -o out.tb --force  # custom output path, overwrite if present

# Export a Turbobook notebook (.tb -> .ipynb, .py, .md, or standalone .html)
turbobook export report.tb                                 # writes report.ipynb (nbformat 4.5)
turbobook export report.tb --format py -o report.py        # Python script
turbobook export report.tb --format md -o report.md        # Markdown document
turbobook export report.tb --format html -o report.html    # standalone HTML report
turbobook export report.tb -o report.exported.ipynb        # custom output path (add --force to overwrite an existing file)
```

Inside the interactive terminal, use `/export [path.ipynb] [--force]` or `:export [path.ipynb]` (`:export!` to overwrite).

### What is preserved (and what is not)

- **Cells & IDs:** `code`, `markdown`, and `raw` cells (stored as `markdown` with `meta.ipynb_cell_type = "raw"` and exported back as `"raw"`). Unique `.ipynb` cell IDs are kept; missing or duplicate IDs receive fresh UUIDs.
- **Execution state:** `execution_count` maps to/from `meta.exec_count`.
- **Outputs:** `stream` (`stdout`/`stderr`), `execute_result`, `display_data` (including `text/plain`, base64 `image/png`, and JSON MIME bundles), and `error` (`ename`, `evalue`, `traceback`).
- **Metadata:** Notebook-level (`kernelspec`, `language_info`, custom fields) and cell-level `metadata` objects round-trip under `metadata.ipynb` / `cells[].meta.ipynb`. Default `python3` kernelspec metadata is populated on export if absent.
- **Not preserved on round-trip:** Markdown cell `attachments` and rich output `metadata` (per-output display metadata on `execute_result` / `display_data`) are not preserved across `.ipynb` -> `.tb` -> `.ipynb` conversion. Export to a separate file (e.g. `report.exported.ipynb`) rather than overwriting the original `.ipynb` if you need to retain those fields.
- **Safety:** Both `import` and `export` refuse to overwrite an existing destination file unless `--force` is specified.
