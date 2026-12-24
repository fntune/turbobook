# Turbobook Live Notebook for VS Code

Open a live Turbobook session in the VS Code notebook editor. The read-only tab shows the session's code and previews of its saved results. Run an existing cell to use the Python interpreter already open in Turbobook. Edit, add, or save cells in Turbobook.

## Install the extension

Build the extension package from this directory. Then install it in VS Code.

```sh
pnpm install --frozen-lockfile
pnpm build
pnpm dlx @vscode/vsce package --no-dependencies --out turbobook-session.vsix
code --install-extension ./turbobook-session.vsix
```

Set **Turbobook: Executable** to the installed CLI path when both terminal editors are installed or VS Code cannot find the Rust CLI. The Mac app also includes the CLI at `Turbobook.app/Contents/Helpers/turbobook`.

## Open a notebook

1. Install the current Turbobook CLI. Open a saved `.tb` file in the current Mac app, or start its session with `turbobook session start /absolute/path/analysis.tb --metadata`.
2. Run **Turbobook: Open Live Notebook** from the VS Code command palette and select the file.
3. Select **Turbobook Live Notebook** if VS Code asks for a kernel.
4. Use the run button on an existing cell. If its code changed, select **Refresh** in the notification. The original tab updates. Review the new code before you run it. To refresh the active tab at any time, use **Turbobook: Refresh Live Notebook**.

The VS Code tab is read-only. When you run a cell, the notebook server saves the current notebook before it runs the selected revision. This can also save other edits in the session. If the save fails or the selected revision changes, execution stops.

The view supports one cell per run. It shows up to eight outputs per cell and 64 saved outputs across the notebook. Large results show a short text preview when available. Open the notebook in Turbobook to see complete results. If the Python session ends, use **Turbobook: Open Live Notebook** again to connect to a new session.

The extension uses the [VS Code Notebook API](https://code.visualstudio.com/api/extension-guides/notebook) and the [VS Code FileSystemProvider API](https://code.visualstudio.com/api/references/vscode-api#FileSystemProvider).

## Verify in a VS Code Extension Development Host

Build the Turbobook CLI and make the VS Code `code` and Python `python` commands available. Run this check from `integrations/vscode`.

```sh
pnpm run build
pnpm run smoke
```

The smoke test uses a temporary VS Code profile and notebook. It checks the preview from disk, the native Run command, stale code rejection, overlapping refresh requests, and isolation after a Python session restart. Set `TURBOBOOK_TEST_BINARY` to use a different CLI binary or `TURBOBOOK_TEST_PROOF` to keep the JSON result.

To test the notification, set `TURBOBOOK_TEST_INTERACTIVE_REFRESH=1`. When a second notebook opens, click **Refresh** in the error notification.
