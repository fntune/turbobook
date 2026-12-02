# Turbobook Session for VS Code

Open a live Turbobook session in the VS Code notebook editor. The editor shows the session's code cells, saved output counts, and previews of new results. Each run uses the existing Python interpreter, cell ID, and source revision. The tab reads a virtual document. Save the `.tb` file in Turbobook.

## Install the extension

Build the extension package from this directory. Then install it in VS Code.

```sh
pnpm install --frozen-lockfile
pnpm build
pnpm dlx @vscode/vsce package --no-dependencies --out turbobook-session.vsix
code --install-extension ./turbobook-session.vsix
```

Set **Turbobook: Executable** to the installed CLI path if VS Code cannot find `turbobook` on its search path. The Mac app also includes the CLI at `Turbobook.app/Contents/Helpers/turbobook`.

## Open a notebook

1. Install the Turbobook CLI. Open a saved `.tb` file in the Mac app, or start its session with `turbobook session start /absolute/path/analysis.tb --metadata`.
2. Run **Turbobook: Open Live Notebook** from the VS Code command palette and select the file.
3. Select **Turbobook Session** if VS Code asks for a kernel.
4. Use the run button on an existing cell. **Turbobook: Refresh Live Notebook** reads the latest shared cells and output counts. If a cell changed, refresh and review its new source before running it.

The view supports one cell per run. It previews up to eight outputs for that run. Large results show a text preview and the run ID. Open the results in Turbobook for the full output. Edit the notebook, save it, or manage the run queue in Turbobook. If the selected session ends, open the notebook again to connect to its new session.

The extension uses the [VS Code Notebook API](https://code.visualstudio.com/api/extension-guides/notebook) and the [VS Code FileSystemProvider API](https://code.visualstudio.com/api/references/vscode-api#FileSystemProvider).

## Verify in a VS Code Extension Development Host

The smoke test needs a saved `.tb` notebook with a live session. Run `x = 41` in that session. Add an unrun cell with the two lines `x += 1` and `x`. Use `turbobook --notebook /absolute/path/analysis.tb session status --metadata` to get that cell's ID.

```sh
TURBOBOOK_TEST_BINARY=/absolute/path/turbobook \
TURBOBOOK_TEST_NOTEBOOK=/absolute/path/analysis.tb \
TURBOBOOK_TEST_CELL_ID=replace-with-cell-id \
TURBOBOOK_TEST_PROOF=/absolute/path/vscode-proof.json \
code --user-data-dir "$(mktemp -d)" --disable-extensions \
  --extensionDevelopmentPath="$PWD" --extensionTestsPath="$PWD/dist/smoke.js"
```

Run this command from `integrations/vscode` after the build. The test uses the native VS Code run command and checks the displayed value, the shared run record, and the original file bytes.
