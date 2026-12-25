# GPUI macOS backend

The source comes from the Apache-2.0 crate gpui-pre-macos 0.3.12. That release uses Zed revision d2a4fb6ded7c470be25d1541281da3882495b65b.

The original registry archive has SHA-256 `2de7d3f4ad51ac387e822495db363fcc1188d349793365731d054444c4cb06ee`.

Turbobook enables the `appkit-window-display-link` feature in `Cargo.toml`. The implementation in `src/window.rs` asks the native window for a display link on macOS 14 and later. The system chooses the refresh rate. The link runs on the main thread and pauses when a callback has no work. The window drops the link on occlusion or close. If the API is unavailable, GPUI requests display through AppKit on demand.

For regular frames, a background job gets the Metal drawable, the surface that receives the next frame. One job per window can wait for a surface. The display link starts the GPUI frame when the surface is available. If a native tick arrives first, the link pauses until the job completes.

When GPUI uses the current surface, the worker requests the next surface. This lets the worker wait while Metal encodes the current frame. This is drawable prefetching. An idle callback starts no request. The first draw, size and scale changes, live resize, and explicit AppKit requests use synchronous Core Animation transactions. These requests release any unused background drawable. See [Apple's custom Metal view](https://developer.apple.com/documentation/metal/creating-a-custom-metal-view), [Zed's investigation](https://zed.dev/blog/120fps) and [its window display link change](https://github.com/zed-industries/zed/pull/67486).

If Metal cannot supply a surface for a transaction, the next display tick requests presentation again. The window keeps the transaction pending until it supplies a drawable to the renderer. A window with zero drawable width or height waits for a size change before it asks for another frame.

The changes in `src/platform.rs` let the app protect an unsaved agent reply before macOS quits.

The optional `frame-timing` feature records frame callbacks, available display link targets, Metal submission times, key window state, and drawable presentation times. For background acquisition, it also records when the job was queued, when it started, when Metal supplied the surface, and when the GPUI frame resumed on the main thread. Only the `agent-benchmark` build enables these diagnostics. In that build, `TURBOBOOK_FRAME_SOURCE=post-submit` starts the worker after submission as in beta.21. `TURBOBOOK_FRAME_SOURCE=ca` makes regular frames acquire the drawable on the main thread. `TURBOBOOK_FRAME_SOURCE=appkit` uses AppKit transactions for all frames.

[Upstream crate](https://crates.io/crates/gpui-pre-macos/0.3.12)
