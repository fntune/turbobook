# Investigate a result with an agent

A live run starts from a saved notebook cell. The notebook server checks its revision and saves the source before execution. An experiment runs in a separate process. You decide which code to keep.

[Watch the 45-second Mac recording](shared-session.mp4) · [Open the checkpoint example](../examples/checkpoints.tb) · [Connect over SSH](runtime-connections.md)

## Connect the agent

Use the beta.22 CLI and Mac app together. Open **Settings → Connections**. Install an agent on the computer that hosts the notebook. The Mac app detects the following commands in the user’s local bin directory, Homebrew and standard system locations.

| Agent | Command | How to connect |
| --- | --- | --- |
| Codex | `codex` | Use your file-backed Codex sign-in or select **Sign in**. The tested CLI version is 0.174.0. |
| Claude Code | `claude` | Use your Claude Code sign-in or select **Sign in**. |
| Antigravity | `agy` | Use your Google sign-in or select **Sign in**. The tested CLI version is 1.5.30. |
| Grok Build | `grok` | Select **Sign in**. Turbobook keeps Grok in a separate profile to exclude terminal hooks and plugins. |
| [fx](https://fx.sh/) | `fx` | Use **Test connection** to check the protocol and sign-in. Select **Connect** to make fx the default. |

For the first four agents, **Test** sends a short check to the model. It uses no notebook content and can use plan quota. **Set default** selects the agent for new notebooks. You can select a different agent from the name menu in **⌘K** or the blank composer. In an existing conversation, select **+** and choose an agent to start a new conversation. The original conversation keeps its agent. The menu for a remote notebook shows agents detected on the server.

Turbobook runs each of the four command-line agents in a temporary directory. It sends your request and selected context through standard input. For follow-ups it includes up to eight recent question and answer pairs, with a total limit of 32 KiB. The host checks each requested operation against the same approval rules as fx. Explore and Live can use several model requests per question, up to 16 steps. Full charts stay in the notebook session. The model receives text results. You can stop an active request. Turbobook does not alter your terminal settings.

Codex, Claude Code and Antigravity stream answer text in Ask and in the summary after a proposal. During Explore and Live, the host checks each complete operation before it can run. Partial tool arguments and reasoning stay out of the transcript. Grok Build returns completed replies.

Turbobook uses a private Codex profile for each request. It shares the file-backed sign-in and its refresh lock with the regular Codex CLI. For a keyring-only sign-in, sign in with `codex -c 'cli_auth_credentials_store="file"' login`. Turbobook receives Codex answer updates through the app-server protocol over standard input and output. When the model does not identify a final answer, Turbobook shows its last complete answer at the end of the request.

For Antigravity, the app creates a temporary agent with a restricted tool list. It blocks file access, commands, web requests and external MCP calls with [session permissions](https://antigravity.google/docs/permissions/). It uses [streaming standard input and output](https://antigravity.google/docs/cli/headless/) to keep notebook content out of command arguments. The agent CLI can retain its own conversation history.

The app starts fx in a separate working directory with a private settings directory. It uses an existing provider login if the credential store permits it. It does not change terminal settings. The agent and app exchange messages through the [Agent Client Protocol](https://fx.sh/docs/using-fx/acp) (ACP).

You can still configure a custom ACP executable and arguments. Use a trusted adapter. Its own tools and operating system permissions are outside the fx restrictions. Existing conversations keep their adapter. An adapter that cannot load or resume a session needs a fresh session for a follow-up. The saved conversation stays available.

## Ask from a cell or the Agent pane

Press **⌘K** to open a temporary prompt over the notebook. It uses the selection or the current cell. Choose **Ask**, **Explore** or **Live**. Press **⌘Return** to send. To discard the draft, press **Escape** or **⌘K**, or click the notebook outside the prompt. A failed send keeps the draft open.

The agent does not receive cell output by default. In **Ask**, select **Include output…** to review up to 4 KiB of text or table data. You can request the result while it is outside the visible area. Wait for the preview, check it for private values and select **Send**. Remove the preview to exclude it. If the result changes, select it again. Use **Explore** for data that does not fit in the preview.

Use the paperclip to attach source from the current cell, a selection or the notebook. Use **Shift+↑** or **Shift+↓** in notebook mode to select a range. Select an attachment to check the source before you send. Share up to 12 cells and 32 KiB of source. This gives the agent the code even when it cannot open the notebook file.

When the server accepts the question, the prompt closes. **Turbobook Agent** opens the conversation in the side pane. It shows the elapsed time and the current step while the agent prepares an operation, waits for approval or writes a reply. **Stop** beside the message box cancels the request. **Show experiment** opens the experiment history. To continue later, choose the clock button for recent conversations. Use **+** to start a new conversation.

Replies show formatted text as it arrives. Scroll up to read an earlier message. The pane keeps your position while the agent writes. Choose **↓ Latest** in the thread header to follow the reply again. With keyboard focus in the conversation, press **End** for the same action. Code controls appear after the reply ends.

To start without sharing a cell, open the pane with **⌘⌥B**, select **Agent** and type your question. Use **Settings → Appearance → Agent pane** to move the pane to the left. Projects moves to the opposite side. The app remembers this choice.

### Write and review a request on a Mac

The cell prompt and the Agent pane use the same controls. A draft in the pane stays there while you use **⌘K**. When the sidebars leave too little space for the cell prompt, it opens across the workspace. Your sidebar sizes stay the same.

1. Select **Ask**, **Explore** or **Live** above the message. Check the computer, runtime and approval rule below it. Hold the pointer over the rule to read the details. **Explore** and **Live** have separate **Turbo** switches. **Ask** is read-only.
2. Select the agent name to change the agent for a new conversation. To share variable metadata and SQL schemas, select **Context**. In a narrow pane, use the database icon. A check mark shows that sharing is on. In an existing conversation, use the paperclip to attach a cell or the notebook.
3. Type your message. The field grows to six lines and then scrolls. The up arrow becomes active when the message contains text. Select it or press **⌘Return** to send. During a reply, select the square to stop the agent.
4. In **Live**, the curved arrow restores the last notebook change. It cannot reverse external effects of executed code.

The status bar lets you switch between Vim and standard editing. Select **Run** to run the selected cell, **Ask** to open its prompt, or **Commands** to open the command palette. In a narrow window, hold the pointer over a shortcut to see its action.

## Select compute

| Notebook host | Python runtime | How to select it |
| --- | --- | --- |
| This Mac | Local Python | Open a notebook. Select the Python environment in the kernel menu, or start the CLI with `--python /absolute/path/to/python`. |
| This Mac | Docker | Prepare the image below. Select **Local sandbox** in the kernel menu. |
| SSH host | Python on that computer | Enter the SSH destination, executable and notebook path under **Connections**. Select **Test host**, **Test remote fx** and **Open remote notebook**. |
| Mac or SSH host | Google Colab | [Install the Google CLI and sign in](../README.md#connect-to-google-colab) on the host. Attach an existing runtime with the kernel menu. Explore uses a second kernel in the same runtime on a personal CLI connection. |

On a personal Colab connection, both kernels share files, the network and GPU resources. Closing an experiment requests deletion of its kernel. A network interruption can prevent confirmation. Closing the notebook leaves the Colab runtime active. Save your work and stop the runtime separately to end compute use. Other Colab connections have Explore disabled by default.

In beta.7, the Mac app can display Colab PNG charts that contain line breaks in their encoded data. If Colab does not confirm deletion, Turbobook checks the list of kernels on the same runtime. It continues only if the live kernel is present and the experiment kernel is absent. If you see a warning, check the runtime before starting another experiment. You can still inspect the completed experiment in **Agent**.

Open a project, open a file directly or create an untitled notebook. A file without a project uses its containing directory. An untitled notebook uses the session directory and a private working file. Use **Save As** to choose a name. For an SSH notebook, Save As writes to the host. Export writes to the Mac.

Start Docker or OrbStack. From the source checkout, run the following commands to use the container shown in the recording. If you extracted the beta CLI archive, run `docker build -t turbobook/runtime:python3.12 - < Dockerfile.runtime` in the extracted directory instead of the first command.

```sh
docker build -t turbobook/runtime:python3.12 -f runtime/Dockerfile runtime
turbobook example checkpoints
turbobook session start checkpoints.tb --sandbox
```

The restricted container runs without root access, host folder mounts or an external network. The notebook file stays on the host. Separate Python processes inside the same container share its temporary files and resource limits. For local Python outside Docker, the experiment can access files, network services and GPU resources available to that account. A separate Python process protects the original Python variables. It does not prevent external effects.

## Compare points on a chart

In the Mac app, run a cell or an Explore experiment that uses Matplotlib. Use one set of linear axes. Draw each series with a solid line, give it a name with `label=` and use the same evenly spaced numeric x values for each series. Mark one sample with a full-height `axvline` in solid or dashed style. Use `scatter` with one point at the exact x and y values of a sample to mark a specific series. Use one marker per chart. Use `plt.show()` to display the figure.

- Hover to read the nearest sample. Click to select the first column. Shift-click to set the second column. The chart selects the marked sample first. A vertical marker stays at its sample when you select another point.
- Click the plot or use **Tab** to focus it. Use **←** or **→** to move one sample. Use **Home** or **End** to select a visible endpoint. Hold **Shift** with these keys to change only the comparison point.
- Select a series name to hide or show its line. One line always stays visible.
- Move the pointer over the chart or focus it to show the controls. Select **+** to zoom around the selected sample. The arrow buttons pan across the data. **−** expands the range. **Reset chart** restores the initial view.
- Use **Open original PNG** to inspect, copy or save the original image.

Each chart has its own controls. They work after the kernel stops. They do not run Python, change the file or create a new result. To keep an experiment, review its proposed source and run the saved cell.

An interactive chart stays visible when a later experiment returns text. The time beside **Show experiment** is the duration of the latest experiment. It excludes the model response and your approval time. Expand the row to read the source and results. A pandas table includes named and non-default index columns. In a table, hover over a rounded number to see the captured value. Sorting and CSV export use the captured values. You can filter by the displayed or captured number.

On a Mac, the first local Explore runtime in each notebook session prepares a list of fonts even if you do not plot data. Each new runtime receives a private copy. Matplotlib uses its bundled fonts and standard system font directories. You may need to register fonts from your home directory or a macOS profile in your plotting code. This change does not apply to Colab or Linux containers.

From beta.8, saved figures can include both a PNG and the numeric samples, labels and marker. These values travel with the notebook when you share it. A managed agent receives text results and standard JSON. It does not receive the chart attachment or PNG through its result preview.

The interactive view supports 1–8 lines, 2–4,096 samples per line, up to 16,384 values in total and a 512 KiB chart payload. Complex figures, unsupported scales and older image-only results use the original image. To add interactivity to an older plot, run just the plotting cell after you load its data. A PNG alone cannot recover the exact values.

## Use the checkpoint example

Open the file in the Mac app. If you use local Python, install Matplotlib in that environment. Run the cell that defines `history`. Press **⌘K** in that cell. Select **Explore** and send the following question.

> Which checkpoint should I keep? Use history. Plot training and validation loss, mark the best epoch and propose one short cell for the chart. No retraining.

Review each import and the experiment code. Select **Allow once** if the request matches the task. Select **Show experiment** to inspect the source and output. Validation loss falls to **0.34 at epoch 6**. It rises to 0.58 at epoch 10 while training loss falls from 0.23 to 0.11. Keep checkpoint 6.

- **Add cells** saves the proposed source. New cells have no live output.
- **Add & Run** saves the approved revision and runs it. This creates live output.
- **Reject** dismisses the request without executing it.

Continue the conversation in **Agent**. An experiment chart under a reply is evidence from that experiment. The chart under the saved code cell comes from its live run. Saving a notebook does not add the experiment history to the file. The 45-second demo uses window captures from a real Claude Code session in beta.6. It shortens the waits for model replies and enlarges the review controls.

## Continue a conversation in a notebook branch

Open a branch tab. In **Agent**, select the original conversation in the project. Select **Fork conversation…** below a completed reply. The dialog identifies the agent that receives the text. If the connection changes, check both agent names before you confirm. For an agent that supports several providers, check its active provider settings. This creates a separate conversation with the completed questions and replies through that reply. This is a **conversation fork**.

The first message you send shares the copied text with the selected agent. Check for private data in the text. The app does not copy attachments, tool calls, session IDs, permissions or approvals. The branch starts in **Ask** with both Turbo settings off. Changes to the mode and Turbo settings in this tab apply only to this tab.

## Control agent access

The default mode is **Ask**. The app remembers the selected mode and both Turbo settings for the project, server and compute connection. Each Turbo setting starts off. Changing a setting applies to the next request.

| Mode | Without Turbo | With Turbo |
| --- | --- | --- |
| Ask | Explain the context you share. No notebook tools are available. | Unavailable. |
| Explore | Review previews, requested variables and experiment code before use. | Permit previews, selected imports and experiments automatically. Notebook changes still require a decision. |
| Live | Review notebook additions, edits and run requests. | Apply and save changes automatically. Run saved cells when requested. |

In Explore and Live, each request to create a checkpoint or work on a branch needs your approval, even with Turbo on. Review the variable names, branch or cell IDs before you accept. Choose **Reject** to cancel. **Delete branch** closes the branch and permanently deletes it.

For a comparison or a cell preview, supply the ID of a direct child. Only you receive the comparison, source and review token. **Preview cells** opens a review. To add the selected source to the parent, confirm the insertion separately. The new cells do not run. The agent stays in the original session and receives only the decision.

**Stop** cancels the agent request. The conversation keeps a link to each accepted run, including queued cells. A link alone does not confirm that a run finished. **Undo** restores the last notebook structure change, including a group of proposed cells. Check for later edits by other clients before using it. Save the restored notebook to update its file. Undo cannot reverse a file write, network request, database change or other external effect. Restart the kernel if you need to clear live variables.

The agent receives the prompt, selected source or attachments, permitted metadata, requested previews and experiment results. Review the content before sharing it. Experiment output can contain sensitive values. Automatic checks exclude common credential names and token patterns. They cannot identify every secret. The optional runtime context includes variable metadata and SQL schema summaries. It omits variable previews.

## Managed tools

Turbobook checks the current agent turn and session on each call. It exposes the following operations through the [Model Context Protocol](https://fx.sh/docs/capabilities/mcp/protocol) (MCP). The managed fx configuration denies other tools. The [external MCP server](llms.txt) is a separate interface for trusted clients.

| Operation | Inputs and effect |
| --- | --- |
| `list_branches` | Return the current branch ID, name and count of inherited cells. |
| `list_checkpoints` | Return checkpoint IDs, variable names, sizes and availability for this branch only. |
| `create_checkpoint` | Request a checkpoint for 1 to 32 variable names in `names`. |
| `create_branch` | Request a new branch with the specified `name` from this branch’s `checkpoint` ID. |
| `compare_branches` | Request a comparison with the direct child identified by `branch`. |
| `keep_cells` | Request a preview of 1 to 32 cell IDs in `cells` from the child identified by `branch`. |
| `close_branch` | Request that the user stop the direct child identified by `branch`. |
| `delete_branch` | Request permanent deletion of the direct child identified by `branch`. Only the user can confirm deletion. |
| `inspect_runtime` | Return up to 200 variable names, types, shapes, available sizes and supported operations. No values. |
| `schema` | Return table and column information for the named SQL connection. Use the cached schema when available. |
| `inspect_variable` | Request a limited preview or column list for one name. |
| `create_exploration` | Start a new Python interpreter at the current compute location. Return its ID. |
| `import_variables` | Copy 1 to 32 supported names into the specified interpreter. Report skipped names. |
| `run_experiment` | Run Python in that interpreter. Return the result or error. The time limit for a local experiment is 120 seconds. |
| `propose_cells` | Submit 1 to 32 ordered cells. Supply a cell ID and revision for an edit. In Live, request execution with `run=true`. |
| `close_exploration` | Release that interpreter and its data. The host also closes remaining experiments when a turn ends. |

Use a unique `request_id` for each preview, import, experiment or proposal, including branch and checkpoint requests. Reuse it for a retry of the same request. A retry returns the original decision without repeating the action. An open request expires in 30 minutes. A change to the reviewed notebook or runtime state invalidates it.

Supported inputs include plain Python data, bounded numeric NumPy arrays and supported pandas and Polars tables. Install PyArrow for table transfers. The maximum encoded size is 4 MiB per value and 6 MiB per transfer. The runtime checks the data before copying it. It skips custom objects, GPU models and unsupported columns. It never runs a training cell to reconstruct a value. This is **selective state transfer**.

The runtime protocol defines structured inspection, import, start and close operations. The worker routes experiment execution separately from live cell execution. A new language runtime must implement these operations and report the types it can copy. The current implementation supports Python and SQL schema inspection.

## Check history and stop sessions

The host keeps the exact executed source, revision, actor, duration, outcome and bounded output previews in private history. An edit or deletion leaves the executed source in that history. Shared notebook files contain current cells, their output and a history identifier. A save conflict or stale revision prevents execution. Run the current revision after review, or cancel the queued run.

```sh
turbobook --notebook checkpoints.tb run history
turbobook --notebook checkpoints.tb review
turbobook --notebook checkpoints.tb session stop
```

A hosted agent keeps the session running when the editor disconnects. Stop the session on its host when you finish. The agent can continue while the Mac is disconnected from a remote server. A host shutdown or an idle timeout on a compute provider can still end a session.

[Optional PostHog analytics](analytics.md) count notebook sessions and successful live cell executions. They exclude experiments, data copies, prompts and code.

If the fx connection test requests a new Google sign-in, run `fx login google` on the notebook host. Then test the connection again. The app does not show the raw provider error because it can contain private data.

## Verify a build

Build the CLI first with `cargo build --locked`. Run the Python tests with Python 3.12 or later and the dependencies in [CI](../.github/workflows/ci.yml). The Docker tests require the image above. The model tests send synthetic training data to your signed-in provider and can use plan quota. Choose one agent per test. Change `codex` to `claude` or `grok` for the other agents.

```sh
python3 -m pytest tests/guided_test.py tests/session_test.py tests/colab_e2e_test.py
TB_TEST_DOCKER=1 python3 -m pytest runtime/tests/test_exploration.py
cargo test --locked --test fx_acceptance checkpoint_in_an_isolated_kernel -- --ignored
TURBOBOOK_TEST_CLI=codex cargo test --locked --test fx_acceptance cli_checkpoint -- --ignored
cargo test --locked --test branch_conversation
TURBOBOOK_TEST_CLI=codex cargo test --locked --test branch_conversation signed_in_agent_reads_forked_context -- --ignored
python3 scripts/test-ssh-host.py
```

The signed-in conversation test sends two synthetic questions in Ask mode. Choose `codex`, `claude`, `agy` or `fx`. The host reads a restored score and attaches it to the second question. The test checks that the agent receives the earlier trial label, the score and a separate session.

For the signed Mac and Linux test, pass `--signed-mac-app /path/to/Turbobook.app` and `--linux-package /path/to/turbobook.tar.gz` to the SSH test. It uses a Linux ARM64 container, OpenSSH and a test agent. It checks an authorized experiment across a disconnect and counts completions after reconnect.

Real Colab verification requires a signed-in host and an explicitly selected test runtime. In an isolated test session, confirm that a second Jupyter kernel uses the same runtime. Check imports, interruption, disconnect and removal of that kernel. Confirm that the original variables and runtime still exist. Do not request a new VM as a fallback.
