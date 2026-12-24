# Mac App Store listing draft

| Field | Proposed value |
| --- | --- |
| Name | Turbobook |
| Subtitle | Python notebooks for Mac |
| Category | Developer Tools |
| Primary language | English (U.S.) |
| Bundle ID | `com.fntune.turbobook` |
| SKU | `TURBOBOOK-MAC` |
| Keywords | jupyter,ipynb,data,analysis,statistics,science,code,editor,markdown,vim,learning |
| Release | Manual after approval |
| Marketing URL | https://github.com/fntune/turbobook |

## Promotional text

Open a Jupyter notebook on your Mac. Run Python, inspect the results, and save the reasoning behind each decision. Python is included.

## Description

Which requests took more than twice the median time? Which training checkpoint gave the best validation result?

Turbobook lets you answer questions like these in a native Mac notebook. Start with a few lines of Python or open a Jupyter notebook you already have. Run a cell, inspect its output, and use the same variables in the next calculation.

- Work with Python, Markdown, and saved results in one document.
- Move through cells with the keyboard and edit code with Vim controls.
- Run a single cell or the full notebook.
- Save your work as a Turbobook or Jupyter notebook and open it again later.

Local notebooks work without an account. Turbobook includes Python and its standard library. Notebooks that import other packages may need another runtime.

## TestFlight description

Test the native Mac notebook editor with Python included. Try a new notebook and a copy of an existing Jupyter notebook. Report problems with saving, execution, or restored output. Remove private notebook content and credentials from feedback.

## What to test

Open a copy of an existing notebook from Finder. Run its cells with the Python menu. Save, quit, and reopen the notebook. Confirm that the saved results match. Then create a new notebook, enter a Python expression, and press Command-Return. Include the macOS version and file type in any report.

## Review notes

Local notebook editing and execution require no sign-in. The app includes a Python interpreter and a local session helper. Both inherit the app sandbox. Users write or open notebook source and can inspect and change it. The app saves the source before executing a live cell.

Open a new notebook, click the first code cell and enter the following code.

```python
import statistics
samples = [12, 15, 11, 42, 13, 14, 12, 90, 13, 12]
statistics.median(samples)
```

Press Command-Return. The result is 13.0. In a new cell, run `[ms for ms in samples if ms > 26]`. The result is `[42, 90]`. Save the notebook, quit, and reopen it to inspect the saved output. Optional agent and remote connections can require separate provider credentials.

## Before entering the listing

Use the [support page](https://github.com/fntune/turbobook/blob/docs/shared-python-session/docs/support.md) and [privacy page](https://github.com/fntune/turbobook/blob/docs/shared-python-session/docs/privacy.md) as drafts. Verify the final public pages, a support contact, and the Store build's data practices before entering permanent URLs. Confirm the copyright holder, review contact, age rating, pricing, territories, and export answers in App Store Connect. No account declarations are implied by this draft.
