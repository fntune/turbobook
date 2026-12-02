# Agent reply recovery checks

## On a Mac that is in use

Run the following from the repository root. These checks start the real agent fixture and write real thread history in temporary directories. GPUI supplies test windows and a test clipboard in memory. The checks run without activating an app, sending system keyboard input, or taking screenshots. This is headless testing.

```sh
cargo test --locked --manifest-path desktop/Cargo.toml reopen_displays_recovery
cargo test --locked --manifest-path desktop/Cargo.toml quit_keeps_the_last_project_window
```

## On a dedicated Mac test desktop

The signed-package test activates Turbobook, operates native menus, sends keystrokes and takes screenshots. The double-failure case also exercises the system clipboard. Use an isolated graphical session or a Mac reserved for testing. Pass `--use-foreground` to enable these actions. The Python process needs Accessibility and Screen Recording access. Install Tesseract to read the reply from screenshots.

```sh
package=/absolute/path/to/Turbobook.app
evidence=/absolute/path/to/new-evidence-directory
uv run --no-project \
  --with pyobjc-framework-Cocoa --with pyobjc-framework-Quartz \
  --with pyobjc-framework-ApplicationServices \
  python scripts/desktop/reply_recovery.py "$package" "$evidence/history" --use-foreground
uv run --no-project \
  --with pyobjc-framework-Cocoa --with pyobjc-framework-Quartz \
  --with pyobjc-framework-ApplicationServices \
  python scripts/desktop/reply_recovery.py "$package" "$evidence/both" --double-failure --use-foreground
```

The script creates separate local projects, application state, and Python sessions. A local test adapter uses the Agent Client Protocol (ACP) to run one notebook cell and return a fixed reply. The script removes write access from ordinary thread history before the adapter sends the reply.

The first check closes and reopens the tested project while a different project remains open. It then closes the last app window, starts the package again, and checks the reply while thread history is still read-only. After it restores write access, it starts the package again and checks that ordinary history contains the same reply, status, activity, and run receipt.

The second check also removes write access from reply recovery. It uses the native app termination request and the last-window close action to verify that the app keeps the project open. It checks that **Copy Reply** copies the exact reply. It restores write access to reply recovery and uses **Retry Save** before the restart checks.

Each check records the package hashes, screenshots, recognized transcript text, and the final thread. Each requires one prompt and one Python execution.
