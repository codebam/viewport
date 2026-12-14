# `crates/viewport-web` — In-Process WPE Engine & Web Trait

- **License**: MIT (kept separate from GPL `viewport` so DMA-BUF/engine abstractions stay MIT-reusable).
- **Role**: `WebEngine`, `WebHandler`, `Frame`, and `Plane` trait/types, `file_url` path encoder, plus the in-process WPE WebKit implementation behind `--features wpe`.

## Modules
- `lib.rs`: `Frame` (DMA-BUF planes + fourcc/modifier + optional `sync_file` fence `OwnedFd`), `WebHandler`, `WebEngine`, `file_url`, re-exported `BRIDGE_SHIM`. Always compiled with no WebKit dependency.
- `wpe.rs` (`#[cfg(feature = "wpe")]`): FFI wrapper around `shim/viewport-shim.c` (`WPEDisplay` + `WPEView` subclassing, `WPEBufferDMABuf` export, `FrameToken` generation tracking, `FrameDone`/`FrameRelease`). The shim callback state is owned as a raw pointer and freed in `Display::drop`; `render_frame` admits only 1–4 planes and refuses negative plane fds before `BorrowedFd::borrow_raw`.
- `webkit.rs` (`#[cfg(feature = "wpe")]`): `WebView` lifecycle, `UserContentManager` (`viewport` message handler + `SUBFRAME_GUARD`), crash termination sink, JS evaluation (`viewport_ipc::js::dispatch`). Signal handler data is owned by each signal's destroy notifier and both handlers are disconnected in `WebView::drop`. `WebView::reload` reloads in place only a document on an allowed shell origin; otherwise it re-loads the shell URL last passed to `WebView::load` (`reload_action`) instead of stranding the shell off-origin.
- `shim/viewport-shim.c`: tracks its `WPEView` with a weak pointer (cleared on view finalisation and unregistered in display dispose) and rejects a NULL `wpe_drm_device_new` result instead of passing it to the formats builder; `render_buffer` validates plane count and non-negative fds.
- `build.rs`: probes `wpe-webkit-2.0` / `wpe-platform-2.0` via `pkg-config` and compiles `shim/viewport-shim.c` via `cc` **only** when `CARGO_FEATURE_WPE` is set.

## Build Note
- Default `cargo test --workspace` compiles `lib.rs` without `wpe`. Changes to `wpe.rs`, `webkit.rs`, or `shim/` require `cargo check -p viewport --features wpe` (and `.#wpe` / container).
