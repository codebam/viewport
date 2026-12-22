# `crates/viewport-shell-servo` — Embedded Servo Shell (Excluded Crate)

- **License**: MIT
- **Workspace Status**: Excluded from root `Cargo.toml`; carries its own `[workspace]` + `Cargo.lock` because `servo` is a source git dependency that takes hours to compile (`cd crates/viewport-shell-servo && cargo build --release --locked` inside `nix develop`).
- **Compile policy (F7)**: The exclusion is deliberate: neither CI nor `.githooks/pre-commit` compiles this crate. A compile of the crate builds the pinned `servo` source first (hours and a large target tree), and `src/main.rs` uses Servo types directly, so there is no engine-free type-check path. CI's `excluded-crates` job still checks this manifest and lock with `cargo deny`, and `tests/servo-compile-policy.test.sh` keeps the exclusion and this policy from drifting. Any change here, or to the `viewport-ipc` / `viewport-shell-bridge` APIs this crate calls, must pass the manual compile-check before merge:
  ```
  nix develop --command bash -euo pipefail -c 'cd crates/viewport-shell-servo && cargo check --locked --all-targets'
  ```
  From the same directory, `cargo test --locked` runs the unit tests once the engine is built; `cargo build --release --locked` produces the binary.

## Architecture (`src/main.rs`)
- Creates a `winit` window on the compositor-provided `WAYLAND_SOCKET`, hands raw handles to Servo's `WindowRenderingContext`, and runs `WebView::paint()`.
- Translates `winit` pointer/scroll/keyboard events into Servo `InputEvent`s (leaving physical `Code::Unidentified` since compositor owns shortcuts and shell reads `event.key`).
- Bridge uses `viewport_ipc::js::bridge_script` (`fetch` to `http://viewport-ipc.invalid/send?m=...` intercepted in `WebViewDelegate::load_web_resource` + `WebView::evaluate_javascript` inbound). The per-run token travels in the `Accept: application/x-viewport-bridge; t=<token>` header (CORS-safelisted so the `no-cors` fetch keeps it, and out of the URL where Resource Timing/logs would see it); `load_web_resource` also refuses requests while the main document is off the allowed origin and never logs the URL.
- **Events and gating**: compositor events go straight in only when the page is loaded (`LoadStatus::Complete`) on an allowed origin with an empty queue; otherwise they wait in a `viewport_shell_bridge::EventQueue` (bounded by messages and bytes) drained on `Complete` through `drain_queue` (single-flight, one async answer at a time). `PageState::note_url` never clears `loaded` (hash/`pushState` changes re-fire no `Complete`); `LoadStatus != Complete` and `shell.reload` close the gate. Lines arriving before `resumed` are collected by `Starting` and carried into the queue.
- **Lifecycle**: `App::Failed` carries a start error out of `resumed` so `main` returns it (non-zero exit); `App::shutdown` clears `Shell.webview` after the loop exits to break the `Rc<Shell>`/`WebView` delegate cycle.
- Installs `rustls` `aws-lc-rs` crypto provider before Servo initialization; pins `winit`, `url`, `euclid` versions to match Servo's workspace.
