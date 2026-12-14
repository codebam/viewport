# `crates/viewport-shell-chromium` — Driven Chromium Shell

- **License**: MIT
- **Role**: Default out-of-process shell (`--shell-backend=chromium`); spawns `chromium` (`VIEWPORT_CHROMIUM_BIN`, plus `VIEWPORT_CHROMIUM_ARGS`) on the compositor-provided Wayland socket and drives it over `--remote-debugging-pipe` (fds 3/4).

## Architecture (`src/main.rs`)
- Zero browser-library dependencies: speaks JSON-RPC CDP over pipe fds; isolates profile via `private_dir("viewport-shell")`.
- Uses `viewport_shell_bridge::cdp::CdpSession` for the DevTools state machine (attach, `DocumentGuard`/`LoadGate`, pre-load queue capped at `DEFAULT_QUEUE_LIMIT` messages *and* `DEFAULT_QUEUE_BYTES`). `cdp::Loss`/`loss_of` say what a message dropped under backpressure costs, and `CdpSession::handle_loss` asks for it again.
- Both protocol pipes are `O_CLOEXEC`; in the child, `enter_devtools_fds` moves both ends above 3/4 and `dup2`s them into place, so a pipe end (or `WAYLAND_SOCKET`) that landed on 3/4 is not overwritten. A `WAYLAND_SOCKET` already on 3/4 is moved to `CDP_WRITE_FD + 1` or above and the variable rewritten.
- Every DevTools-reader message carries a generation; a loss reported by the reader of a browser that has already been replaced is ignored.
- Injects `viewport_ipc::js::BRIDGE_SHIM` + `SUBFRAME_GUARD` via `Page.addScriptToEvaluateOnNewDocument`; registers `Runtime.addBinding` (`__viewport_send`); dispatches inbound events via `Runtime.evaluate`.
- Attaches to the first page target only (ignores service workers/extra targets) so the bridge is installed once.
- Passes `--in-process-gpu` by default (unless `VIEWPORT_CHROMIUM_GPU_PROCESS` is on — `0` is off) so Chromium allocates DMA-BUFs instead of crashing/falling back to SHM.
- Drops excess inbound compositor events on channel backpressure, but blocks on `Line::Closed` (`forward_compositor`).
