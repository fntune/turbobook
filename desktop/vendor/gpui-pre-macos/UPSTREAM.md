# GPUI macOS backend

The source comes from the Apache-2.0 crate gpui-pre-macos 0.3.12. That release uses Zed revision d2a4fb6ded7c470be25d1541281da3882495b65b.

The original registry archive has SHA-256 `2de7d3f4ad51ac387e822495db363fcc1188d349793365731d054444c4cb06ee`.

The local changes add the `appkit-transaction-frames` feature in `Cargo.toml` and its implementation in `src/window.rs`. Turbobook enables this feature. A request for a frame marks the window layer for display on the main queue. AppKit requests GPUI's scene and presents it with its Core Animation transaction. All updates use this presentation path. An idle window has no periodic frame source.

The changes in `src/platform.rs` let the app protect an unsaved agent reply before macOS quits.

[Upstream crate](https://crates.io/crates/gpui-pre-macos/0.3.12)
