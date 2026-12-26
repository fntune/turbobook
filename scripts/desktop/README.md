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

## Keyboard tests and continuous scrolling on macOS

Use a new file in a test project. The generator writes saved outputs. It does not run Python cells in Turbobook.

```sh
uv run --no-project --with numpy --with matplotlib python scripts/desktop/scroll_fixture.py "$TMPDIR/scroll-test.tb" --live --blocks 500
cargo test --locked --manifest-path desktop/Cargo.toml resizing_a_visible_preceding_cell
cargo build --release --locked --manifest-path desktop/Cargo.toml --features scroll-benchmark
```

The file contains 10,004 cells. The first four cells print a log, return 6, return 55 and raise a test error. Run only these cells. The next 10,000 cells contain saved data. Run the first cell manually in the benchmark build. It starts 25 seconds of vertical movement at 3,200 points per second. The test changes the list offset and updates the notebook view on each GPUI frame callback. This measures continuous rendering with a live kernel. It excludes physical trackpad input. Normal builds omit the benchmark.

Use Instruments with the Game Performance Overview template on the desktop process. Record the rate for the GPUIView Metal layer during the movement. Weight each rate by its sample duration. GPUI callback counts measure scheduled work. Use the Metal layer rate to report presented frames.

In the normal build, run the first cell with Shift+Return and wait for selection to advance. Press i. Check the top of the active gutter through completion. Repeat with an expanded log. Inspect live output with Command+Option+Return and return with Escape. Select the last saved cell with G, fold its source with zc and open its chart and table with Space.

## Scrolling while the Agent pane updates

Use a new path for each fixture. Each file starts with one type of saved result and has 10,001 cells. Open the file at the top. Leave the cells unexecuted.

```sh
python3 scripts/desktop/scroll_fixture.py code.tb --workload code
python3 scripts/desktop/scroll_fixture.py tables.tb --workload tables
python3 scripts/desktop/scroll_fixture.py charts.tb --workload charts
```

The code fixture includes 96 saved logs of 2,048 lines. The tables fixture includes 384 tables of 100 rows and 32 columns. The charts fixture includes 96 native charts and their PNG fallbacks. The remaining cells contain short code samples.

Build the optional Mac diagnostic executable from the repository root.

```sh
cargo build --locked --release --manifest-path desktop/Cargo.toml --features agent-benchmark
```

Use this executable in a test bundle with the matching CLI. Keep one notebook window open. Use the same notebook, window size and prompt for each comparison. Use a notebook with at least 1,200 points of scroll range. The diagnostic moves the same list as a wheel event. Each round trip covers 1,200 points down and back. For earlier tests, `TURBOBOOK_AGENT_BENCHMARK=scroll` starts five trips immediately at the first reply text. For a stationary control, use `TURBOBOOK_AGENT_BENCHMARK=still`.

For a full ten seconds of focused scrolling, use `TURBOBOOK_AGENT_BENCHMARK=foreground-scroll`. This diagnostic requests focus once at the first text update. It starts scrolling, allows one second for motion to begin, measures ten seconds, and continues scrolling for one more second. Keep the window in front until the motion stops. The app records changes in focus even between frames. It does not request focus again.

Use `--strict` for foreground comparisons. The analyzer requires an active window throughout the interval. Actual list motion and new reply text must start before the interval and continue past its end. A gap longer than one second in either also invalidates the trial. The analyzer measures the whole gap between updates, even when one update falls outside the interval. Keep failed trials separate. Do not estimate a ten-second rate from a shorter period of focus.

Keep trace file writes out of the timed interval. In one table profile, 669 of 6,675 main-thread samples were in writes. Another 114 were waiting for the diagnostic output lock. The following macOS example sends standard error to a separate process through a private pipe. That process keeps up to 16 MiB of timing records in memory until the app closes. This is buffered recording. Set `bundle` and `notebook` to the full paths of the installed diagnostic app and the test notebook.

