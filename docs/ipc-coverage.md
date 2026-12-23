# Control-socket IPC coverage

## On this page

- [How the count was done](#how-the-count-was-done)
- [Shell → compositor (requests)](#shell--compositor-requests)
- [Compositor → shell (events)](#compositor--shell-events)
- [Documentation gaps closed alongside](#documentation-gaps-closed-alongside)

How every message on the two IPC transports is covered by headless
integration tests. The companion reference is `docs/ipc.md` (the protocol
tables) and `docs/ipc.md`'s two tables are the source of the enumeration;
this file is the audit of what is exercised end-to-end (a real compositor,
started headless, driven over the control socket) versus what is only parsed
(serde unit tests in `crates/viewport-ipc`) or only exercised on the shell
side (`tests/shell.test.js` stubs the DOM — it never starts a compositor).

## How the count was done

- **159 distinct wire names at current tip** (115 `Request` variants in
  `crates/viewport-ipc/src/request.rs` and 48 `Event` variants in
  `crates/viewport-ipc/src/event.rs`; `session.lock`, `session.unlock`,
  `shell.command` and `tray.menu.closed` appear in both). The original
  2026-11-11 sweep below covered the 115 wire types that existed then
  (74 `Request` + 41 `Event`); variants added since (`view.blur`,
  `view.confine_pointer`, `view.anr_resolve`, `view.decorations`,
  `view.anr`, `view.anr_resolved`, and the 32 runtime `config.*` setters)
  are listed in `docs/ipc.md` and exercised in
  `crates/viewport/tests/control_socket.rs`, `anr_dialog.rs`,
  `confine_pointer_rule.rs`, and `tests/shell.test.js`. Every variant has
  a row in the tables below — the `control_socket` test
  `every_wire_name_is_enumerated_in_the_coverage_audit` fails if a variant
  is added without one — and each row names the headless test that drives
  it (or why none can). The page bridge (`js.rs` / `BRIDGE_SHIM`) carries
  the same set as the UNIX socket, so "both transports" adds no new names.
- **Integration means headless `apply` + wire**: a test that starts
  a `--headless` compositor and sends the message over the control socket
  (`viewport msg` in `tests/*.test.sh`, raw lines in
  `crates/viewport/tests/*.rs` via `common`), then asserts the answer fields
  *and* an observable state change (the next query's reply, a subscribed
  event, a foreign-toplevel state, a file, or a log line). Pure serde
  round-trips and `shell.test.js` behaviour are useful but are not counted
  as integration here.
- **Existing before this audit** counted both harnesses: the shell suite
  (`tests/*.test.sh` via `scripts/integration.sh`) and the Rust suite
  (`crates/viewport/tests/control_socket.rs`, `msg_cli.rs`, `wallpaper.rs`,
  `background.rs`). The gaps below were the ones neither exercised.
- **New tests** are all shell tests sending via `viewport msg` (`-t` or
  `--raw`, which is still `viewport msg` through the compositor's own
  parser), following the existing conventions: private runtime/state dirs,
  socket read from the log, `check` helper, PID-only cleanup.

Two defects were found while covering the gaps and are fixed in `FIXES.md`
as entries 55 and 56. Each was first asserted as an expected failure
(`known_fail`), and the expected failures are now plain `check`s.

| # | Defect | Found by |
| --- | --- | --- |
| 55 | `config.gaps`/`config.border`: a partially invalid message (valid first field, negative second) reported the refusal but the valid half stayed applied, silently diverging from what the shell was last told | `config-output-ipc` |
| 56 | `viewport msg -t` omitted five request types (`view.opacity_rule`, `view.tearing`, `view.idle_inhibit`, `gesture.capture`, `ai.login`): they exited 2 "unknown message type" without sending anything, while `--raw` delivered them | `view-ipc`, `shell-session-ipc`, `services-ipc` |

`viewport msg` itself validates before sending, which shapes the error
paths below: parse-level failures (unknown type, missing field, wrong
type, field the message does not have) are refused at the prompt with exit 2
and never reach the compositor; handler-level refusals are exit 1 with
`"viewport msg: <context>: <reason>"` on stderr (the `error` event the
compositor answered with, read out from behind the barrier in
`msg.rs`). Nonexistent view/notification ids are silently ignored (exit 0)
everywhere — a stale id is a race, not a refusal — and the tests assert
acceptance plus liveness rather than an error.

## Shell → compositor (requests)

| Message | Existing integration (before) | New headless test | Result |
| --- | --- | --- | --- |
| `view.layout` | X11 only (`xwayland-warp-hint`, `xwayland-capture-overlay`: send + capture) | `view-ipc` (Wayland paint window: accept + placement log line) | pass |
| `view.visible` | — | `view-ipc` (accept + still listed, re-shown by layout) | pass |
| `view.fullscreen` | — (foreign protocol only) | `view-ipc` (foreign `fullscreen=1/0` + `window.fullscreen.set` replay) | pass |
| `view.maximized` | — (foreign protocol only) | `view-ipc` (foreign `maximized=1/0`) | pass |
| `view.minimized` | — (foreign protocol only) | `view-ipc` (foreign + replayed `minimized` flag + focus drop) | pass |
| `view.focus` | untrusted refusal only (`control_socket.rs`) | `view-ipc` (functional: `view.focused`) | pass |
| `view.close` | — (foreign `close()` is protocol, not socket) | `view-ipc` (`view.removed` + client exits) | pass |
| `view.opacity` | — | `view-ipc` (accept; render-only state; out-of-range clamped) | pass (acceptance) |
| `view.opacity_rule` | — | `view-ipc` (`-t` and `--raw`) | pass |
| `view.capture` | `capture.test.sh` (private grant survives retitle) | — (reused: nonexistent-id silent case in `view-ipc`) | pass (existing) |
| `view.tearing` | — | `view-ipc` (`-t` and `--raw`) | pass |
| `view.blur` | `window-rule-blur` (shell-resolved rule end to end) | `view-ipc` (`-t` and `--raw`, with the window still listed) | pass |
| `view.idle_inhibit` | — | `view-ipc` (`-t` and `--raw`) | pass |
| `view.confine_pointer` | `confine_pointer_rule.rs` (confines while focused; a client's own pointer lock still wins) | — | pass (existing) |
| `view.anr_resolve` | `anr_dialog.rs` (`wait` leaves the window running and re-asks; `quit` closes it with the unresponsive error) | — | pass (existing) |
| `view.decorations` | — | `view-ipc` (`-t` with `decorate: false`, and `--raw` with it absent — `null` hands the decision back; window still listed) | pass (acceptance) |
| `view.query` | `control_socket`, `msg_cli`, `capture`, warp tests | helper in every new test | pass |
| `background.focus` | `background.rs` (log: keyboard moves) | — | pass (existing) |
| `shell.focus` | — | `shell-session-ipc` (`view.focused` 0) | pass |
| `screencast.rect` | — | `shell-session-ipc` (accept; same `set_shell_overlays` path as `shell.overlay`) | pass (acceptance) |
| `shell.overview` | — | `shell-session-ipc` (accept; window still listed) | pass (acceptance) |
| `session.save` | — | `shell-session-ipc` (round-trip via `session.query`) | pass |
| `session.query` | — | `shell-session-ipc` (`session.restore` fields) | pass |
| `session.lock.query` | — | `mcp_bridge` (authoritative unlocked/locked answer to a fresh connection) | pass |
| `session.lock.state` | — | `mcp_bridge` (`session.lock.query` answer, locked false then true) | pass |
| `session.lock` | `lock-builtin` (black screen + log) | `shell-session-ipc` (`session.lock` event fields) | pass |
| `session.lock.drawn` | `lock-builtin` | `shell-session-ipc` (stale dropped + current heard, log) | pass |
| `session.unlock` | `lock-builtin` (wrong password stays locked) | `shell-session-ipc` (stale dropped; wrong password → `session.lock.error`) | pass (valid-password unlock needs real credentials, see below) |
| `notification.action` | `notification-centre` | — | pass (existing) |
| `notification.dismiss` | — | `services-ipc` (no socket close; history keeps) | pass |
| `notification.expire` | `notification-centre` | `services-ipc` (no socket close; history keeps) | pass |
| `notification.list` | `control_socket` (private) + `notification-centre` | helper (`history_now`) | pass |
| `notification.forget` | `notification-centre` | — | pass (existing) |
| `tray.activate` | `tray.test.sh` | — | pass (existing) |
| `clipboard.query` | `control_socket` (private) + `clipboard.test.sh` | — | pass (existing) |
| `clipboard.paste` | `clipboard.test.sh` | — | pass (existing) |
| `clipboard.forget` | `clipboard.test.sh` | — | pass (existing) |
| `launcher.query` | — | `config-output-ipc` (`launcher.list` fields, filter, generation) | pass |
| `launcher.launch` | — | `config-output-ipc` (stale/bad-id refusals + Foot launch → new view) | pass |
| `mpris.control` | `mpris.test.sh` (play-pause/next + unknown no-op) | — | pass (existing) |
| `ai.login` | — | `services-ipc` (bogus provider → `error`, over `-t` and `--raw`). The `openai` flow would reach the network, so it is not started. | pass (error path) |
| `power.profile` | — | `services-ipc` (unadvertised name dropped, acceptance). Standard names would switch the host profile, so they are not sent. | pass (acceptance) |
| `power.action` | — | `services-ipc` (invalid verb refused). Valid verbs go to logind on the system bus and would suspend/reboot/power off the machine, so they are never sent. | pass (error path) |
| `osk.key` | — | `services-ipc` (down/up acceptance) | pass (acceptance) |
| `network.scan` | — | `services-ipc` (`network.update` fields) | pass |
| `network.connect` | — | `services-ipc` (unknown ssid acceptance); missing ssid usage error | pass |
| `network.disconnect` | — | `dbus_service_ipc.rs` (mock NM wireless device: `Disconnect` called + `network.update` fields) | pass |
| `network.radio` | — | `dbus_service_ipc.rs` (mock NM `WirelessEnabled` written + `network.update` fields) | pass |
| `bluetooth.power` | — | `dbus_service_ipc.rs` (mock BlueZ `Powered` written with the picker open + `bluetooth.update` fields) | pass |
| `bluetooth.scan` | — | `services-ipc` (`bluetooth.update` fields) | pass |
| `bluetooth.device` | — | `services-ipc` (unknown action ignored, acceptance) | pass |
| `tray.menu.click` | `tray.test.sh` | — | pass (existing) |
| `tray.menu.closed` | `tray.test.sh` | — | pass (existing) |
| `tray.menu.key` | — | `tray.test.sh` (`down` hovers a row over dbusmenu; `escape` closes the open submenus and answers `tray.menu.closed` on the socket) | pass |
| `tray.scroll` | `tray.test.sh` | — | pass (existing) |
| `shell.overlay` | `xwayland-capture-overlay` (hit-test) | — (same path as `screencast.rect`, which is covered) | pass (existing) |
| `workspace.list` | `xkcd workspace.test.sh` (`workspace.test.sh`) | — | pass (existing) |
| `output.configure` | `control_socket` (mirror, scale, revert) | — | pass (existing) |
| `output.hdr` | `msg_cli` (unknown output) | `config-output-ipc` (unknown output, and the headless renderer refusal). Success needs a colour-managed renderer, the drm backend and a capable head, so headless can only refuse — and the renderer is the first reason. | pass (error paths) |
| `output.confirm` | `output-revert` (Keep holds past the deadline; shell expiry mirror in `shell.test.js`), `control_socket` | — | pass |
| `output.revert` | `output-revert` (timer expiry with no answer restores the previous mode), `control_socket` | — | pass |
| `output.active` | — | `config-output-ipc` (active flags; unknown refused) | pass |
| `gesture.capture` | — | `shell-session-ipc` (`-t` with and without `--gestures`, and `--raw`). Takes effect only at the next real `gesture.begin`. | pass |
| `output.query` | `control_socket`, `output-order`, `msg_cli` | helper | pass |
| `output.test_add` | `control_socket`, `output-order` | setup in `config-output-ipc` | pass |
| `output.test_remove` | `control_socket` (mirror, churn) | `config-output-ipc` (remove + unknown) | pass |
| `bind.add` | — | `config-output-ipc` (keymap announcement; invalid refused; replace) | pass |
| `shell.command` | `control_socket`, `msg_cli` | — | pass (existing) |
| `shell.exec` | — | `config-output-ipc` (file created on host) | pass |
| `status.refresh` | — | `config-output-ipc` (acceptance) | pass (acceptance) |
| `status.volume` | — | `config-output-ipc` (delta 0 acceptance; unknown target refused; no real volume change is asserted) | pass |
| `input.pointer` | warp/overlay tests | — | pass (existing) |
| `input.button` | `xwayland-capture-overlay` | — | pass (existing) |
| `input.key` | — | `view-ipc` (press/release acceptance) | pass (acceptance) |
| `input.scroll` | — | `view-ipc` (notch + empty no-op) | pass (acceptance) |
| `quit` | `control_socket`, `msg_cli` | — | pass (existing) |
| `config.gaps` | `control_socket` (persistence only) | `config-output-ipc` (next-config fields; atomic refusal) | pass |
| `config.border` | — | `config-output-ipc` (next-config fields; atomic refusal) | pass |
| `config.wallpaper` | `wallpaper.rs` | `config-output-ipc` (shell parity: fields, atomic refusals, removal) | pass |
| `config.wallpaper_options` | — | `control_socket` `the_remaining_config_setters_land_and_read_back` (options object read back whole; absent clears it) | pass |
| `config.dark_mode` | `control_socket` + `appearance.test.sh` | — | pass (existing) |
| `config.game_mode` | — | `control_socket` (named value absolute; absent toggles) | pass |
| `config.cursor` | `control_socket` (hide deadline, warp policy; read back and refused whole) | — | pass (existing) |
| `config.motion` | `control_socket` (pace read back; negative refused whole) | — | pass (existing) |
| `config.group` | — | `control_socket` (`auto_group` read back off the `config` event) | pass (read-back) |
| `config.clock` | — | `control_socket` (`locale`/`hour12`/`format` read back off the `config` event) | pass (read-back) |
| `config.bar` | — (file value read back in `control_socket`'s `a_config_file_reaches_the_shell`; the setter itself had no row) | `control_socket` (`mode` read back off the `config` event) | pass (read-back) |
| `config.bar_blur` | — (file value read back in `control_socket`'s `a_config_file_reaches_the_shell`; the setter itself had no row) | `control_socket` (named value; absent toggles) | pass |
| `config.bar_widgets` | — | `control_socket` (tagged widget read back; an unknown kind refused whole) | pass |
| `config.bar_items` | — | `control_socket` (bare module read back and superseding `bar_widgets`; an unknown kind refused whole) | pass |
| `config.logo` | — (default read back in `control_socket`'s `view_query_answers_with_the_config`) | `control_socket` (named value; re-naming it still answers) | pass |
| `config.tutorial` | — (default read back in `control_socket`'s `view_query_answers_with_the_config`) | `control_socket` (named value read back) | pass |
| `config.tiling_mode` | `control_socket` (unknown mode refused) | — | pass (existing) |
| `config.layout` | `control_socket` (unknown layout refused) | — | pass (existing) |
| `config.layout_extensions` | `control_socket` (remote URL and built-in replacement refused; a relative path resolved to `file://`) | — | pass (existing) |
| `config.focus_crosses_outputs` | — | `control_socket` (named value; absent toggles back) | pass |
| `config.osk` | `control_socket` (unknown mode refused) | — | pass (existing) |
| `config.tray` | `tray.test.sh` (file-off half: watcher name left alone) | `control_socket` (off/on read back off the `config` event) | pass |
| `config.clipboard_history` | — | `control_socket` (limit read back; an unbounded one refused whole) | pass |
| `config.icon_theme` | — | `control_socket` (theme read back off the `config` event) | pass (read-back) |
| `config.theme` | — | `control_socket` (replacement object read back whole) | pass (read-back) |
| `config.rules` | — | `control_socket` (replacement rule set read back whole) | pass (read-back) |
| `config.layer_rules` | `msg_cli` (empty replacement over `viewport msg -t`, success only); `layer_rules.rs` (file reload adopts policy, no socket setter) | `control_socket` (empty replacement reads back as `[]`; a set that does not compile refused whole) | pass |
| `config.decorations` | — | `control_socket` (`client` read back off the `config` event) | pass (read-back) |
| `config.workspaces` | `msg_cli` (empty replacement over `viewport msg -t`, success only) | `control_socket` (numbered rule read back off the `config` event) | pass |
| `config.opacity` | — | `control_socket` (multipliers read back; a negative refused whole) | pass |
| `config.idle` | `control_socket` (deadlines read back; negative refused whole) | — | pass (existing) |
| `config.lid` | `control_socket` (action read back; unknown refused) | — | pass (existing) |
| `config.keyboard` | `control_socket` + `msg_cli` (keymap recompiled and read back; a refused layout leaves the old one standing) | — | pass (existing) |
| `config.input` | `control_socket` (per-device entry read back; unnamed device refused) | — | pass (existing) |
| `config.notifications` | `control_socket` (sound/history read back) | — | pass (existing) |
| `config.magnify` | `control_socket` (step/ceiling read back, clamped; non-positive refused) | — | pass (existing) |
| `config.save` | `control_socket` (persistence) | `config-output-ipc` (`config.saved` path, overlay contents, config untouched) | pass |
| `extensions.query` | — | `control_socket` `the_extension_messages_round_trip_over_the_socket` (answers `extensions.list` naming the discovered probe) | pass |
| `extensions.reload` | — | `control_socket` (named reload broadcasts `extensions.changed` with a bumped revision; a malformed id refused) | pass |
| `config.extensions` | — | `control_socket` (disabling the probe removes it and broadcasts `extensions.changed`; an invalid id refused whole) | pass |

Error paths are asserted alongside the success paths above (not as a
separate suite): unknown type over `-t` and over `--raw` (usage errors,
exit 2), missing fields, wrongly-typed fields, fields a message does not
have, handler refusals (exit 1 with the `error` context), and nonexistent
ids (silently ignored, exit 0, still listed/alive). The compositor-side
`error` event for malformed JSON / unknown type / non-string type is
already covered in `control_socket.rs`; it cannot be produced through
`viewport msg`, which refuses those before sending anything.

## Compositor → shell (events)

| Event | Existing integration (before) | New headless test | Result |
| --- | --- | --- | --- |
| `view.added` | `control_socket` (watchdog), `xwayland-float` (subscribe), `view.query` | `view-ipc` (fields) | pass |
| `view.removed` | — | `view-ipc` (after `view.close`) | pass |
| `view.anr` | `anr_dialog.rs` (a window that does not pong is flagged; `view.query` replays the still-flagged window) | — | pass (existing) |
| `view.anr_resolved` | `anr_dialog.rs` (a late pong takes the dialog down) | — | pass (existing) |
| `view.props` | `shell.test.js` only | `view-ipc` (retitle → props + query agree) | pass |
| `view.parent` | — | `xdg_foreign_parent` (real `xdg-foreign-v2` export/import: `set_parent_of` on a mapped child → `{"type":"view.parent","id":<child>,"parent":<parent>}`) | pass |
| `view.configured` | — | `view-ipc` (Foot 1x1 → 6x13; in-minimum silence) | pass |
| `view.focused` | — | `view-ipc` + `shell-session-ipc` | pass |
| `viewport.snapshot.complete` | — | `control_socket` (terminator `seq`, `focused`, `full`; `since` deltas and fallback) | pass |
| `workspace.request` | `workspace.test.sh` | — | pass (existing) |
| `config` | `control_socket`, `msg_cli` | (`view.query` helper) | pass |
| `config.saved` | `control_socket` | `config-output-ipc` | pass |
| `modifiers` | — | `control_socket` (`a_synthetic_logo_key_emits_modifiers_under_auto_bar`: `input.key` keycode 125 under `bar: "auto"` emits `logo` true then false) | pass |
| `session.restore` | — | `shell-session-ipc` | pass |
| `session.lock` | `lock-builtin` (pixels + log) | `shell-session-ipc` (socket fields) | pass |
| `session.lock.error` | `lock-builtin` (stays locked, log) | `shell-session-ipc` (socket event + generation) | pass |
| `session.unlock` | `lock-takeover` (external locker) | — (a correct password needs real credentials) | **not tested (credentials)** |
| `notification.add` | — (centre reads history, not `add`) | `services-ipc` | pass |
| `notification.close` | — | `services-ipc` (sender withdrawal only; dismiss/expire emit no socket close) | pass |
| `notification.history` | `notification-centre` | helper | pass |
| `tray.update` | `tray.test.sh` | — | pass (existing) |
| `tray.menu` | `tray.test.sh` | — | pass (existing) |
| `tray.menu.closed` | — | `tray.test.sh` (the `tray.menu.key` `escape` answer, heard on a subscribed socket) | pass |
| `clipboard.history` | `clipboard.test.sh` | — | pass (existing) |
| `launcher.list` | — | `config-output-ipc` | pass |
| `mpris.update` | `mpris.test.sh` | — | pass (existing) |
| `power.update` | — | `dbus_service_ipc.rs` (mock UPower read after a forced refresh via `config.lid`, `power.update` fields) | pass |
| `osk.wanted` | — | — (needs `zwp_text_input_v3` + touch + `auto`; headless settles `wanted: false` and would only assert the false edge) | **not tested (hardware)** |
| `network.update` | — | `services-ipc` | pass |
| `bluetooth.update` | — | `services-ipc` | pass |
| `status.update` | `control_socket`, `msg_cli` | (`status.refresh` acceptance) | pass (existing) |
| `ai.usage` | — | — (needs configured provider credentials) | **not tested (credentials)** |
| `ai.auth` | — | — (needs a real OAuth flow; `ai.login` refusal is covered) | **not tested (credentials)** |
| `output.layout` | `control_socket`, `output-order` | helper | pass |
| `shell.command` (event) | `control_socket`, `msg_cli` | (`window.fullscreen.set` replay in `view-ipc`) | pass |
| `gesture.begin`/`gesture.update`/`gesture.end` | — | — (need a real touchpad; `gesture.capture` only declares ownership) | **not tested (hardware)** |
| `screencast.pick`/`screencast.pick.done` | — | — (need a portal chooser drawn by a shell; the restore suite drives the portal over D-Bus, not these socket events) | **not tested (chooser)** |
| `screencast.active` | — | `shell-session-ipc` (replay: `active: false`) | pass |
| `shortcuts.pick`/`shortcuts.pick.done` | — | — (need the portal + a chooser dialogue; see `global_shortcuts.rs` for the bus half) | **not tested (chooser)** |
| `shell.reload` | — | `tests/shell-reload.test.sh` (an atomic save of the watched page under `--watch-shell` emits `shell.reload` within 5s) | pass |
| `extensions.list` | — | `control_socket` `the_extension_messages_round_trip_over_the_socket` (answer to `extensions.query`; also replayed by `view.query`) | pass |
| `extensions.changed` | — | `control_socket` (broadcast by `extensions.reload` with the bumped revision, and by `config.extensions` disabling the probe) | pass |
| `error` | `control_socket` (malformed, unknown, bad type) + `msg_cli` (`--raw`) | new error paths via `viewport msg` (exit 2 / exit 1 strings) | pass |

## Documentation gaps closed alongside

`docs/ipc.md` was missing rows for `ai.login`, `shell.exec`,
`status.refresh`, `view.tearing`, `view.idle_inhibit` (shell →
compositor) and `ai.auth`, `ai.usage`, `shell.reload` (compositor →
shell); they have been added. `view.opacity_rule`, `view.tearing`,
`view.idle_inhibit`, `gesture.capture` and `ai.login` were documented
but not offerable by `viewport msg -t` (FIXES 56, now fixed).

A layer surface's menu is unconstrained against the layer's own
rectangle (commit 3370dafd), and that behaviour has no test — a limit on
the client side. An `xdg_popup` reports no
position of its own, so a headless test has nothing on the wire to
assert: the popup sits where the compositor put it and says nothing
about it to anyone. A future test needs a client that reads its popup's
position back — via `xdg_popup.get_geometry` against what the layer
commanded — or a compositor trace assertion that the popup's
unconstrained rectangle is the layer's own rectangle rather than the
toplevel's.
