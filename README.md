# Turbobook

**One live Python kernel for your notebook, terminal, and coding agent.**

Open a Jupyter notebook, run the expensive cells once, and ask your agent a follow-up question. It can use the variables already in memory and add the answer as a cell you can read, edit, and run again.

[Try the example](#try-it-with-a-coding-agent) · [Mac app](#mac-app) · [Agent guide](docs/llms.txt) · [Keyboard shortcuts](docs/keys.md) · [Releases](https://github.com/fntune/turbobook/releases)

![A latency report in Turbobook with Python code, Markdown, results, and execution times in the terminal](docs/hero.svg)

## Try it with a coding agent

**What fraction of requests took more than twice the median time?** You can answer this with the three cells in the sample notebook and one new cell from your agent.

### 1. Install the terminal app

Use Python 3.12 or later on an Apple Silicon Mac or on Linux (x86-64 or ARM64). You can use your existing virtual environment. The installer downloads the [v0.2.0 binary](https://github.com/fntune/turbobook/releases/tag/v0.2.0).

```sh
curl -fsSL https://raw.githubusercontent.com/fntune/turbobook/v0.2.0/scripts/install.sh |
  sh -s -- --version v0.2.0
export PATH="$HOME/.local/bin:$PATH"
turbobook --version
```

### 2. Open the sample

The installer installs the terminal app. Download the [sample notebook](examples/demo.tb) into a new directory.

```sh
mkdir turbobook-demo && cd turbobook-demo &&
  curl -fsSLo demo.tb https://raw.githubusercontent.com/fntune/turbobook/v0.2.0/examples/demo.tb &&
  turbobook demo.tb
```

Type `/all` and press Enter. The median is **13 ms**. Two requests took more than 26 ms, one at **42 ms** and one at **90 ms**. Leave the notebook open.

### 3. Add one cell from a second terminal

Open a second terminal in `turbobook-demo`. Give a trusted coding agent the [agent guide](docs/llms.txt) and this instruction.

> Use the open demo.tb session. Add and run one Python cell that calculates the percentage of slow requests. Use the existing slow and latencies_ms variables. Do not rerun the other cells.

You can try the same workflow without an agent account. Run this command instead of sending the prompt.

```sh
printf '%s\n' 'round(100 * len(slow) / len(latencies_ms), 1)' |
  "$HOME/.local/bin/turbobook" --notebook demo.tb --actor agent cell add \
    --stdin --run --request-id percentage-1
```

The fourth cell returns **20.0**. Both terminals used the same Python process. Press Esc in the notebook, type `:w`, and press Enter to save the calculation with the result.

## Work in your editor

| Task | How to do it |
| --- | --- |
| Open a Jupyter notebook | Run `turbobook report.ipynb`. You can also open a native [`.tb` notebook](docs/format.md). |
| Stay in the terminal | Press Ctrl+J to run a cell. Use Esc for Vim motions and Ctrl+G for the notebook overview. Completed cells remain in terminal scrollback. |
| Inspect a running session | Run `turbobook --notebook demo.tb vars` from the sample directory. |
| Use an MCP client | [Connect an agent](docs/llms.txt) with a scope file. The Model Context Protocol server exposes 26 tools for notebook cells, execution, variables, and SQL. |
| Run cells from your editor | See the [VS Code](integrations/vscode/README.md) and [Zed](integrations/zed/README.md) instructions. |
| Share a report | Run `turbobook export demo.tb --format html -o report.html` after saving. |

Only connect agents you trust. In v0.2.0, agents can execute Python in your live session. Even scratch code can change variables or files. Check the [privacy guide](docs/privacy.md) before sharing notebook content.

## Mac app

The [native Mac app](docs/native-notebook.md) lets you inspect variables, view plots and tables, and open the same notebook alongside the terminal. The v0.2.0 Mac download has an ad hoc signature. Gatekeeper can block it. To build locally on Apple Silicon, install Rust and Xcode and run these commands.

```sh
git clone https://github.com/fntune/turbobook.git
cd turbobook
./scripts/bundle-mac.sh
open desktop/target/bundle/Turbobook.app
```

To build only the terminal app from the repository, run `cargo build --release --locked`. The executable is `target/release/turbobook`.

[Get help](docs/support.md) · [Report a security issue](SECURITY.md) · [Contribute](CONTRIBUTING.md) · [MIT license](LICENSE)