```sh
run=$(mktemp -d)
mkfifo -m 600 "$run/frames.pipe"
python3 scripts/desktop/record_frames.py "$run/frames.pipe" "$run/frames.log" --marker "$run/start" &
recorder=$!
open -n -a "$bundle" --env TURBOBOOK_AGENT_BENCHMARK=foreground-scroll \
  --stderr "$run/frames.pipe" --args "$notebook"
```

For a test with extra CPU work, start the workers as described below before sending the prompt. Send one long Ask prompt. After the reply finishes, quit the test app. Let the recorder close the file before analysis. Use the maximum refresh rate of the display. For a 120 Hz display, run these commands in the same terminal.

```sh
wait "$recorder"
python3 scripts/desktop/frames.py "$run/frames.log" --hz 120 --strict
```

Keep the display setting, notebook, pane width and prompt fixed. Leave `TURBOBOOK_FRAME_SOURCE` unset to test the current renderer. On macOS 14 and later, set `TURBOBOOK_FRAME_SOURCE=post-submit` to request the next Metal surface after submission as in beta.21. Use `TURBOBOOK_FRAME_SOURCE=ca` to acquire each surface on the main thread as in beta.18. Use `TURBOBOOK_FRAME_SOURCE=appkit` for the earlier AppKit transaction path. Test each method more than once. Only diagnostic builds accept this override.

To repeat a CPU load on macOS, start the following command after the recorder creates the start file and before you send the request. The recorder writes only the measurement start signal to that file. Choose a worker count at or below the logical CPU count. Ten workers can occupy ten cores. Use a separate directory for each run.

```sh
python3 scripts/desktop/frame_load.py "$run/start" --workers 10 > "$run/load.json" &
```

Each worker compresses a fixed block of bytes. All workers stop after the ten-second scroll interval. The tool rejects an inactive window or an old start marker. It reports the delay until all workers started, total CPU seconds and elapsed time. Keep these values with the frame report. Compare a replay under load with an unloaded replay and record live replies separately.

To compare compressed or plain logs, run the analyzer with all paths. The command writes JSON to standard output. Warnings go to standard error. Strict mode rejects a log if the test lost focus, the content did not move in scroll mode, the reply was short or some text had no confirmed presentation.

```sh
python3 scripts/desktop/frames.py previous.log.gz current.log.gz --hz 120 --strict > comparison.json
```

The report separates callbacks, position changes, draw submissions and distinct nonzero Metal presentation times. Zero timestamps do not establish display. If any draw loses key window status, separate that run from foreground measurements. A short reply, a hidden window or a change of display can invalidate a comparison. The text interval starts when the conversation view receives a new cumulative byte count. It ends at the first reported presentation with that much parsed text. Several provider events can combine in one view update. The time excludes the network and does not establish when the user could read the words.

Use `fps` to compare with beta.17. It counts distinct display times for draws that began in the measurement interval. Use `fps_in_window` for frames that appeared during that interval. The two counts can differ at either boundary. The report counts gaps above 1.5 refresh periods between consecutive display times in the interval. At 120 Hz, this threshold is 12.5 ms. A gap does not establish how many refreshes the display attempted. An estimated target from the display link does not establish a GPU deadline. The analyzer reports target timing only for callbacks that have an estimate.

The diagnostic build records timestamps, byte counts and window state. It also attaches a Metal handler for each drawable. Standard packages exclude this feature. Check production builds with Instruments or an independent screen sample. Record which profiler was active.

The report splits each complete callback interval into stages in `callback_timing`. The field `drawable_wait_ms` measures time inside the draw call before submission. The field `worker_acquisition` measures the background request independently. It includes time in the worker queue, time inside Metal, and the delay before GPUI can use the surface. These intervals can overlap. Do not add them to the callback times. Each `tb-editor` sample gives the timestamp, top cell index, number of rows shaped for the last layout and total display rows. A rendered row can include part of a wrapped line.
