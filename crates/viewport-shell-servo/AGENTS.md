# `crates/viewport-shell-servo` — Embedded Servo Shell (Excluded Crate)

- **License**: MIT
- **Workspace Status**: Excluded from root `Cargo.toml`; carries its own `[workspace]` + `Cargo.lock` because `servo` is a source git dependency that takes hours to compile (`cd crates/viewport-shell-servo && cargo build --release` inside `nix develop`).

## Architecture (`src/main.rs`)
- Creates a `winit` window on the compositor-provided `WAYLAND_SOCKET`, hands raw handles to Servo's `WindowRenderingContext`, and runs `WebView::paint()`.
- Translates `winit` pointer/scroll/keyboard events into Servo `InputEvent`s (leaving physical `Code::Unidentified` since compositor owns shortcuts and shell reads `event.key`).
- Bridge uses `viewport_ipc::js::bridge_script` (`fetch` to `http://viewport-ipc.invalid/send?m=...` intercepted in `WebViewDelegate::load_web_resource` + `WebView::evaluate_javascript` inbound). The per-run token travels in the `Accept: application/x-viewport-bridge; t=<token>` header (CORS-safelisted so the `no-cors` fetch keeps it, and out of the URL where Resource Timing/logs would see it); `load_web_resource` also refuses requests while the main document is off the allowed origin and never logs the URL.
- **Events and gating**: compositor events go straight in only when the page is loaded (`LoadStatus::Complete`) on an allowed origin with an empty queue; otherwise they wait in a `viewport_shell_bridge::EventQueue` (bounded by messages and bytes) drained on `Complete` through `drain_queue` (single-flight, one async answer at a time). `PageState::note_url` never clears `loaded` (hash/`pushState` changes re-fire no `Complete`); `LoadStatus != Complete` and `shell.reload` close the gate. Lines arriving before `resumed` are collected by `Starting` and carried into the queue.
- **Lifecycle**: `App::Failed` carries a start error out of `resumed` so `main` returns it (non-zero exit); `App::shutdown` clears `Shell.webview` after the loop exits to break the `Rc<Shell>`/`WebView` delegate cycle.
- Installs `rustls` `aws-lc-rs` crypto provider before Servo initialization; pins `winit`, `url`, `euclid` versions to match Servo's workspace.
