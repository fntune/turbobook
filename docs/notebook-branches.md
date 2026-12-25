# Compare experiments from the same saved inputs

Use the beta.21 Mac app and a matching notebook server for these instructions. No agent is required.

> [!WARNING]
> Use **Close** to keep your branch. In beta.20, an agent can request deletion before your last edit. Approval can still delete the edited branch. Reject these requests. After a crash, restore and back up your work before you delete any branch.

In beta.21, the server checks the branch again when you approve deletion. A change to the session, revision or saved file cancels the old request. Save unsaved changes or resolve pending recovery before you request deletion again. Closing a branch still saves it.

The branch list updates when another client creates or deletes a branch on the same server. To return to a closed parent tab, open the parent file with **⌘O**. The branch stays open.

Choose the values you want to retain after a successful cell run. Turbobook saves these values and the cells through that run. This is a **checkpoint**. Open it in a new tab to test an idea with its own variables and execution history. This is a **notebook branch**.

Use [Explore](agent-workflow.md) for a temporary experiment during an agent turn. Use a branch to keep working across turns, compare alternatives or share the same starting values between experiments.

## Try it with the training example

1. Run `turbobook example checkpoints` in a new directory. Open `checkpoints.tb` in the Mac app.
2. Select the Python cell. Press **⌘⇧P**. Choose **Save Checkpoint After Run…**. Enter `history` and press **Return**. You can enter a name before the cell creates it.
3. Run the cell. Select it again and choose **Fork from Here…**. Choose the saved run, name the branch `Minimum loss` and choose **Fork**.
4. In the new tab, enter the following code in the first editable cell. Run it.

```python
loss = history["val_loss"]
best = 1 + loss.index(min(loss))
(best, min(loss))
```

The result is `(6, 0.34)`. The original notebook has no new cells. The new tab shows the earlier cells and their recorded results as read-only. Turbobook did not run the training cell again.

5. In the original tab, fork the same checkpoint again. Name the second branch `Near minimum`. Try an earlier epoch within 0.05 of the minimum.

```python
loss = history["val_loss"]
next(epoch for epoch, value in enumerate(loss, 1) if value <= min(loss) + 0.05)
```

The result is `5`. If you change `history` in one tab, the other two tabs still have their own values.

## Review and keep code

In the parent, press **⌘⇧P** and select **Compare Branches…**. Choose **Compare** beside the branch. Scroll each column separately. Use the chart and table controls to examine saved results. A large comparison can show an instruction to open the notebook for the full output.

| Action | Key |
| --- | --- |
| Move between rows | **↑** or **↓** |
| Select or clear an editable branch cell | **Space** |
| Preview the selected source | **⌘Return** |
| Insert the reviewed source without running it | **⌘Return** again |
| Close the view | **Esc** |

Only the immediate parent can accept cells. Turbobook appends them in branch order. Python, Markdown and SQL keep their cell types. SQL retains its connection name and result variable. No result, variable, credential or execution record moves to the parent. Use one structure undo to remove the group.

If either notebook changes or its runtime restarts after preview, review the selection again. Check the parent inputs after a restart, even if the source has not changed. Run the inserted cells explicitly to create results in the parent.

Undo and redo preserve newer results on unchanged cells. If you edit the source after insertion, Turbobook refuses to undo the insertion. Select the inserted cells and delete them directly. Undo cannot reverse changes to files or external services.

## Choose when to save

- **Save Checkpoint Now…** uses the most recent successful execution in the current idle runtime. The executed source must still match. Select values from the list or type their names. A value must exist when the server captures it.
- **Save Checkpoint After Run…** saves a new checkpoint after each successful run of the marked cell. To remove the mark, use **Stop saving after runs**. A failed capture leaves the run result intact. Check the error in **Branches and Checkpoints…**.
- **Fork from Here…** uses an existing checkpoint for that cell. A previous run without a checkpoint has no saved inputs. Turbobook cannot recover the previous values from the displayed output.

