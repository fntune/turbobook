# GPUI references for Turbobook

Start with [Zed’s post](https://x.com/zeddotdev/status/2131796592243925237), [the complete thread](https://bsky.app/profile/zed.dev/post/3n4ifhzujma2a) and [Zed’s GPUI catalog](https://zed-industries.github.io/awesome-gpui/). These are the examples that apply most directly to the notebook.

## Changes in the Mac beta

| What the user sees | Implementation to study | Turbobook change or check |
| --- | --- | --- |
| A chart follows the pointer in a narrow pane. | [GPUI Component 0.9.1 draws the curves, retains paths and finds the nearest sample](https://github.com/longbridge/gpui-kit/blob/39ab849a93b5f15507b969164d49891db8d5b470/crates/component/src/chart/area_chart.rs#L452-L552). | The [chart view](../desktop/src/chart.rs) keeps independent selections in each pane. It reuses axis labels and recalculates vertical bounds only when the visible range or series change. It decodes the original PNG on a background thread when you open it. |
| Large result tables scroll without changing column alignment. | [DBDelve](https://dbdelve.github.io/) [computes numeric column flags once](https://github.com/ShayanAbbas1/dbdelve/blob/c67ed7f9f81902b7c76a0d5ed5ddd607dba9b496/src/result_grid.rs#L411-L419). | The [table parser](../desktop/src/output.rs) prepares sort keys and display values once. The [table view](../desktop/src/view/outputs.rs) aligns numbers on the right and uses fixed-width digits. Missing values sort last in both directions. The original values remain available for export. |
| The document stays readable as the pointer moves between tools. | [Quiet](https://quiet.md) [checks the current scene version before it rebuilds a pointer search index](https://github.com/s1dashu/quiet-md/blob/f93e1c949567b25673a6cbdc63ed3cfe364f8b63/src/board/canvas.rs#L669-L689). | Pan and zoom controls appear on hover or focus. The two values remain visible. Arrow keys change one sample at a time. The [review pane](../desktop/src/notebook/agents/controls.rs) reuses its diff until the request or an edited cell changes. |
| A review stays in place while a result arrives. | [GitComet](https://gitcomet.dev) [skips unchanged history and checks when it can restore a scroll position](https://github.com/Auto-Explore/GitComet/blob/cec77ba04f345ed8a7f24155b75d8d4068981f6d/crates/gitcomet-ui-gpui/src/view/panes/history/viewport.rs#L54-L116). | The [Agent transcript](../desktop/src/notebook/agents/conversation.rs) checks the last turn and its revision before it updates the list. Expanding an earlier experiment preserves the top row and its pixel offset. The experiment row shows the latest duration. |

For other interface studies, try [Cap](https://cap.so) for navigation between a transcript and a result, [Sonora](https://sonorahq.org) for controls shared across providers, [OpenLogi](https://openlogi.org) for shortcut settings, and [Arke](https://github.com/Koimsurai/Arke) for file navigation. These are design references. Their performance figures do not predict Turbobook performance.

## Measure the work that users can see

[Zed’s Metal performance investigation](https://zed.dev/blog/120fps) separates application work from the time when the display presents a frame. Turbobook uses the [macOS window display link](../desktop/vendor/gpui-pre-macos/UPSTREAM.md) for regular frames. It keeps the display of the first frame and window size changes in sync with AppKit.

1. Use the optimized Mac app. Record the display refresh rate, machine, window size and build. Keep those settings the same between runs.
2. Open the [checkpoint example](agent-workflow.md#use-the-checkpoint-example). Compare one chart with two charts. Repeat with 4,096 samples. Move the pointer across each chart, pan, resize the Agent pane and type while the kernel writes text.
3. Use Instruments Time Profiler to find expensive calls. Use Metal System Trace to check when frames reach the display. Report the median and 95th percentile for each interaction separately. A 120 Hz display has 8.33 ms between refreshes. Key-to-visible-text time needs a separate measurement.
4. Check that pointer movement causes no Python execution or notebook saves. Compare the live run history and saved revision before and after the test. Check that an open proposal and the other chart keep their state.

### Test scrolling with every output type

Create a new file from the repository root. The [generator](../scripts/desktop/scroll_fixture.py) writes saved, synthetic outputs. It needs Python, NumPy and Matplotlib. It refuses to overwrite an existing file.

```sh
uv run --no-project --with numpy --with matplotlib scripts/desktop/scroll_fixture.py /tmp/Output-test.tb
```

Open the file without running the cells. Use `--blocks 1` to generate only the first 20 cells for a visual check. The full test has 500 groups. Each group includes a Markdown heading, Python and SQL source, a 121-line cell and 22 outputs.

| Output | Full test |
| --- | ---: |
| Interactive line charts with a saved PNG for each chart | 2,500 |
| Tables with 100 rows and 32 columns | 1,000 |
| PNG heat maps and SVG bar charts | 500 each |
| JSON trees, LaTeX equations and Markdown reports | 500 each |
| Standard output, standard error, plain results and tracebacks | 500 each |
| Text input, selector, slider, checkbox, progress and Markdown widgets | 500 each |

The charts include 50 with four series of 4,096 points and 50 with eight series of 2,048 points. Both sizes reach the limit of 16,384 values. Saved widgets exercise display. They have no live callbacks.

Scroll the same distance with the pointer over the code and over the gutter. Check the final cell number in each run. Click a table or a log and repeat. The rows inside the selected output must move first. At either end, the notebook must move on the next step. Test a folded source and a wide table with horizontal input. Keep the Agent pane separate from the notebook in this test.

### Scrolling during Codex replies on Mac beta.22

The [foreground test](../scripts/desktop/README.md#scrolling-while-the-agent-pane-updates) used the same 10,001-cell notebooks and 85-item Ask prompt on a 120 Hz Mac. Each run used a new Codex reply. The list moved 1,200 points down and back five times during the measured ten seconds. All runs below kept focus. Text and movement began before the interval and continued after it. The results count distinct Metal presentation timestamps in the interval. Each result comes from one run. A dash means no valid comparison. The original long-log runs lost focus or did not start the measurement.

| Saved results | beta.21 FPS | beta.22 FPS | beta.22 text updates | beta.22 longest gap |
| --- | ---: | ---: | ---: | ---: |
| 96 charts | 89.5 | 120.0 | 120 | 8.334 ms |
| 384 tables | 112.3 | 119.6 | 136 | 16.667 ms |
| 96 long logs | — | 118.1 | 152 | 16.667 ms |
| Charts with ten CPU workers | 116.2 | 119.8 | 109 | 16.666 ms |
| Tables with ten CPU workers | 115.2 | 119.1 | 114 | 16.667 ms |

The [chart renderer](../desktop/vendor/gpui-base/UPSTREAM.md#dense-area-charts) keeps the original values for interaction. For dense straight lines it omits points only within 0.1 physical pixel of vertical error and retains peaks. The four-series test used 9,264 vertices instead of 147,432. A table with one partly visible row in the 375-point test view built three cells instead of 47. The Mac renderer [requests the next surface](../desktop/vendor/gpui-pre-macos/UPSTREAM.md) while Metal encodes the current frame.

Median chart submission time dropped from 2.818 ms to 0.347 ms without the extra workers. With ten workers it dropped from 1.545 ms to 0.361 ms. Table gaps longer than 12.5 ms fell from 75 to 4 without extra workers and from 48 to 9 with them.

Both diagnostic builds used the revised timing interval and a separate recorder. Writing the timing log directly to disk can delay drawing. The earlier 68.3 FPS chart result did not recur with buffered recording. These trials cannot establish the cause of every earlier delay. The ten compression workers used 62.8 to 81.5 CPU seconds per run. The replies and other system work varied. Standard builds omit the timing code. A sustained 120 FPS across all workloads remains open in [FNT-522](https://linear.app/fntune/issue/FNT-522).

### Scrolling during Codex replies on Mac beta.21

The installed diagnostic build opened three [10,001-cell notebooks](../scripts/desktop/README.md#scrolling-while-the-agent-pane-updates). Codex received the same request for 85 test cases in Ask mode. The diagnostic moved the notebook list during the reply. It recorded the actual list position, window focus and Metal display times. These were saved results. The GPU training test ran separately.

| Saved results | Time with focus, movement and text updates | Frames displayed | Text updates | FPS |
| --- | ---: | ---: | ---: | ---: |
| 96 charts | 9.850 s | 675 | 131 | 68.53 |
| 384 tables | 1.819 s | 126 | 20 | 69.27 |
| 96 long logs | 0.936 s | 105 | 9 | 112.19 |

Only the chart test kept focus for ten seconds. In that interval, Metal displayed 683 distinct frames. The 95th percentile gap was 25 ms. The table and log measurements use only the focused start of each test. They cannot establish a sustained rate or rank the workloads. The 120 FPS target remains open in [FNT-522](https://linear.app/fntune/issue/FNT-522).

### Scrolling during Codex replies on Mac beta.19

The older 71.2 FPS run covered 713 complete intervals between display callbacks. On average, GPUI used 7.23 ms before drawing. Metal then took 3.96 ms to supply the surface for a frame. The two stages took 11.19 ms of the 8.33 ms available at 120 Hz. In the longest 216.37 ms interval, 159.45 ms passed between submission and the next callback. Those timestamps cannot identify the cause of the delay after submission.

The editor now limits text layout to visible lines and a small number of lines for the caret. It preserves the full height of each cell. This is [viewport culling](../desktop/vendor/gpui-base/UPSTREAM.md). A single long logical line still costs one measurement per wrapped row. A test cell had 600 lines of Python and one trailing empty row. In 86 samples it needed at most 40 shaped rows. With the same main-thread Metal method, median GPUI time before drawing fell from 9.16 ms in beta.18 to 2.80 ms in beta.19. The default beta.19 method took 3.20 ms. The same three runs confirmed 63.3, 38.1 and 35.1 FPS respectively. Faster layout alone did not improve the displayed rate in those trials.

For normal frames, each window asks a worker for one Metal surface in advance. This is [drawable prefetching](../desktop/vendor/gpui-pre-macos/UPSTREAM.md). If the surface is late, GPUI waits to start the frame and the main thread stays available for input. A resize cancels the outstanding request. A failed first draw or resize keeps its presentation request until a surface is available.

All continuous measurements used a 120 Hz M4 Max Mac, a copy of the 12-cell T4 checkpoint notebook, and a ten-second scroll starting with the first reply text. Codex answered in Ask mode. The test ran no training code. The [diagnostic tools](../scripts/desktop/README.md#scrolling-while-the-agent-pane-updates) count distinct nonzero Metal display times in the interval. They exclude runs that lost focus. The load test adds ten simultaneous compression workers. Other system activity was uncontrolled.

| Real Codex reply | Draws | Zero timestamps | Confirmed FPS | P95 display gap | Median text update to display |
| --- | ---: | ---: | ---: | ---: | ---: |
| Ten workers, first run | 1,132 | 879 | 23.6 | 125.0 ms | 66.12 ms |
| No added load | 1,196 | 166 | 102.6 | 25.0 ms | 29.96 ms |
| Ten workers, repeat | 1,197 | 132 | 106.4 | 25.0 ms | 30.77 ms |
| Ten workers and an external window sample | 1,139 | 461 | 66.4 | 50.0 ms | 35.74 ms |

In the last test, ScreenCaptureKit returned 1,017 samples. In 973 samples, over 1,000 sampled positions changed in the notebook area. The pointer was excluded. This gives 97.3 large notebook changes per second in the capture. A replay with the same counters had 98.1 large changes per second and 69.7 confirmed presentations per second. A captured window can change without a corresponding nonzero Metal time. Neither measure proves the physical refresh rate. The original 71.2 FPS recording had just one zero timestamp. Its callback delays differ from the missing presentation times here.

With the same 800-part replay, the main-thread test used 78.93 CPU seconds of added load. The background test used 78.82 CPU seconds. The first spent 1.16 seconds inside main-thread acquisition and confirmed 22.2 FPS. The second made no main-thread requests for regular frames and confirmed 28.6 FPS. Its worker still had an outstanding request at 593 of 1,116 callbacks. Another background run gave 42.4 FPS. The variation across trials prevents an estimate of a sustained FPS gain.

In a separate test of the signed app, Codex sent 857 text events over 16.747 seconds. With intermittent wheel input, Instruments counted 442 frames in 16.013 seconds of complete intervals for the GPUI Metal layer (27.6 FPS). The window sampler counted 782 changes in the transcript and 16 in the notebook during the reply. Both profilers ran at once. The signed app does not log focus or drive continuous motion. Keep this result separate from the ten-second tests. Track [frame delivery](https://linear.app/fntune/issue/FNT-522), [text layout during fades](https://linear.app/fntune/issue/FNT-561) and [missing display times](https://linear.app/fntune/issue/FNT-566).

### Scrolling during Codex replies on Mac beta.18

A notebook can move 120 times per second in the app while the display shows fewer frames. In one beta.17 Codex test, 1,199 draws started in ten seconds. [Metal](https://developer.apple.com/documentation/metal/mtldrawable/presentedtime) reported zero for 195 draws. Another seven results repeated a display time. This left 997 distinct times for those draws. Only 995 fell inside the same ten seconds. The two counts select frames at different boundaries. Of the 195 draws with zero times, only nine took more than 8.33 ms from the callback to the end of submission. The log has no GPU completion timestamps. It cannot identify the cause of each lost frame.

The [macOS backend](../desktop/vendor/gpui-pre-macos/src/window.rs) asks the window when to draw and pauses that request when work stops. This is a window display link. During scrolling, Metal can present a frame independently of AppKit. The first frame, resize and synchronous window updates still use Core Animation transactions. See [Zed’s display link change](https://github.com/zed-industries/zed/pull/67486) and [Metal measurements](https://zed.dev/blog/120fps). [GPUI issue 233](https://github.com/zed-industries/gpui/issues/233) documents a separate problem with long waits for a drawable. Check this wait when testing a new Mac or monitor.

The [Agent pane](../desktop/src/notebook/agents/conversation.rs) sends appended text directly to the current reply view. It updates the row after parsing. This avoids laying out the old text again. [Pi’s GPUI chat](https://github.com/bytesbay/pi-gpui/blob/12c96e7448a857cd26e141f6d2a1e810daf57851/src/chat.rs) also limits list updates to changed rows. The [GPUI Fast project](https://github.com/longbridge/gpui-fast) caches layout work across frames. Turbobook keeps its existing GPUI dependencies.

#### Results on the 120 Hz Mac

The continuous tests used a 1,220 × 780 point window on an Apple M4 Max. The test used a copy of the 12-cell T4 comparison notebook. Codex explained the choice of checkpoint in Ask mode. Each [diagnostic test](../scripts/desktop/README.md#scrolling-while-the-agent-pane-updates) moved the list 1,200 points down and back five times. Most visible content was code. The test did not scroll through every chart. The table uses the same ten-second clock interval for display times and gaps.

| Real reply | Distinct display times | FPS | Gaps over 12.5 ms | 95th percentile gap | Median text update to presentation |
| --- | ---: | ---: | ---: | ---: | ---: |
| beta.17, archived | 995 | 99.5 | 196 | 16.67 ms | 30.95 ms |
| beta.18, final diagnostic build | 1,197 | 119.7 | 1 | 8.33 ms | 36.33 ms |

The beta.18 test had 1,201 draws with unique times and 1,198 changes of position. Four presentation times fell after the interval. Text updates include the time to parse and present text. They exclude network time. Batches changed between versions. The median time from submission to presentation also rose from 21.39 to 29.96 ms.

For a separate check, the same beta.18 diagnostic executable received 800 chunks of the same reply over ten seconds. The computer had other work during the trials. The control used the earlier AppKit presentation method with the same reply code.

| Presentation | FPS in each trial | Draws with zero timestamps | Longest display gap | Median text delay |
| --- | ---: | ---: | ---: | ---: |
| AppKit control | 119.2 / 96.8 | 5 / 227 | 16.67 / 1,416.66 ms | 28.76 / 28.81 ms |
| Window display link | 115.9 / 71.2 | 0 / 1 | 25.00 / 183.33 ms | 37.06 / 56.49 ms |

Both display link trials had fewer unconfirmed presentations. Neither showed a throughput advantage over the control. In the slower one, 438 of 714 callbacks took longer than one refresh period through submission. At the 95th percentile, elapsed time before drawable acquisition reached 17.86 ms and the wait for a drawable reached 13.13 ms. These percentiles are independent. The [next editor investigation](https://linear.app/fntune/issue/FNT-553) will measure how much time layout spends on clipped lines.

In the installed, notarized beta, Instruments recorded 1,522 layer frames in 15.98944 seconds of complete intervals during a real Codex reply. This gives 95.19 FPS. The reply had 857 text events in 17.12 seconds. ScreenCaptureKit detected 32 notebook changes during intermittent wheel input. An earlier test had only eight changes and several intervals with zero layer frames. It measured 28.41 FPS. Automation reported a window change in that test. There was no key-window log in the signed build. Exclude it from foreground comparisons.

The signed app omits built-in instrumentation. Its test has a different input pattern and two external profilers. No comparison here establishes sustained 120 FPS. Keep [FNT-522](https://linear.app/fntune/issue/FNT-522) open.

### Scrolling during Codex replies on Mac beta.17

In the original 51.34 FPS recording, macOS gave another Turbobook process keyboard focus. The next nine complete intervals each measured between 29.64 and 30.11 FPS. Codex still delivered 452 text events during those intervals. GPUI limits an inactive window to one frame every 33.33 ms unless it receives sustained input that requires redrawing. A controlled repeat kept the same list moving and changed focus once. It recorded 119.73 scroll updates per second with focus and 29.99 without it. The original trace did not log GPUI's reason for deferring each frame. The first two slower intervals preceded the switch. This is background frame throttling.

The notebook also rebuilt an unchanged Agent pane on a wheel event. The [Agent view](../desktop/src/notebook/agents/mod.rs) now reuses the previous layout when only the notebook changes. In a regression test the row render counter used to rise from 4 to 5. It now stays at 4 until a new reply chunk arrives. This is view caching.

| Test on the 120 Hz display | Measurement | Result |
| --- | --- | ---: |
| Installed beta.17, real Codex Ask, intermittent wheel input | Instruments recorded 1,524 layer frames in 16.813 s | 90.65 FPS |
| Diagnostic build, real Codex Ask, continuous notebook motion | 997 distinct Metal display times in 10 s | 99.7 FPS |
| Diagnostic build, local replay with screen sampling | 1,013 distinct Metal display times in 10 s | 101.3 FPS |
| Same replay with Instruments also attached | 1,154 distinct Metal display times in 10 s | 115.4 FPS |

The [diagnostic build](../scripts/desktop/README.md#scrolling-while-the-agent-pane-updates) logged 1,199 draw submissions and 1,196 changes of notebook position during the live 10-second interval. The median frame interval was 8.33 ms. The 95th percentile was 16.67 ms. At that percentile the time from AppKit callback to Metal drawing was 3.61 ms. The wait for a drawable was 0.032 ms. The time from a new view update to a presentation containing its parsed text was 30.95 ms at the median and 39.27 ms at the 95th percentile. This measures 78 grouped updates inside the view. It excludes provider latency and the rest of the fade.

One control before the cache change reached 116.7 FPS. The spread across runs prevents assigning a frame rate gain to caching or a specific cost to Instruments. Screen sampling found zero changes in both measured regions during seconds 14 through 16 of the profiled replay. Some separate trials produced no usable Metal times despite sampled pixel changes. Exclude these from presentation comparisons. The signed test had eight visible notebook position changes before the automation stopped. Its 854 reply updates covered 17.073 s. The [120 FPS target](https://linear.app/fntune/issue/FNT-522) remains open.

### Agent replies on Mac beta.16

The old text animation waited 33 ms between updates. On a 120 Hz display, four refreshes fit in that interval. The [conversation view](../desktop/src/notebook/agents/conversation.rs) now requests a display frame while newly parsed text fades in. The fade lasts 180 ms. Only the text view needs a redraw. The scheduler keeps one outstanding request, stops when the fade ends, and respects Reduce Motion. This is display synchronization.

For a local comparison, an ACP client received the same 3,200 characters in 800 chunks over 10 seconds in a 1,220 × 780 window. ScreenCaptureKit sampled the conversation at up to 120 Hz. A sample counted as a visible change if at least four pixels in the measured region changed by 12 or more green levels. This includes text motion. It does not establish the time when each word became legible.

| Build | Visible changes/s | Median interval | 95th percentile | Changes during 2 s idle |
|---|---:|---:|---:|---:|
| beta.15 | 35.9 | 21.94 ms | 62.26 ms | 0 |
| beta.16 | 97.9 | 9.10 ms | 17.32 ms | 0 |

In a separate beta.16 replay, Instruments reported 962 frames for the GPUI Metal layer in 9.004 seconds of complete sampling intervals (106.8 FPS). The screen sampler saw 933 changes over the full 9.99 seconds. The window and capture also did work during the experiment. These single runs cannot isolate the cost of the profiler. A 120 Hz display allows 8.33 ms per frame. Track the remaining gap in [FNT-522](https://linear.app/fntune/issue/FNT-522).

For the live comparison, each built-in agent received the same request for 350–420 words in Ask. The recording used Instruments and screen capture together. Only complete frame intervals inside the reply count toward app FPS. The screen sample covers the entire text span.

| Agent | Text updates | App frames | Measured time | App FPS | Visible changes/s |
|---|---:|---:|---:|---:|---:|
| Claude Code | 176 | 832 | 7.008 s | 118.7 | 68.9 |
| Codex | 513 | 973 | 9.000 s | 108.1 | 44.4 |
| Antigravity | 132 | 277 | 3.001 s | 92.3 | 67.3 |
| fx | 26 | 79 | 1.000 s | 79.0 | 74.8 |

These are single observations. The first two trials in a separate window measured 36.2 FPS for Claude and 86.0 FPS for Antigravity. The Claude trace included three intervals with zero frames. The four-agent run used a fresh project after the first notebook received a different request. The fx sample contains only one complete interval.

A longer Codex reply with four scroll actions measured 51.3 FPS over 15.893 seconds. A separate local replay with scrolling measured 62.4 FPS. Neither isolates continuous scrolling. The final replies during real T4 Explore runs lasted 0.23–1.54 seconds. No complete sampling interval fit inside those replies. Do not use the Ask numbers as Explore measurements.

### Measurements on Mac beta.10

The signed app ran on an M4 Max with a 120 Hz display. The test used a 1,220 by 780 point window. It posted wheel events and compared successive images of the window with the pointer excluded. It used the display timestamps from ScreenCaptureKit. Each row describes one run. The interval is the time between visible changes in the sampled area. These measurements exclude startup. They do not measure physical display refreshes or keyboard latency.

| Workload | Input per second | Duration | Visible changes per second | Median interval | 95th percentile |
| --- | ---: | ---: | ---: | ---: | ---: |
| 10,000 cells with short results, pointer over code | 120 × 48 px | 8 s | 108.5 | 8.54 ms | 12.75 ms |
| Same file, pointer in the margin | 120 × 48 px | 8 s | 105.9 | 8.60 ms | 16.80 ms |
| 10,000 cells with 11,000 mixed outputs | 120 × 48 px | 12 s | 109.3 | 8.55 ms | 11.89 ms |
| Same mixed file at five times the input | 240 × 120 px | 12 s | 94.1 | 8.71 ms | 17.72 ms |
| Agent pane with 256 saved turns | 120 × 32 px | 6 s | 97.6 | 8.77 ms | 17.60 ms |

In beta.9, cell 1 remained visible after 960 wheel events over code. In beta.10, both positions reached cell 274. The initial mixed run stopped at cell 6 because a table consumed wheel input at its last row. After the table fix the same run reached cell 108. Giving logs the same focus behavior allowed the notebook to reach cell 166.

The mixed tests include the line numbers in the measurements. Sampling only the center missed motion in repeated source lines. The short-result tests sampled the center and the Agent test sampled only the conversation. All five 95th percentiles exceed the 8.33 ms target. See [FNT-469](https://linear.app/fntune/issue/FNT-469).

### Measurements on Mac beta.9

The first Matplotlib plot in a local Explore runtime took about 11 seconds on an M4 Max. A separate Python profile attributed 11.47 of 12.05 seconds to the macOS font query. The [Explore runtime](../runtime/turbobook_runtime/exploration.py) now uses the selected interpreter to build a clean font index from font directories once per session. Only the helper disables external font discovery tools. Each experiment receives its own copy of the index. No experiment supplies settings to a later experiment.

The test used both signed Mac packages on the same machine with Python 3.13.7 and Matplotlib 3.10.7. Each trial started a new notebook session, loaded the same 50 saved T4 epochs into `history` and ran the same plotting source with `turbobook eval --import history --stdin`. These times come from the session server. They exclude approval and model response time.

| Measurement | beta.8 | beta.9 |
| --- | ---: | ---: |
| First chart, three fresh sessions | 10,948 / 10,832 / 10,641 ms | 496 / 491 / 489 ms |
| Median first chart | 10,832 ms | 491 ms |

Four more disposable runtimes in the first beta.9 session took 250, 252, 254 and 253 ms. All 18 trials, including earlier development runs, produced identical numeric chart data. The lowest validation loss was 0.071249 at epoch 43. This tests local execution on saved data. It does not measure a Colab runtime.

The table test used an optimized Rust executable and the two versions of the preview code. It compared the sorted indices, filtered indices and CSV before timing them. The synthetic table contained 100 rows, one float column and 31 text columns. The test alternated versions and discarded five warm-up batches. Each value below is the median of 50 batch means.

| Operation | Calls per batch | beta.8 | beta.9 |
| --- | ---: | ---: | ---: |
| Parse and prepare the table | 4 | 123.625 µs | 198.812 µs |
| Sort the numeric column | 100 | 18.951 µs | 1.173 µs |
| Filter text across columns | 20 | 100.303 µs | 65.125 µs |

Preparing the keys adds work once when a table loads. Sorting and filtering reuse those keys. These measurements exclude layout and display time.

### Evidence from the Mac beta.8 investigation

The local test measured one operation. It built a vector of GPUI strings from numeric x values. It compared repeated formatting with cloning labels that the view had already formatted. The optimized Rust test checked that both vectors were identical. It discarded five warm-up batches and timed 50 batches. Each result below is the 95th percentile of the mean time per vector in a batch.

| Numeric x values | Format each time | Reuse labels |
| ---: | ---: | ---: |
| 50 | 8.904 µs | 0.086 µs |
| 4,096 | 674.375 µs | 6.593 µs |

This test excludes initial label creation for the cached view, plotting, text layout and GPU presentation. It gives no frame rate or typing latency. The larger case is a useful size for a frame trace. For the 50-epoch case the larger observed delay was the first Matplotlib experiment in a new kernel. See [FNT-458](https://linear.app/fntune/issue/FNT-458/reduce-the-wait-for-the-first-matplotlib-chart-in-a-local-explore).

Run the focused checks from the repository root.

```sh
cargo test --locked --manifest-path desktop/Cargo.toml chart::tests
cargo test --locked --manifest-path desktop/Cargo.toml long_history_builds_the_same_rows_as_short_history
cargo test --locked --manifest-path desktop/Cargo.toml live_growth_and_saved_replacement_keep_the_reader_position
cargo test --locked --manifest-path desktop/Cargo.toml a_pending_edit_tracks_changes_to_the_saved_target
cargo test --locked --manifest-path desktop/Cargo.toml output::tests
cargo test --locked --manifest-path desktop/Cargo.toml focused_table_renders_visible_previews_and_navigates_both_axes
cargo test --locked --manifest-path desktop/Cargo.toml scrolling_over_a_
cargo test --locked --manifest-path desktop/Cargo.toml wheel_over_a_tall_editor
cargo test --locked --manifest-path desktop/Cargo.toml large_notebook_bounds_preview_editors
```
