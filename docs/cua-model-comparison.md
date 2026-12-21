# Viewport's CUA bridge vs cua-driver's model

A short note on what the `viewport mcp` bridge borrowed from cua-driver 0.52.0
(proven against headless Viewport in `docs/cua-driver-interop.md`) and what it
deliberately keeps different. It is a design comparison, not a compatibility
claim.

## What we borrowed

- **The AT-SPI background rung.** `click(element=...)` invokes the widget's
  `org.a11y.atspi.Action.DoAction`, `set_value(element=...)` writes
  `Value.CurrentValue` or `EditableText.SetTextContents`, and
  `type(element=...)` inserts at the caret with `EditableText.InsertText`.
  These act on an occluded, unfocused window the same way cua-driver's
  element actions do, and report `path: "ax"` / `delivery.mode: "background"`.
- **The trusted pid → accessibility-application correlation.** The bridge asks
  `org.a11y.Bus.GetAddress` on the session bus, connects to the accessibility
  bus, lists the registry's application roots, and asks the a11y bus daemon
  `GetConnectionUnixProcessID` until an application's pid matches the window's
  pid. That is the same pid → app mapping cua-driver uses, rather than guessing
  by app name or title.
- **Opaque per-snapshot element tokens.** Captures mint element tokens
  (`sXXXXXXXX:ID:eN`) and the next capture expires them; acting with an old
  token is refused (`stale_token`). The element tree is bounded (256 elements,
  depth 16) and readbacks are compared after the action so the verdict is only
  `verified: true` / `effect: "confirmed"` when a fresh read-back proves the
  change — otherwise `unverifiable`. The degraded paths are structured
  (`a11y_unavailable`, `a11y_no_app`), never a hang.
- **Session-scoped snapshot semantics and one-tool MCP shape.** A capture
  returns a `snapshot_id`, the focused window, per-window tokens and a diff
  (`since`), like cua-driver's `get_window_state` sessions; our element tokens
  are self-contained and need no separate session label.

## What remains different

- **Pid trust is compositor-first, not caller-supplied.** cua-driver calls
  carry `pid` / `window_id` from its `list_windows` result (its AT-SPI
  `set_value` requires `pid` even with `element_token`); the caller names the
  process it wants touched. The Viewport bridge never accepts a `pid` from the
  caller: the window id, placed `rect` and `pid` come from the compositor's
  trusted `view.query` (`view.added`), whose reader is attested by the control
  socket's `/proc/<pid>/exe` rule (`docs/ipc.md` § Control-socket trust), and
  only then is that pid correlated to the a11y app. A client cannot point AX
  actions at another process's pid or an unannounced window; window tokens are
  snapshot-bound and expired on the next capture.
- **No per-window background pointer or wheel.** The bridge's seat actions are
  foreground or desktop-scoped. `click`/`scroll`/`type`/`key` with a window
  `token` focus that window (`view.focus`) and inject through the compositor's
  seat (`path: "foreground"`, `verified: false`); raw `x`/`y` are desktop
  layout pixels (`path: "pixel"`, `verified: false`). There is no syscall or
  protocol that delivers pointer motion, button presses or wheel notches to an
  unfocused window in the background. Background input exists only through the
  AT-SPI element rung, and that acts on accessible widgets, not arbitrary
  pixels. cua-driver has the same Wayland boundary for raw input (its
  window-scoped raw input is refused on generic Wayland; desktop-scope uses
  virtual-pointer/wtype). The difference is that Viewport's bridge is built
  around compositor-attested geometry + AX background actions, while
  cua-driver's generic-Wayland geometry comes from AT-SPI where global `x/y`
  is unknown and its per-toplevel pixel actions fail.
- **Capture is structured metadata; pixels are a fallback.** `capture` returns
  the trusted window/element snapshot and is one `view.query` on the persistent
  socket. It returns no image bytes. A screenshot is the documented `grim`
  fallback (one spawn per image, whole desktop output), and per-window pixel
  capture is not implemented. cua-driver's `get_desktop_state` is a
  screencopy-tier capture and its per-toplevel capture on Wayland is a known
  gap (`surface_identity_unproven`), so neither side has per-window pixels via
  compositor-neutral protocols today.
- **Transport and trust boundary.** cua-driver is a separate daemon speaking
  its own session RPC, with a one-shot `cua-driver call` CLI and virtual
  pointer/keyboard protocols on the Wayland socket. `viewport mcp` is a
  subcommand of the compositor binary itself, so the existing
  `/proc/<pid>/exe` trust accepts it directly on the internal control socket
  with one long-lived connection and zero per-message spawns
  (`docs/cua-efficiency-benchmark.md`); it does not need a virtual-pointer
  global for its own actions (Viewport still advertises
  `zwlr_virtual_pointer_manager_v1` for native clients such as cua-driver).
- **Locked sessions.** The bridge watches `session.lock` / `session.unlock`
  broadcasts and refuses mutating actions with `session_locked` instead of
  typing into a lock screen or hanging. Seat verdicts stay
  `verified: false`; only the AX read-back rung is ever `confirmed`.