Deleting a marked cell removes its mark from the list. Undo restores the cell and its mark. If the app stops before you save, restore the notebook to recover marks on unsaved cells.

A branch can have its own checkpoints and child branches. On restart, a branch loads its latest saved inputs, or its starting inputs if it has no later checkpoint. Changes made after the last checkpoint can still appear in saved source and results. Run those cells explicitly if you need their values. Turbobook never replays code to reconstruct a missing value.

If a local branch tab loses its connection, use **Reconnect** after the server opens the same branch again. Turbobook verifies the replacement session and keeps your draft. Reconnect does not start a closed branch. Use **Open** in the parent for a closed branch or a replacement SSH session.

## Choose data and compute

Select up to 32 variable names. The list shows type and size information when available. The server checks the actual contents, available space and data format before saving.

| Value | Storage and limits |
| --- | --- |
| Python numbers, strings and supported collections | JSON, up to 4 MiB per value with depth and item limits |
| Supported NumPy arrays | NPY files without object serialization |
| Supported pandas and Polars frames and Arrow tables | Arrow IPC files. Pandas requires a range index. Install PyArrow on the compute host. |
| SQL query result | Assign a result to a Python variable and select it. The database, connection and transaction stay outside the checkpoint. |

Functions, open handles and GPU models cannot be restored this way. Avoid selecting secrets. The checks for credential names and token patterns cannot identify every secret. Saving values does not copy the Python process, environment or installed packages. This is **selective state transfer**.

Each local branch has its own working directory. A separate interpreter can still use the same files, network, GPU and external databases. Code with an absolute path or a database write can affect other work. The Docker option uses a separate restricted container with no host mounts or network. Its temporary storage can limit a transfer before the project budget is full.

For [SSH](runtime-connections.md), the notebook server retains the branch and saved data on the remote host. Reconnect to retrieve the result of a submitted run. Only one notebook in the family executes a cell at a time. Other runs wait in request order.

With an attached personal Colab runtime, each branch uses a separate kernel on the same runtime. A branch does not allocate another runtime. The saved data can disappear when the runtime stops.

1. Before you disconnect, choose **Download** for each checkpoint you need. Download checkpoints made in a branch from that branch.
2. Close the child branches first. Stop the Colab runtime separately when you finish using it.
3. In the parent, select **Restore on this host** for the closed branch. Restore a nested branch from its immediate parent. The host needs compatible Python packages.
4. Check the variables before you run another cell. A saved loss history lets you identify the best epoch. To resume training, you also need the model weights and any required optimizer state.

On a personal Colab T4, four branches shared one allocation. After the allocation stopped, local Python restored the training history and a ranked SQL result from their downloaded checkpoints. This check covered a planned shutdown. The automated Colab tests use a simulated service.

## Manage storage and agent access

In **Branches and Checkpoints…**, choose **Storage limit…** to set a whole number of MiB. The default is 5 GiB per notebook working directory on the server. The limit counts saved variable data and explicit downloads. Notebook files, recorded outputs and execution history use additional space. Branches that start from the same checkpoint share its saved data.

**Close** stops a branch and retains its file. **Delete** removes it permanently after confirmation. Delete nested branches and their checkpoints first. The server refuses to delete a pinned checkpoint or one that a branch still needs.

An optional [conversation fork](agent-workflow.md#continue-a-conversation-in-a-notebook-branch) copies completed questions and replies. The new conversation starts in Ask with both Turbo settings off. Managed agents need human approval for checkpoint creation and branch actions. A request to keep cells only opens the review. Insertion and execution remain separate decisions.

Select inherited code with a click or the arrow keys. You can share its source with the agent. You cannot edit, run or delete it in the branch. Use the paperclip to attach source. Review the cell numbers and revisions before you send. Use **Ask → Include output…** to share a current result after review. Use **Explore** to inspect a saved variable.

The opt-in usage counts exclude branch sessions and branch runs. See the [CLI and MCP commands](llms.txt).
