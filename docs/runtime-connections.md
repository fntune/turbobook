# Runtime connections

A remote notebook keeps its file, Python process, and agent on one host. Turbobook connects to that host with your OpenSSH account. It uses the existing SSH service and does not open a Turbobook network port.

## Connect to a host

1. Install the Turbobook CLI on the host. Use the same release as the Mac app. Note the absolute path to the executable.
2. Connect once with OpenSSH to verify the host key and your login. You can use a host alias from the Mac's SSH configuration. A Tailscale address or MagicDNS name works when it accepts SSH.
3. Open **Settings → Connections**. Enter the SSH destination and the absolute path to the Turbobook executable on the host. Test the connection.
4. Open an absolute notebook path on that host. Leave the notebook path blank to start an untitled notebook.

The host session continues after you close the Mac. When you reopen the workspace, Turbobook uses the saved host and session ID. An open agent request keeps its state on the host. You can answer a pending approval after reconnecting. Stop the session on the host when you no longer need it.

Save and Save As write to the host. Save As accepts an absolute path ending in `.tb` or `.ipynb`. Export writes a copy to the Mac.

## Choose an agent on the host

Open **⌘K** or **Agent → +**. The menu shows the agents the host detected when it opened the project. Install and sign in to the command on the host. For Codex, run `codex login`. For Claude Code, run `claude auth login`. For Antigravity, run `agy login`. For Grok Build, use a private profile on the host. The following commands use the default state directory.

```sh
profile="$HOME/.turbobook/grok"
mkdir -p -m 700 "$profile"
HOME="$profile" GROK_HOME="$profile/.grok" grok login --device-auth
```

If the host has a custom Turbobook state directory, set the profile to its `grok` subdirectory. Reopen the project after installing an agent.

## Sign in to fx on the host

Install fx on the host and sign in there. Turbobook uses a private fx profile to restrict its tools. This profile is at `~/.turbobook/fx` unless the server uses a different Turbobook state directory.

Select **Sign in on host** in Connections. Turbobook opens the host sign-in in Terminal. Finish the provider sign-in, then select **Test remote fx**.

You can also sign in from a shell on the host. Run the following command with your preferred provider.

```sh
FX_HOME="$HOME/.turbobook/fx" fx login codex
```

The managed profile holds its own settings. Sign-in credentials stay on the host. An existing login can be available through the host's credential store. Sign in to the managed profile if the connection test reports that credentials are missing.

## Open Explore on Colab

Explore starts a separate Jupyter kernel inside the attached Colab runtime. Turbobook waits for the kernel to start and for the connection to open. If the previous kernel is still starting or closing, wait for that operation to finish before you start another.

If you end the turn or disconnect during startup, Turbobook waits for the kernel ID and uses it to close the temporary kernel. It keeps the live notebook kernel and the Colab runtime. If Colab loses the startup reply before it sends a kernel ID, check the runtime before you reconnect and open Explore again.

## Verify SSH reconnect

Run `python3 scripts/test-ssh-host.py` on a Mac with Python 3.12 or later and OpenSSH. The test creates a temporary SSH server on the loopback address and uses test keys. It verifies saved-cell execution, session cursor replay, and a pending agent request after disconnect. The agent in this test is a fixture. It uses no model account.

To test a packaged Linux ARM64 server from a Mac with Docker, run `python3 scripts/test-ssh-host.py --linux-package /path/to/package.tar.gz --linux-image IMAGE`. The image must include OpenSSH server and Python 3.12 or later. The test uses a temporary loopback port and project directory.
