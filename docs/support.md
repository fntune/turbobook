# Turbobook support

Start with the [working example](../README.md#try-it-with-a-coding-agent), [keyboard shortcuts](keys.md), or [agent guide](llms.txt).

## Common problems

- If the terminal cannot find the command, run `"$HOME/.local/bin/turbobook" --version`. Add that directory to your shell's search path.
- If Python does not start in the terminal app, check `python3 --version`. Use Python 3.12 or later. Activate the intended virtual environment before opening the notebook.
- If an agent cannot see your variables, leave the notebook open. Run `turbobook session list` locally. Check that the agent uses the same notebook path and that you ran the cells which define the variables.
- If macOS blocks the v0.2.0 app, follow the [local build instructions](../README.md#mac-app).

## Contact

[Search existing reports](https://github.com/fntune/turbobook/issues) or [open a support issue](https://github.com/fntune/turbobook/issues/new). Include the app version, operating system, steps to reproduce, and expected and actual results. Use sample data. Remove private file paths, personal data, credentials, and notebook outputs. Issues are public.

For a security concern, use the [private reporting instructions](../SECURITY.md).
