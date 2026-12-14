# `crates/viewport-shell-gtk` — Out-of-Process WebKitGTK Shell

- **License**: MIT
- **Role**: Prebuilt WebKitGTK 6.0 (`gtk4` + `webkit6`) shell process (`--shell-backend=webkitgtk`, also `cargo build` default when `--features wpe` is off).

## Architecture (`src/main.rs`)
- Connects to `viewport-shell-bridge` and forwards `Line`s to the GTK main context via `async_channel::bounded` (`QUEUE_LIMIT = 512` pre-commit queue drained on `LoadEvent::Committed`).
- **Ordered delivery**: queued events drain one asynchronous answer at a time (`Drain`, single-flight across commits). `deliver_live` hands a live event over directly only when the page is loaded, no drain pass is active and the queue is empty; otherwise the live event joins the back of the queue so it cannot overtake older queued events.
- **Recovery (`Showing { Shell, Fallback, ErrorPage }`)**: `crash_reload` and `forced_reload` (`shell.reload`) reload in place only an allowed shell page. The fallback re-loads its embedded HTML under `FALLBACK_URI` (never `view.reload()` of that synthetic URI), and WebKit's error page, an off-origin page, the fallback and `shell.reload` itself load `options.url` afresh (clearing the state so a retry failure shows the fallback again).
- Registers native `UserContentManager::register_script_message_handler("viewport", None)` + injects `viewport_ipc::js::SUBFRAME_GUARD` across all frames; enforces `shell_url_allowed` on navigation/URI changes.
- Translates `VIEWPORT_SHELL_TRANSPARENT` into transparent GTK window + WebView background (enabling `background_terminal` behind the shell).
- Reads `WEBKIT_DISABLE_DMABUF_RENDERER` / `VIEWPORT_SHELL_TRANSPARENT` through `viewport_shell_bridge::env_flag` (`0` is off).
- **Exit-code supervisor contract with `crates/viewport/src/shell_client.rs`**:
  - `87` (`RETRY_WITHOUT_DMABUF`): after 3 web-process crashes, asks compositor to respawn with `WEBKIT_DISABLE_DMABUF_RENDERER=1`.
  - `88` (`DEGRADED_EXHAUSTED`): after 5 degraded reload attempts (`DEGRADED_RELOAD_LIMIT`), tells compositor to stop respawning that slot.
