# FIXES

Every defect found in the code review of this tree, with the fix. One commit
per entry, in the order below unless a later one is a prerequisite. `[x]` means
fixed and committed; the commit subject is named where it is not obvious.

Verification for the whole set: `cargo fmt --all --check`,
`cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`,
and the JavaScript shell suites under `tests/`.

## High — crashes reachable from a client or the shell

- [x] **1. `CaptureOutputRegion` on a removed output panics the compositor.**
  `crates/viewport/src/screencopy.rs:173` returns without initialising the
  `new_id` frame, which wayland-backend treats as a fatal bug. The sibling
  `CaptureOutput` arm at `:124` gets it right. Fix: init a placeholder
  `FrameState` (`copied` set) and `frame.failed()` before returning.

- [x] **2. DRM lease request after GPU removal panics.**
  `crates/viewport/src/handlers/mod.rs:1423` panics when
  `DrmLeaseState::new_with_filter` fails, which is exactly the removed-GPU case
  (`on_gpu_removed` clears `lease_state`). Fix: answer with an empty state
  instead of panicking; never abort a dispatch.

- [x] **3. Dead lock surfaces are walked on every vblank.**
  `state/frame_barriers.rs:185` and `state/frame_clock.rs:90` walk
  `lock_surfaces` without an `alive()` check. Smithay's session-lock
  `destroyed` sets `Defunct` without calling `unlock()`, so a disconnected
  locker leaves dead surfaces until the ~1 s housekeeping sweep — and the next
  vblank panics in `lock_user_data(...).unwrap()`. `render_frame.rs:605`
  already guards. Fix: filter to alive surfaces in both walks.

- [x] **4. xdg resize grab `unset` touches a destroyed toplevel.**
  `handlers/xdg_shell.rs:916` calls `with_pending_state` on `resize_surface`
  when Smithay discards a grab whose focus died. `toplevel_destroyed` never
  clears the grab. Fix: finish/clear the drag and `resize_surface` in
  `toplevel_destroyed`, and guard `unset` with `alive()`.

- [x] **5. `clip_covers` adds untrusted `i32`s unchecked.**
  `views.rs:735` (`clip.x + clip.width`) overflows on a shell-supplied
  `view.layout` clip: debug panic, release misroutes the pointer. Fix: compute
  the bounds with `saturating_add`/`i64`.

- [x] **6. `layout_size` overflows and ignores negative outputs.**
  `state.rs:2418-2427` adds `loc.x + size.w` unchecked and floors at `(0,0)`,
  so `output.configure` with a huge `x` overflows and a monitor at `x < 0`
  falls outside the shell region. Fix: track min and max in `i64`
  (`saturating`), and return an origin-aware extent.

## High — broken behaviour

- [x] **7. The settings overlay is not a patch; it wipes config-file keys.**
  `settings.json` is applied as a second `config::File`
  (`main.rs:377`, `shell_watch.rs`) and `apply_config` resets `tray`,
  `terminal`, `binds`, notification/clipboard history, icon theme, `lid` and
  the cursor keys with `unwrap_or(default)`. One settings-panel save silently
  discards a hand-written `binds` keymap. Fix: merge the overlay into the
  loaded `File` before the single `apply_config`, so absence means "leave it".

- [x] **8. `Stream::node_id` is write-once.**
  `screencast/stream.rs:141,856` never stores the real PipeWire node, so
  `stop_cast` (`state/screencast.rs:127`) never removes a cast (share leaks,
  DMA-BUFs stay pinned) and `remote_point` (`:341`) always fails, so remote
  absolute pointer/touch input is dead. Fix: store the announced node.

- [x] **9. Chromium backend strands events queued during a reload.**
  `viewport-shell-chromium/src/main.rs:205` re-enables `ready` on
  `Page.loadEventFired` without draining `queued`. Fix: drain there.

- [x] **10. CEF backend strands events queued during a reload.**
  `viewport-shell-cef/src/main.rs:523` has the same fault with `QUEUE`. Fix:
  drain and evaluate on `Page.loadEventFired`.

- [x] **11. `click+`/`drag+` leak `SUPPRESSED_BUTTONS`, sticking the next click.**
  `input.rs:1772` suppresses, but the release is consumed by the
  `pending_click` branch (`:1786`) before `release_suppressed`. Fix: release
  the suppression there.

- [x] **12. Input capture leaves held keys held in the seat.**
  `input_capture.rs:1137-1144,1238` moves held keys to `suppressed_keys` and
  then swallows their releases without feeding the seat, so modifiers stick and
  the key is dead afterwards. Fix: feed the release through
  `keyboard.input_intercept(..., |_,_,_| ())`.

- [x] **13. A key held across capture activation never gets its release locally.**
  `input_capture.rs:1241-1249` consumes the transition with
  `update_input_capture_key` and then forwards a second time; Smithay has no
  holder left and forwards nothing. Fix: do not consume it — return `false`.

## Medium

- [x] **14. Overlay `outputs` replaces the whole map.**
  `state/config_apply.rs:444` drops config-file outputs for monitors the panel
  never touched. Fixed together with (7) by a per-key merge.

- [x] **15. `view.close` is a no-op for X11 windows.**
  `apply.rs:130` only calls `toplevel()`. Fix: fall back to `x11_surface()`,
  as `input.rs:2843` already does.

- [x] **16. `initially_allows_capture` fails open on an unsupported regex.**
  `config.rs:1643` returns `false` when the Rust regex crate rejects a
  JS-valid pattern (lookbehind), so a `capture: false` rule stops matching and
  privacy fails open. Fix: treat a build failure as a possible match.

- [x] **17. Local paste after a remote copy serves nothing.**
  `state/screencast.rs:979` records then offers `Owner::History`, but
  `send_selection` serves `clipboard.current()` (`ours`), which `record` never
  sets. Fix: fall back to the newest entry when serving history.

- [x] **18. `Clipboard::ours` is never cleared.**
  `clipboard.rs:200` only clears it if the same text is recorded again, but
  Smithay never reads the compositor's own selection back, so the next
  identical copy is silently dropped. Fix: treat the first client selection
  after a paste as real (`ours.take()` at the top of `record`).

- [x] **19. Notification `owners` grows without bound.**
  `notification.rs:296` inserts per id and only removes on close; history
  eviction never prunes it and ids are monotonic. Fix: drop the owner when the
  history evicts its entry.

- [x] **20. The tray trusts a caller-supplied service name.**
  `tray.rs:373-397` registers arbitrary bus names without checking the sender
  owns them. Fix: for the name form, require `NameHasOwner`/owner == sender.

- [x] **21. Clipboard reads spawn unbounded threads/fds.**
  `clipboard.rs:145` starts a detached reader (and `serve` a writer) per
  request with no timeout or concurrency bound. Fix: drop/replace a previous
  outstanding capture and bound concurrent writers.

- [x] **22. Unfiltered MPRIS signals feed an unbounded queue.**
  `mpris.rs:156` matches only interface/path, and the channel is unbounded.
  Fix: coalesce refreshes (`try_send` on a bounded channel / an atomic flag).

- [x] **23. `Shell::wake_with` can lose the ping silently.**
  `shell.rs:631` uses `try_lock` once. Fix: blocking `lock()`, or retry.

- [x] **24. `inject_pointer` bypasses pointer constraints.**
  `input.rs:751` skips `pointer_constraint`, clamping and drag tracking that
  `pointer_absolute_to` (`:2731`) does. Fix: route through
  `pointer_absolute_to`.

- [x] **25. The shell pointer grab is cleared by any button release.**
  `input.rs:1997` clears one flag on every release. Fix: track the button that
  set the grab and clear only on its release.

- [x] **26. Press/release pairing uses `modified_sym()`.**
  `input.rs:1294,1468` can miss when Shift is released first: stray key-up,
  uncancelled long-press, a `repeating+` timer that never stops. Fix: key the
  bookkeeping by the unmodified symbol.

- [x] **27. Tearing is recorded even when the display refused it.**
  `udev.rs:3421` sets `surface.tearing` regardless of `honoured`, flipping
  frame flags to primary-only. Fix: only set it when honoured, and latch the
  refusal.

- [x] **28. Removing the active headless output leaves `active_output` dangling.**
  `headless.rs:344` does not do the fallback the DRM paths do. Fix: apply it in
  `output_removed`.

- [x] **29. CRTCs of just-unplugged outputs stay reserved for the scan.**
  `udev.rs:2316` builds `taken` from all surfaces before `gone` is removed at
  `:2661`. Fix: process `gone` before the connector loop.

- [x] **30. The seat device is opened and never released.**
  `udev.rs:1897` leaks the libseat device on every open, including failures.
  Fix: keep the fd and `session.close` it when the slot is replaced or the open
  fails.

- [x] **31. servoshell reads the request line unbounded before the token check.**
  `viewport-shell-servoshell/src/main.rs:557`; also its event queue is
  uncapped (`:388`). Fix: bound the request line and the queue.

- [x] **32. Unchecked `stride * height` on a client-influenced stream size.**
  `screencast/stream.rs:82,355,943,1121`. Fix: checked `i64`/`u64` arithmetic
  with a size bound.

- [x] **33. `SelectionTransfer` is never emitted.**
  `screencast/remote.rs:1094` — a remote copy never reached the local
  clipboard. Fixed in `set_selection`: after `SelectionOwnerChanged(true)` it
  now emits `SelectionTransfer` for the best text type the session offered,
  with a fresh serial, from the bus thread that already holds the object
  server. The frontend answers with `SelectionWrite`, whose reader already
  records the data as the local selection. Covered by a test for the mime
  choice and the serial.

- [x] **34. Portal `Session.Close` skips the frontend check.**
  `screencast/portal.rs:931`. Fix: require `called_by_frontend` like the rest.

- [x] **35. `ext-image-copy-capture` uses process uptime for `presentation_time`.**
  `state/capture.rs:744,787`. Fix: `clock_gettime(CLOCK_MONOTONIC)`.

- [x] **36. A second output-management bind cancels the first client's config.**
  `output_management.rs:132` bumps the serial unconditionally. Fix: bump only
  when the head set changed.

## Low

- [x] **37. `commands.js` builds a shell command with `JSON.stringify`.**
  `data/shell/commands.js:894`. Fix: pass the URL as an argv token instead of
  a shell line.

- [x] **38. `inject_key` does `keycode + 8` on an unvalidated `u32`.**
  `input.rs:644`. Fix: `saturating_add`.

- [x] **39. `arm_repeating` can compute a zero interval.**
  `input.rs:2974`. Fix: clamp the interval to at least 1 ms.

- [x] **40. `msg.rs` discovery aborts on a non-UTF-8 directory entry.**
  `msg.rs:1239`. Fix: `continue` instead of `?`.

- [x] **41. `bind.add` is uncapped and O(n²).**
  `apply.rs:693,1640`. Fix: cap the runtime-binding count.

- [x] **42. `settings::save` never fsyncs and uses a fixed temp name.**
  `settings.rs:167`. Fix: write, `sync_all`, rename, fsync the directory; unique
  temp name.

- [x] **43. Relative `wallpaper` resolves against cwd.**
  `config.rs:1195`. Fix: resolve relative to the config file, like `icc`.

- [x] **44. `parse_mode` accepts `NaN`/`inf`.**
  `config.rs:996`. Fix: require finite and positive; use the same parser as
  `pick_mode`.

- [x] **45. `SetScale` accepts `NaN`.**
  `output_management.rs:590`. Fix: `!scale.is_finite() || scale <= 0.0`.

- [x] **46. MPRIS `trim_start_matches(PREFIX)` strips repeated prefixes.**
  `mpris.rs:402`. Fix: `strip_prefix`.

- [x] **47. `wp_color_management_surface_v1` never posts `inert`.**
  `color_management.rs:548`. Fix: `is_alive()` guard before `with_states`.

- [x] **48. A session file with a nested empty split crashes the scrolling layout.**
  `data/shell/session.js:846,918`. Fix: prune empty splits on revive.

- [x] **49. Notification popups have no cap and can be permanent.**
  `data/shell/session.js:450`. Fix: cap the visible stack.

- [x] **50. GTK/Servo buffer inbound events in unbounded channels.**
  `viewport-shell-gtk/src/main.rs:315`, `viewport-shell-servo/src/main.rs:120`.
  Fix: bounded channel.

- [x] **51. Pressing a key on the on-screen keyboard takes the keyboard away.**
  `focus_touch_target` in `input.rs` (finger and pen) and the click's focus
  block land on the shell page and give it the keyboard, so the first tap on
  an `osk` key cancelled the focused field's text-input (the keyboard lowered
  itself) and `osk.key`'s synthetic key then reached the page instead of the
  field. Fix: `shell.overlay` rects carry `keep_focus`, the keyboard's panel
  sends it, and both focus paths move nothing over such a rectangle.

- [x] **52. An X11 window granted fullscreen is never resized.**
  `view_layout` refuses to configure a fullscreen X11 window at all — the
  rectangles a shell animation passes through are ones wine reads as its
  handshake having been refused and drops back out of fullscreen on — and the
  note over that skip, "the request path has already configured it", was only
  ever true for a client that sized its own window before mapping (a wine
  game, `mpv --fullscreen`). A window the SHELL fullscreened — the
  `window.fullscreen` chord, `view.fullscreen` over the socket — was granted
  `_NET_WM_STATE_FULLSCREEN`, the frame went away, and the client stayed
  exactly the size it was: a borderless tile where a covered output should be.
  Found driving Steam Big Picture from the chord. Fix:
  `apply::configure_x11_fullscreen` sends the output's rectangle once at the
  grant — from every way in (`set_view_fullscreen`, `answer_x11_fullscreen`,
  the announce of a pre-map hint), deduplicated against `last_configure` so a
  client already holding it is told nothing — and `view_layout` now also lets
  a fullscreen window's *settled* rectangle through (so one that crosses to
  another output while fullscreen follows it), still skipping every transient
  one.

- [x] **53. Restoring the cursor from a lock's hint aimed at the wrong point
  and announced the move to the game — two bugs, and the second is why an
  X11 game's aim drifts right and down every shot.** `zwp_locked_pointer_v1`
  hints are surface-local — Xwayland's warp emulator of a recentering game
  states where the X server's sprite sits over the wl_surface. First,
  `apply_cursor_position_hint` anchored them at `element_geometry().loc`,
  which is where the *content* is: `Space` maps content at the element's
  placement while the surface is drawn at `placement − geometry().loc`, and
  an X11 window carrying `_GTK_FRAME_EXTENTS` (CS2's) has its content inset
  within its surface by exactly that margin — the restore landed at
  `warp target + extents` instead of at the warp target. Fixing that did
  not stop the drift, because the restore had a second disease: it
  dispatched `pointer.motion` to whatever surface was under the point,
  synthesizing a motion event of `hint − wherever the physical hand left
  the cursor` into the game's stream — measured (+31.4, +11.2) per capture
  in the live CS2 log, always right and down at every recenter, credited by
  the game's event-driven aim once per shot. Native Wayland games never
  touch this path and were fine. Found with `tests/xwayland-warp-hint.test.sh`
  (X11 client fakes the capture dance: hidden cursor + grab + warp; asserts
  the cursor comes back to the warp target *and that exactly one motion —
  the game's own warp — reaches it*, a no-extents phase as control). Fix:
  anchor at the surface root (the placement minus the content offset, the
  `render_location()` formula `Space` hit-tests and renders with), and
  restore with `PointerHandle::set_location` — Smithay's own contract for
  a lock hint: clients are never notified of it (smithay
  `input/pointer/mod.rs`). The game re-centers by its own warp and needs no
  event; dispatching one only injects aim. Third, the capture itself: the
  cursor must stay pinned to the hint stream for the whole capture, not be
  repaired once at its end — Xwayland's warp emulator re-sends the hint on
  every relative motion while a game holds the pointer, and its grab
  mirror tears down and rebuilds mid-dance (`a capture ended` 1ms after a
  lock was seen live), so the one-time restore can fire when the hint was
  already taken and leave the cursor at wherever the hand crept — measured
  (−4,−6)/(−31,−11) offsets from the recenter target in live CS2 logs,
  absorbed into the game's warp-mode bookkeeping as aim per shot. The fix
  pins on every hint (silent again) and re-pins at constraint creation, so
  no capture can drift away from the game's own anchor.

- [x] **54. An X client's emulated input never reached this compositor, and
  both reasons were invisible from here.** Xwayland 23.2 and later can
  translate an X client's XTEST calls into libei events negotiated through
  `org.freedesktop.portal.RemoteDesktop` — the path that lets a controller or
  `xdotool` move the real cursor on a portal-owning desktop, and the second
  exit from X11 that the Steam Deck's uinput bridge exists to substitute for.
  This tree implements the RemoteDesktop half of it in full and had never once
  seen a request, for two independent reasons: the Xwayland spawn never passed
  `-enable-ei-portal`, so the translation did not exist to be asked for; and
  once it did, Xwayland had no session bus to ask on, because smithay spawns it
  with a cleared environment — `PATH`, `XDG_RUNTIME_DIR` and whatever the
  caller adds — and the handshake is a D-Bus conversation that liboeffis
  cannot start without `DBUS_SESSION_BUS_ADDRESS`. Both failures are silent
  from the compositor's side: Xwayland writes its complaint to a stderr this
  spawn discards, and XTEST keeps working perfectly inside X11 throughout, so
  a harness that only checks whether the X pointer moved sees a working system.
  The instrument that finds them is one that waits for the request to arrive
  (an X client emulating a motion, the implementation's own log, and no other
  assumption); the nested harness that did was built on the real chain, with
  the compositor's own Xwayland and a real frontend on a private bus. Fixed by
  passing the flag when the Xwayland on `PATH` advertises it and the bus
  address always, with `tests/xwayland-xtest-portal.test.sh` asserting the
  request arrives, that the offer is the cursor alone, and that it is refused
  when nothing can draw a chooser. Found and fixed with
  `.hermes/plans/2026-10-17_0012-steam-cursor-control.md`. Confirmed live
  (2026-11-12): an `xdotool` motion against the compositor's Xwayland raised
  the portal prompt, and granting it moved the real cursor.

## IPC coverage (found while closing headless gaps, 2026-11-11)

- [x] **55. `config.gaps`/`config.border` apply before validating, so a
  refused message partly applies silently. Fixed:**
  `crates/viewport/src/apply.rs` (the `ConfigGaps` arm around `:856` and the
  `ConfigBorder` arm around `:900`) assigns each valid field to
  `state.config` as it validates it, and returns on the first invalid field
  (`inner -1`, `outer -9`, `radius`/`width` negative) without sending the
  `config` event. A message such as `config.gaps inner 99 outer -9` is
  therefore refused (exit 1, `config.gaps: outer -9`) while `inner` stays
  99 in `state.config`: the shell still draws 12, the next `view.query`
  reports 99, and the two copies diverge for the rest of the session. The
  sibling `config.wallpaper` arm resolves both fields before mutating
  anything, which is the shape these two arms do not copy. `config.gaps`
  and `config.border` are also the only setters whose contract
  ("only the fields given change") is read as atomic by callers.
  `tests/config-output-ipc.test.sh` asserted the atomic outcome (the query
  stays 12/7) as an expected failure. Fixed by validating the whole message
  first (collect, then apply), as `config.wallpaper` does, and only
  notifying when something actually changed; the expected failure is now a
  plain `check` in that suite.

- [x] **56. `viewport msg -t` cannot send five request types. Fixed:**
  `crates/viewport/src/msg.rs` `TYPES` (`:146`) lists 69 messages while
  `viewport_ipc::Request` declares 74; `view.opacity_rule`, `view.tearing`,
  `view.idle_inhibit`, `gesture.capture` and `ai.login` are missing, so
  `viewport msg -t view.tearing ...` (and the other four) exit 2 with
  `unknown message type` (``viewport msg --help` lists them``) without
  sending anything, even though the compositor dispatches all five and
  `viewport msg --raw` delivers them. The
  `the_offered_types_are_the_whole_request_set` test (`:1849`) intends to
  catch exactly this but asserts `TYPES.len() == 69` with a stale comment
  ("`Request` has 69 variants"), so the drift is silent; the reverse
  direction (every `Type` parses) *is* checked above it. Found by
  `tests/view-ipc.test.sh`, `tests/shell-session-ipc.test.sh` and
  `tests/services-ipc.test.sh` (each sent the affected type via `--raw`
  and checked the `-t` form as an expected failure). Fixed by adding the
  five `Type` entries (fields, hints, `provider` in `STRING_FIELDS` and
  `gestures` in `ARRAY_FIELDS`), deriving the set check from `Request`
  itself (as `viewport-ipc`'s `declared_types` does) rather than pinning a
  literal, and turning the expected failures into plain `check`s.

## Field reports

- [x] **57. Cursor grab does not hold at the output edge in FF VII
  Rebirth. Fixed.** Reported against live play (2026-11-12): in FINAL
  FANTASY VII REBIRTH the grab itself takes hold — the cursor is
  captured — but when the pointer reaches the right edge of the screen
  it crosses onto the next monitor instead of staying confined. So
  pointer lock works and pointer confinement does not. The window was a
  native Wayland client doing HDR (`wp_color_management_v1`), not an
  Xwayland one, so the escape is not the Xwayland half of entry 53's
  churn. The hole is activation timing: `new_constraint` activates a
  constraint only when the pointer happens to be over its surface at
  the request, and nothing ever activates it later. A native client
  that asks once while the pointer is not yet over the surface keeps an
  inactive constraint for the whole session, and an inactive constraint
  confines nothing, so the cursor gets a free move at the edge and
  `cursor::clamp` — which only clamps when the target is outside every
  output — lets it onto the neighbour. Fixed by activating a constraint
  this motion has the pointer over (the moment the protocol wants it),
  and — the Xwayland half, kept for the same symptom there — by
  remembering the last resolved confinement (`remembered_confinement`)
  and holding it while the pointer is still inside its region, clearing
  it only on genuine removal (a `PointerLeave` keeps it, so walking off
  and back in does not strand the cursor). `pointer::region_contains` is
  the inside test, with a unit test that it agrees with `confine`
  exactly at the far edges — the column escape starts from.
  Confirmed live in FINAL FANTASY VII REBIRTH (2026-11-12): the cursor
  stays on the monitor through a full right-edge push.

- [x] **58. The integration suite plays sound effects on the host desktop.
  Fixed.** `scripts/integration.sh` (2026-11-12): running the Wayland
  integration suite from an ordinary desktop session audibly triggered
  sound effects on that desktop. The notification-sound path
  (`crates/viewport/src/sound.rs`) connected to whatever PipeWire the
  process could reach — on a desktop, the host's — so every headless
  notification test played through the user's speakers; CI runners have
  no PipeWire, which is why only an on-desktop run heard it. Fixed by
  making `--headless` silent: `sound::Player::for_run` returns no player
  for a headless run, matching what `Player::new`'s comment already
  promised ("a headless session ... makes no noise") and what
  `docs/debugging.md` now records. A nested or DRM session keeps its
  sounds. Covered by a unit test (`for_run(true)` returns `None` without
  touching PipeWire, so it holds with or without a sound server).

- [x] **59. The lock should go black for ten seconds before it locks.
  Fixed.** Requested (2026-11-12) and implemented as `idle.lock_delay`:
  a lock request now blanks the outputs (DPMS off) for the delay and
  only then actually locks, and the value is configurable with zero or
  absent meaning immediate locking as before. It lives in the lock path
  (`state/lock_power.rs`), so every way of asking — idle deadline,
  `session.lock`, lid, `lock` binding — goes through the same delay.
  The countdown belongs to the lock-time idle state rather than a clock
  in the timer that could drift from it: deliberate activity during the
  black phase cancels (and wakes the outputs through the existing path)
  while the release of the chord that asked for the lock does not, and a
  second request inside the window leaves the first countdown alone.
  The timer is orphaned on cancel, exactly as the output-revert
  countdown is, so a stranded tick after a cancel stays out of the way.
  Covered by idle unit tests (delay clamps, cancel, release grace) and
  `tests/lock-delay.test.sh` (session unlocked during black, lock fires
  when it runs out).

- [x] **60. Resize commands cannot move a client that maximized itself.
  Fixed.** The Steam X window asks for `_NET_WM_STATE_MAXIMIZED` on launch.
  The compositor grants it and the shell marks it maximized, and a
  maximized window is rendered pulled out of its column at the whole
  output. The scrolling `Mod4+r` cycle (`layout.column.width`), the
  matching height cycle, and the tiling resize step then change only a
  column the window is no longer drawn in, so the window sat at 100%
  through every press while Big Picture's own rectangle kept answering.
  The first visible symptom in the debug log: the shell asks 1261 (the
  0.5 column) and 4 ms later 2526 (full) with no user input between them.
  Fixed by having a resize command leave maximize first — the resize is
  the user taking the size back from the state the client chose — so the
  cycle reaches the window in the same step. Covered by a shell test
  asserting a client-maximized window loses both the class and the
  compositor state when the width cycle fires. Confirmed live against
  the Steam client (2026-11-12): Mod4+r drops maximize and cycles the
  column.


- [x] **61. A stalled animation strands the compositor at a mid-flight
  rectangle. Fixed.** The geometry pump
  (`data/shell/geometry.js`) stopped sampling after three frames in which no
  window rect changed, and bounded a bout by sixty *frames*. Under VRR at
  240Hz the frame pipeline can pause mid-transition (the frame clock sleeps
  between shell commits); a paused transition changes nothing for three
  frames, so the pump concluded "settled" at 13% into a strip scroll and
  stopped. When the transition later resumed and landed, nothing measured it
  again: the compositor kept drawing the mid-flight scroll — one window in
  the middle of the screen over its neighbour, the next a 170px sliver, the
  full-width column clipped to 1100px — until an unrelated relayout (Mod4
  revealing the bar) re-sent the geometry. Caught live in the traced session:
  heartbeats at t=29578 and t=31578 carry identical sent boxes (scroll ≈1430)
  against DOM rects at the final scroll 2530, with `pump-stop {frames:6,
  idle:true}` 10ms after the FLIP retarget. Fix: the pump now asks
  `document.getAnimations()` whether a strip/window transition is still in
  flight (a paused one is), keeps sampling while it is, bounds bouts in
  wall-clock milliseconds (3s, extended to 10s while in flight) instead of
  frames, and steps through a 100ms timer watchdog when rAF starves; a final
  deduplicated re-report lands 250ms past the ceiling. `cancelFlip` also
  reports the landed rect now. Verified live: 90 pump stops, none with an
  animation in flight, no persistent sent-vs-rect divergence across
  fast-open/fast-close stress; the pre-fix page shows the same stale boxes
  across consecutive heartbeats. The compositor-side wakeup stall (the
  visual pause itself) remains: see `docs/debugging.md`, the frame-clock
  family — the shell now heals the geometry even when the pause happens.
  Tracing: `?vpdebug=1` shell URL (`~/start-viewport.sh`), gated console
  traces in geometry/scrolling/windows/motion plus a 2s heartbeat.

- [x] **62. A column parked off the strip leaks a sliver into the edge gap.
  Fixed.** `reportGeometry` clipped tiled
  windows against the `.windows` border box, which includes the edge-gap
  padding the strip lives inside. A column scrolled just past the content
  edge still intersected that box, so the compositor drew a few pixels of
  the client in the gap — the sliver at the monitor edge in the field
  screenshot, and the "window not in the right place" report. Fix: tiled
  windows clip against the content box (`windowsContentAreaOf`, border box
  less `edgeGapPx`); floating windows keep the border box, their rect is in
  that space. Verified live: a half-width column parked at x=2555 on a
  2560-wide output now reports clip width 0 (was 8). Shell clip tests
  updated to the content edge; all four layout suites pass (4174 checks).

- [x] **63. A suspend under Viewport resumed on the unlocked desktop — the
  only sleep lock was swayidle's, and it ran the wrong locker. Fixed.**
  swayidle binds to `graphical-session.target`, which every Wayland session
  raises, so on a desktop that logs into Viewport it still fired `swaylock -f`
  at its 110s timeout and before sleep — a second locker over a compositor
  that draws its own (`idle.lock_after`, the built-in screen). The NixOS side
  gates swayidle to `sway-session.target` now, which only sway raises. That
  left Viewport with no sleep lock at all: the power menu's Suspend row goes
  straight to logind, and nothing listened for `PrepareForSleep`. A listener
  alone would race the freeze — logind proceeds once its delay inhibitors let
  go — and a `session.lock` poke from outside would arm the cancellable
  `lock_delay` black window, which the first keypress back from resume waves
  away. Fix: `power::watch_sleep`, an always-on thread (the UPower worker is
  off on a desktop with no battery widget and lid ignore, which still
  suspends) holding logind's `sleep` delay inhibitor; on `PrepareForSleep(true)`
  it asks the compositor to lock and drops the inhibitor only after the ack,
  so the lock precedes the sleep. `lock_before_sleep` locks at once — never
  the delay — clears any pending delay tick, and follows the idle lock policy
  (`Settings::locks`), so the deck's `lock_after = 0` still never locks. The
  watch runs only on the DRM backend, the tray's rule: a leftover headless
  instance must not hold the desktop's suspend hostage. The signal rule names
  its sender (`org.freedesktop.login1`), the FEEDS rule against forged
  signals. Unit tests pin the policy and the rule; the lock itself is the
  same `perform_lock` every other way of asking goes through.

- [x] **64. Closing a menu over a captured pointer fired the game's camera —
  the re-aim guard asked the wrong surface. Fixed.**
  `refresh_pointer_focus` skips its synthetic motion when the pointer is
  locked, but it asked `pointer_locked` about `surface_under(location)` —
  whatever the stack now puts under the cursor. A non-passthrough overlay
  opened over the cursor *is* that surface, and it has no constraint: the
  guard read false, the motion went through, the focus left the locked
  surface (`wl_pointer.leave`), and the enter back on close carried the
  cursor's position as an absolute motion. Xwayland hands that to the game
  as aim — a shot fired by closing a menu, the same family as #53 one layer
  up. Caught by `xwayland-capture-overlay` on CI while every local run
  passed: Xwayland delivers the enter's motion ~400ms after the enter, so
  locally it landed just after the test's fixed counting window (timing
  luck, not silence) and on a busy runner inside it. `WAYLAND_DEBUG=1` on
  the compositor shows the whole churn — leave at menu-open, enter+motion
  at close, the motion at the warp target, and at (408, 308) with
  `_GTK_FRAME_EXTENTS` before the mirror corrects. Fix: ask about the
  surface holding the pointer's focus first (`pointer.current_focus()`),
  where the lock lives, and about `under` second for the moment between a
  lock activating and the focus catching up; `pointer_locked` now takes a
  surface rather than a hit-test pair. Verified with a post-close poll that
  counts what the fixed window missed: two stray motions per phase before,
  zero after, both extents modes. The test now counts until the stream
  settles (`motions_settled`) instead of sleeping a fixed window, so a late
  motion is attributed to the phase that caused it rather than slipping
  past the last count — the zero-tolerance assertion is unchanged.

- [x] **65. A shell commit restored the window that had just been minimized.
  Fixed.** Found on CI (2026-11-17): the view-ipc minimized check failed on
  both open dependabot PRs while the same commits passed their push runs —
  and the evidence dump `1a9b631d` added caught the shape: the poll saw
  `minimized:true` once, broke early, and the confirmation query a second
  later said `false`. The state had flipped back. The chain: minimizing the
  focused window drops the keyboard to nothing (`set_view_minimized`), every
  commit on the shell's surface runs the idle floor (`focus_shell_if_idle`,
  `shell_client.rs`), the floor picked the newest mapped window with no
  minimized filter, and `focus_view` is activation, which restores
  (`apply.rs`). On the hosted runner the GTK shell cannot start (bwrap's
  missing loopback — see `.github/workflows/ci.yml`) and crash-restarts
  through the suite, immediate then 1s, 2s, 4s, so a restart's first commit
  landed inside the check's window; the log's `shell 0: its toplevel went
  away` mid-suite is the restart itself. In a live session the same floor
  fires on the page's next redraw after a chord-minimize — the shell never
  reclaims the keyboard when focus drops to zero, so the bounce is latent
  there too, waiting for a clock tick or a notification. The rescue layout's
  focus fallback (`watchdog_fire`) had the same hole for a window minimized
  before anything ever placed it. Fix: both implicit paths only pick windows
  that want the keyboard — `mapped && visible && !minimized` — and with none
  left the existing fallback gives the shell the keys, which is what keeps
  the chords working. Explicit activation (taskbar, foreign-toplevel,
  `view.focus`) still restores, unchanged. Covered by
  `crates/viewport/tests/minimize_idle_focus.rs`: the test binary re-exec'd
  as the shell through `VIEWPORT_SHELL_BIN` commits every 50ms while the test
  minimizes a placed window and asserts it stays minimized, then pins that
  `view.focus` still restores, then minimizes a second window before anything
  places it and asserts the rescue leaves it alone.

## Second audit pass (2026-11-24)

Every defect the second audit pass (`docs/audit-2026-11-24.md`) found in the
code that landed after the first. Base `4b75e40c`.

- [x] **66. `config.save` drops five settings the runtime tier announces.**
  `crates/viewport/src/settings.rs`: the overlay had no field at all for
  `game_mode` (what the `config.game_mode` setter, the bind and the panel's
  toggle move) or for `wallpaper_options` (the write-back path the
  wallpaper-extension section of the settings panel uses), so `config_save`
  (`crates/viewport/src/apply.rs`) could not write either; and
  `settings::apply` copied the saved overlay's `border` and `idle` blocks
  with only the fields those blocks carried the day it was written,
  dropping `border.animated`, `idle.dim_after` and `idle.dim_floor` from a
  file it had just deserialised — the same dropped-copy disease the motion
  tree had. A save followed by a restart reverted all five to whatever the
  hand-written file said, silently. Fixed by carrying the two absent keys
  through the overlay and copying all five on the merge; covered by
  `every_late_arriving_field_survives_the_overlay` and the round-trip
  assertions in `a_saved_overlay_reads_back_whole_through_apply`.

- [x] **67. `config.layout_extensions` validates the path and then stores the
  message's own value.**
  `crates/viewport/src/apply.rs` (the `ConfigLayoutExtensions` arm): it
  called the same resolver the config file uses
  (`crate::config::layout_extension_path`, which resolves a relative path
  beside the config file and hands back the `file://` URL the shell loads)
  but only for its error — the resolved URL was dropped, and the message's
  raw `url` stored, exactly the shape the comment above the loop claims
  cannot happen ("Resolved beside the config file so the file:// the shell
  receives is the same encoding both paths produce"). A relative path over
  the socket reached the shell as a bare `wave.js`, which a `script.src`
  resolves against the page rather than the config directory — the
  extension never loads, with the same silent failure a missing file
  already logs — and `config.save` wrote the raw value into the overlay,
  where no path ever resolves it again. Fixed by storing the resolved URL;
  covered by `a_relative_layout_extension_is_resolved_on_the_socket_too`
  (`crates/viewport/tests/control_socket.rs`), which sends a relative path
  and asserts the announced `config` event carries `file://…/wave.js`.

- [x] **68. The `vcgt` calibration ramp was gated behind the colour pipeline
  it is documented not to need.**
  `crates/viewport/src/state/outputs.rs` (`load_output_icc`): the
  `if !self.cm_enabled` early return sat *above* the `crate::icc::vcgt`
  parse, so with `render:cm_enabled` false the `outputs.<name>.icc` key
  loaded nothing at all — no transform, and none of the calibration the
  key is documented to apply on exactly those terms. Three contracts say
  the ramp is independent of the pipeline: the `icc` key's own doc
  ("which is the one part of ICC support that does not need a
  colour-management engine: it is a table, not a transform"),
  `docs/configuration.md` ("its calibration ramp still is, because that
  is a KMS gamma ramp rather than part of the pipeline") — and the
  comment inside the gate itself, which described the ramp as applying
  while the code returned above it. Fixed by reading and storing the ramp
  before the gate, and programming it on the gate's own exit; the wiring
  is pinned by `the_calibration_ramp_is_read_before_the_pipeline_gate`,
  the source-order test style the modeset promise in the same file
  already uses.

- [x] **69. A cube change never drew the frame that would show it.**
  `crates/viewport/src/state/outputs.rs` (`load_output_icc`): the vcgt half
  of a profile is programmed into the CRTC and shows at once, while the
  baked cube reaches the screen only through a frame the renderer draws —
  and nothing in the load marked one. A config reload that changed
  nothing but the profile left the two halves in visible disagreement on
  an otherwise still desk (the calibration visibly moved, the transform
  that compensates for it waited for whatever happened to draw next), and
  a profile that no longer described a transform left the old cube's
  pixels on screen the same way. Fixed by marking `needs_render` when the
  cube map changes, both directions; pinned by
  `a_cube_change_marks_a_frame` beside the source-order tests above.

- [x] **70. The typed CLI cannot send three fields the setters accept.**
  `crates/viewport/src/msg.rs`: the `config.border` row listed only
  `radius`, `width` and `smart`, and `config.idle` only `lock_after`,
  `blank_after`, `lock_delay` and `lock_command` — so
  `viewport msg -t config.border --animated true` and
  `viewport msg -t config.idle --dim_after 120 --dim_floor 0.25` were
  refused with "has no field" before anything was sent, while the
  compositor's arms have handled all three since they landed
  (`apply.rs`'s `ConfigBorder`/`ConfigIdle`) and `--raw` could send them.
  The same drift in `docs/ipc.md`'s rows: the request-table commit that
  documented `config.game_mode` and `config.wallpaper_options` checked
  the *types* against `Request`, but no test ties a row's *fields* to the
  variant, which is how the drift stayed silent — the FIXES #56 story one
  level down. Fixed in both places, pinned by the examples in
  `config_shell_setters_build_their_fields`.

- [x] **71. Unplugging a monitor orphaned the widgets mounted on its bar.**
  `data/shell/outputs.js` (the removal loop): the loop stops the film,
  clears the wallpaper extension, closes the calendar, drops the OSD,
  rehomes the notifications and forgets the overlays — and then removed
  the output element with every custom widget still mounted in its bar,
  so no widget's `destroy` ever ran on the one removal path that never
  revisits the element. A widget that did what the contract advises in
  `mount` ("a timer, an observer, a live subscription" is what destroy
  is documented to undo) kept all of it after the monitor went, and a
  replug mounted a fresh instance beside whatever was left running.
  Fixed by walking the output's widget slots through `clearCustomWidget`
  before the element goes, beside the wallpaper twin it matches; covered
  by the unplug case in the custom-widget block of
  `tests/shell.test.js`, which also pins that the surviving monitor's
  widget is untouched.

- [x] **72. A shell overlay rectangle at the wire's floor killed the frame
  build.** `crates/viewport/src/apply.rs` (`ShellOverlay`/`ScreencastRect`):
  the rectangle the shell floats above the windows arrived as bare `i32`s
  with no bound anywhere — `saturating_add` kept the page-origin
  translation from overflowing, but the frame build then subtracts the
  output's own origin from the rectangle's in raw `i32`
  (`state/render_frame.rs`'s overlay translation), so a rectangle at
  `i32::MIN` against a monitor at a positive origin — the ordinary
  side-by-side layout, reached by any shell that miscounts a
  notification's position — was a subtraction that panicked in a debug
  build and wrapped in a release one, taking every later frame build with
  it. Both arms now keep their rectangles inside the same ±2^20 bound
  `output.configure` already keeps every monitor inside, by the same
  `layout_rect_ok`; a rectangle outside it is dropped exactly as a
  zero-sized one already was. Proven over the wire by
  `tests/crash_probes.rs`, which drove the panic at
  `render_frame.rs:701` before the fix and pins the frame build
  surviving it after.

- [x] **73. The typed CLI quotes the wallpaper extension's options into a
  string.** `crates/viewport/src/msg.rs`: the global `STRING_FIELDS` table
  carried `options` for the keyboard block's xkb spelling, and the name
  collision meant `viewport msg -t config.wallpaper_options --options
  '{"duration":30}'` sent the object as the *text* `'{"duration":30}'` —
  while the request field is typed `serde_json::Value`, `docs/ipc.md`'s row
  says "as JSON", and the socket test
  `config_wallpaper_options_carries_the_object_through` pins the object
  shape. The extension — the only reader of the value — was handed a
  document it cannot parse, from the one path the settings panel's
  write-back has from a terminal. Fixed by moving the xkb `options` into
  `config.keyboard`'s own per-type `strings` — the same mechanism the
  tray's `id` and the rule setters' `rules` already use for exactly this
  shape of clash — pinned by both spellings in
  `config_shell_setters_build_their_fields`.

- [x] **74. A layout clip with a negative width, or a frame rectangle at the
  wire's floor, killed the frame build.** `crates/viewport/src/apply.rs`
  (`view.layout`) and `crates/viewport/src/state/render_frame.rs`: the
  clip was honoured exactly as sent down to *negative* dimensions, and
  the renderer builds the clip's rectangle with a `Size` that is only
  ever non-negative — so `view.layout` with
  `"clip":{"width":-5,"height":100}` panicked the frame build in a debug
  build (reproduced over the wire at smithay's `Size::new` assert) and
  built a rectangle whose far edge was below its origin in a release
  one. The frame rectangle fared no better: never bounded anywhere, its
  coordinates reached the redaction bounds' raw `i32` subtraction of the
  output's origin, so a frame at `i32::MIN` on a monitor at a positive
  origin panicked there (reproduced at `render_frame.rs:422`). A
  negative clip now means exactly what the documented empty one means —
  "none of this window" — and is clamped to it on the way in
  (`usable_clip`); a frame outside the accepted layout is dropped with a
  word, the same way a clip that cannot meet its window already was, so
  the window is still placed. Both pinned by the clip-and-frame case in
  `tests/crash_probes.rs` and by
  `a_negative_crop_is_the_empty_one_rather_than_a_poisoned_rectangle`.

- [x] **75. Every copy a client queued was served in one pass, with no
  cap.** `crates/viewport/src/handlers/mod.rs` (`queue_copy`) pushed every
  `zwlr_screencopy_v1` copy onto `pending_copies` with no bound, and the
  service pass in `state/capture.rs` took every entry for the output and
  composited it offscreen and read it back, one after another. One client
  may ask for thousands in a single flush — the protocol has no flow
  control — and the main loop then spends frame after frame on a backlog
  nobody will look at while input and every other client wait behind it: a
  session that has stopped answering without having crashed. The
  `ext-image-copy-capture` door (`pending_capture_frames`) had the same
  shape and the same cost per entry. Each queue now holds at most eight
  entries — per output for copies, across sessions for frames — and an
  entry past the bound is told `failed`, the protocol's own word for a copy
  that will not be served, rather than held. Proven by
  `a_flood_of_queued_copies_is_refused_not_served` in
  `tests/crash_probes.rs`: thirty-two copies of one buffer in one flush are
  refused past the bound, the session survives, and an ordinary capture is
  still served; with the bound removed the same probe serves all
  thirty-two.

- [x] **76. The lock screen was drawn once per lock and never followed the
  outputs.** `data/shell/lock.js` built its panes from the outputs as they
  stood when the lock arrived, and nothing re-rendered them: Rust re-sends
  the lock only from a session query, while a monitor unplugged, a mode
  applied or a layer surface arriving announces only `output.layout`. A
  screen that dropped or a layout that moved while locked could leave the
  password box off every visible output — a locked session with no way in
  but another VT. The layout announcement now re-renders the panes,
  preserving the typed password and the last refusal; the redraw is keyed on
  the output rectangles and the active output, so a layer-shell change that
  moved nothing does not take the caret. `data/shell/lock.js`,
  `data/shell/commands.js`; pinned by the lock block in
  `tests/shell.test.js`.

- [x] **77. A monitor that dropped and reconnected forgot its
  workspace.** `data/shell/outputs.js` gave every newly created output
  record `startingWorkspace`, and a DPMS wake deletes the record and
  announces the same name back (docs/ipc.md's DisplayPort note), so the desk
  came back on the starting workspace while the one it was showing was
  hosted by nobody — and the next session save wrote the reset down, making
  the loss permanent. The workspace a name was last showing now outlives the
  record and is restored on re-add, unless another monitor has claimed it in
  the meantime. `data/shell/outputs.js`, `data/shell/session.js`,
  `data/shell/state.js`; pinned by the restore-drop-re-add case in
  `tests/shell.test.js`.

- [x] **78. Every layout announcement tore down and re-applied every
  wallpaper extension.** `data/shell/commands.js` sends `view.query` on
  every `output.layout`, the answer carries `config`, and the wallpaper arm
  ran the old `clear` then `apply` unconditionally — where `syncCustomWidget`
  already guards on a selection key. Rust announces the layout from every
  layer-shell change, so an unrelated overlay restarted the background's
  animation, re-applied its options and re-rasterised a frame. The selection
  is now keyed per output (extension, resolved descriptor, options as text)
  and skipped when unchanged; a descriptor that registers late still mounts.
  Pinned by the wallpaper block in `tests/shell.test.js`.

- [x] **79. A refused `config.save` was drawn as the standing "not saved
  yet" hint.** `data/shell/settings.js` set `settingsSaved = null` and sent;
  the footer renders null as the hint, and the shell's `error` case only
  logged. A save that failed (no config path, read-only home, full disk)
  looked exactly like one that had not been tried, so the user walked away
  believing the settings were on disk. A `config.save` refusal now sets its
  own error state and the footer says "Not saved: <the compositor's
  words>", cleared by the next attempt and by a successful save. Pinned in
  `tests/shell.test.js`.

- [x] **80. Quitting lost the last second of arrangement.** `session.save`
  is debounced one second; `data/shell/power.js` sent `quit` immediately and
  the compositor exits without ever asking for the file, so a window closed
  in that second came back as an unclaimed slot and one opened came back
  unplaced. The debounce now has a flush: quitting, powering off and
  rebooting write the pending arrangement before the message that ends the
  session, and `pagehide` does the same for a page being torn down. Pinned
  in `tests/shell.test.js`.

- [x] **81. HDR could be switched on for a renderer with no colour
  pipeline.** `state/output_controls.rs`'s `set_hdr` and `hdr_capable` asked
  `render:cm_enabled` and the connector, never the renderer, while the
  BT.2020/PQ conversion is Vulkan-only and GLES's `ColourSettings` is two
  empty functions. A session that fell back to GLES (a VM,
  `VIEWPORT_RENDERER=gles`, a failed bring-up) programmed the panel into PQ,
  lit it with an SDR image, recorded the output as HDR and told every client
  and the shell so — washed out until switched off, with nothing saying why.
  `Gpu::colour_managed` now answers the question, both the session-level
  capability and the per-card check ask it, and `auto_hdr` follows the
  capability. Pinned by
  `hdr_is_refused_when_the_renderer_has_no_colour_pipeline`.

- [x] **82. A shell restart printed a 0-fps second.** The two restart paths
  (`state/shell_lifecycle.rs`, `shell_client.rs`) zeroed `shell_frames` and
  cleared the pacing ring but left `shell_rate_mark` holding the old page's
  total, so the first window afterwards was a subtraction from a count that
  no longer existed, printed beside the new ring's count — the pairing
  docs/benchmarks.md promises. Both resets now clear the mark with the
  count; pinned by `every_shell_frame_reset_also_resets_the_rate_mark`.

- [x] **83. A config reload reverted the lid policy the socket had
  set.** The lid block in `state/config_apply.rs` took its `None` arm — the
  file names no `lid` — straight to `default_for(...)` and applied it,
  unlike every other runtime-settable block, and the carried name only
  changed on the named path, so the announced config kept the old value. A
  laptop kept awake with the lid shut by `config.lid --action ignore` locked
  or suspended again after any reload while the panel still showed
  "ignore". The startup default now lives in `main` before the file is
  applied; a load applies only a `lid` the file names. Pinned by
  `a_reload_only_applies_a_lid_the_file_names`.

- [x] **84. `config.save` could not record a clear.** The overlay
  construction wrote `layout_extensions: None` and `workspaces: None` when
  the live sets were empty, and absent means "leave what the file said", so
  clearing the rules or the extension registry and pressing Save brought
  them back from the file at the next start — the failure FIXES #66 fixed
  for five settings, one key generation later. Both are written as empty
  collections now; pinned by
  `a_cleared_registry_and_rule_set_are_saved_as_empty_not_absent`.

- [x] **85. A locked session still acted on five requests.**
  `apply.rs`'s locked gate refused a hand-picked list, and the acting
  requests added since — `view.close`, `output.configure`, `tray.activate`,
  `tray.menu` and `notification.action` — were not on it, though the gate's
  own doc claims the wider rule. A trusted-but-wrong sender could close the
  focused window, reconfigure a monitor or fire a notification's action
  behind a lock. All five are refused now, and the family has the test it
  never had: a walk over every `Request` variant fails on one that is
  neither refused while locked nor allowed with a written reason
  (`every_request_is_refused_while_locked_or_allowed_on_purpose`).

- [x] **86. Nothing tied a `viewport msg` row's field list to its
  variant.** The row fields were hand-written strings and the completeness
  test derived only *type* names from `request.rs`, which is how FIXES #56
  and #70 stayed silent until a user hit them. A source walk now reads every
  variant's serde field names — through `#[serde(flatten)]`, the nested
  `ViewLayout`/`OutputConfigure` shapes and the geometry `PartialBox` — and
  compares them against the row, with an explicit list for the JSON-blob
  fields whose spelling is part of their type. `crates/viewport/src/msg.rs`.

- [x] **87. `docs/ipc.md`'s event rows lagged the wire.** `view.props`
  omitted `icon` and `content`, `status.update` omitted `mounts`,
  `view.layout` omitted `square`, and the drift test the docs never had
  found four more on `view.added` and `screencast.pick`. An alternative
  shell — the audience docs/stability.md names — could not implement
  content-type rules or the per-mount disk widget and drew smart-radius
  windows with cut corners. The rows now name every serialized member, and
  a test holds each row to the fields its variant sends, so the next added
  field cannot go unnamed. `docs/ipc.md`, `crates/viewport-ipc/src/lib.rs`.

- [x] **88. `docs/ipc.md`'s "what is written" list omitted the two newest
  settings.** The one user-facing statement of what survives a restart
  named 36 keys and stopped; `wallpaper_options` and `game_mode` were
  missing. The list now names them and a test compares it with the overlay's
  serialized keys. `docs/ipc.md`, `crates/viewport/src/settings.rs`.

- [x] **89. The docs promised a tolerance the parser never had.**
  `docs/ipc.md` said a wrong-typed member "is treated as absent, so it takes
  the documented default", and `docs/stability.md` listed that among the
  contract's tolerance rules — but the parser is a plain serde
  `from_slice`, which refuses the whole message, and the crate's own test
  pins the strict rule. The documents now say what happens (the message is
  refused and the error names the type) rather than a defaulting behaviour
  nobody implemented. `docs/ipc.md`, `docs/stability.md`.

- [x] **90. The backends walked client surface lists without the live
  filter.** The state's per-frame walks keep only `alive()` surfaces
  (FIXES #3), and a guard test asserted it — over two files, while
  `udev.rs` and `winit.rs` walked the same shell and wallpaper lists raw in
  eight places. A destroyed shell or wallpaper surface reaching a
  presentation-feedback, dmabuf-feedback or frame-callback pass panics in
  Smithay the same way it does anywhere else. All eight walks now go through
  `live_surfaces`, and the guard test names both backend files so the next
  one cannot be added raw. `crates/viewport/src/udev.rs`,
  `crates/viewport/src/winit.rs`, `crates/viewport/src/state/frame_barriers.rs`.

- [x] **91. The exit restore never ran on the way out.** The fork's restore
  lived only in `Drop for AtomicDrmDevice`, and a real exit does not reach
  that `Drop`: the device sits behind an `Arc` that a detached thread or a
  stored handle can keep alive past the compositor's teardown, so the
  process left through `_exit` with the device still active and nothing
  restored. Measured on a Steam Deck with an instrumented build — state
  dropped, event loop dropped, device still `active = true`, no restore
  line — and the *old* build produced no `EINVAL` in the same run either,
  because its commit was never attempted: the fifth patch had the right
  commit and the wrong trigger. The fork now exposes
  `DrmDevice::restore_previous_state` (`&self`; everything it reads is
  immutable, `f20aafb0` on `atomic-exit-restore`), and `run()` calls it
  after stopping the shells and before the state goes; the active flag
  makes the eventual `Drop` a no-op. Verified on the Deck with
  `scripts/restore-proof.sh`: the restore line is logged, the commit is
  accepted (no `EINVAL`), and a 3000 K night-light LUT held live at quit
  goes with it. The console's colour on the returning VT is the visual
  half a person confirms.

- [x] **92. A superseded locker was never told its lock was over.**
  `handlers/session_lock.rs` replaced `accepted_lock` when an undrawing locker
  lost the session, and `state/lock_power.rs` dropped it when the built-in lock
  took over, but neither sent `ext_session_lock_v1.finished`. Smithay sends that
  event from `SessionLocker::drop` only for a lock refused *before* confirmation,
  so a locker that had received `locked` waited forever after a takeover. Both
  paths now retire the old object with `finished` before installing the new
  owner. Surface ownership still excludes its frames and keyboard, and Smithay
  still answers its later `unlock_and_destroy` with `invalid_unlock`. Pinned by
  the no-surface, empty-surface, stale-draw, stale-unlock and built-in takeover
  cases in `tests/lock-lifecycle.test.sh`.

- [x] **93. A committed buffer did not count as `already_constructed`.**
  Smithay's `src/wayland/session_lock/lock.rs:70-76` checks only the pending
  and current buffer assignments. On a surface with no role yet, a just-committed
  buffer can have left pending without reaching current, so `get_lock_surface`
  was granted even after a roundtrip. Viewport's existing pre-commit hook now
  records that a buffer commit happened and `handlers/session_lock.rs` answers
  `already_constructed` before adopting the surface. The upstream patch should
  set the same per-surface construction bit in `wl_surface.commit`
  (`src/wayland/compositor/handlers.rs:270-283`) and test it at the lock.rs site;
  that also covers an already-refused lock, whose `done` gate skips Viewport's
  callback entirely. The accepted-lock path is pinned by `already-committed` in
  `tests/lock-lifecycle.test.sh`.

- [x] **94. The headless frame timer never presented lock surfaces.**
  `headless.rs` sent frame callbacks to windows, the shell and wallpaper but
  not to `lock_surfaces`, the fourth collection the DRM and nested backends
  walk. A headless lock client therefore waited forever after its first buffer,
  and a refused or superseded surface could not be distinguished from the
  accepted one by presentation. The timer now sends callbacks through
  `live_lock_surfaces()` on every virtual output. Pinned by the accepted,
  refused and stale-surface frame-callback assertions in
  `tests/lock-lifecycle.test.sh` and the strengthened `lock-takeover` test.

## Pointer capture pass (2026-11-26)

The defect a desk note named — "pointer lock doesn't auto release" — rather
than an audit: it was found by using the compositor, and the proof is a probe
against a real client. Base `e1b95a6d`.

- [x] **95. A pointer lock outlived the window that asked for it.**
  `zwp_pointer_constraints_v1` lets the compositor end a lock at any time and
  tells the client with `unlocked`; nothing in this tree ever called
  `deactivate`. The omission is a consequence of a deliberate promise:
  `ViewportState::refresh_pointer_focus` (`crates/viewport/src/state.rs`)
  refuses to re-aim a captured pointer, because a position is aim to the
  client that asked for one, and that is the property `FIXES` #64 exists for.
  The motion it skips is also the `wl_pointer.leave` Smithay ends a constraint
  on (`src/wayland/seat/pointer.rs:283-297` in the fork), so a lock was ended
  by the client destroying it and by nothing else. Every other way the desk
  moves on — the shell hiding a window (`view.visible:false`, which is what a
  workspace switch and a minimized window send; `data/shell/geometry.js`), the
  keyboard going to another window, the overview or a launcher — left the
  capture standing: the cursor stayed hidden, the next click landed in a
  window that was no longer on screen, and the client that could give the
  pointer back no longer had the keyboard to be asked for it.

  Fixed in `state.rs` by `end_pointer_capture`, which sends `unlocked` for an
  active locked constraint, and the callers that say when one is over:
  `release_capture_of` for a window the shell puts away (the
  `view.visible:false` arm and `set_view_minimized`, both in `apply.rs`),
  `end_capture_if_keyboard_left` for the keyboard moving to another window or
  to a surface that is not a window at all, asked at the top of
  `refresh_pointer_focus` and after `focus_view` (`apply.rs`), the overview
  arm, and `focus_layer_if_exclusive` (`handlers/layer_shell.rs`); and
  `release_any_capture` where the desk is handed to the page rather than to
  any window. `may_capture` is the half that makes it stick: the motion path
  activates an inactive constraint by design (that was #57's fix, and it is
  what keeps a lock asked for before the pointer arrives working), so a lock
  ended by the compositor would be re-taken by the next motion over the same
  window without it. `keyboard_holder`'s three answers are the whole policy —
  a capture is kept while its window has the keyboard or is still what the
  pointer is over, so a menu opening over a captured game does not end it
  (`FIXES` #64), and ended once the keyboard is elsewhere or on the page.

  **How it was verified.** `crates/viewport/tests/pointer_lock_release.rs`, a
  dual-mode `harness = false` test like `confine_pointer_rule`: a real
  `wayland-client` toplevel locks on `wl_pointer.enter`, reads `locked`,
  `unlocked` and the pointer's leave, and the test drives the desk over the
  control socket — `view.layout`, `view.focus`, `view.minimized`,
  `view.visible`. On the parent it fails at the first put-away ("minimizing a
  captured window left the lock held"); on the fix all four checks pass, one
  of which pins the opposite property: an unrelated relayout under a held
  capture hands the client neither a leave nor a position. The neighbouring
  pointer suites (`confine_pointer_rule`, `minimize_idle_focus`,
  `cursor_workspace_warp`, `windows_out_fade`) are unchanged and green.

- [x] **96. A virtual-keyboard keymap could fault the compositor with
  `SIGBUS`.** Smithay's `src/wayland/virtual_keyboard/mod.rs` mapped the
  client-supplied fd for the client's unsigned `size` and parsed the mapping.
  A length past EOF faults rather than returning an error, and checking the
  length before retaining `mmap` would still race a client-side truncate
  because SCM_RIGHTS shares the open file description. The fork now rejects
  zero and over-1-MiB keymaps, requires a regular file whose length covers the
  declaration, copies exactly that many bytes from offset zero, and compiles
  the owned UTF-8 buffer with `Keymap::new_from_string`. Eight Smithay unit
  tests cover the reported `u32::MAX` length, EOF and truncation cases,
  write-only and non-regular descriptors, invalid text, offset-zero semantics
  and ignored trailing bytes. Fixed in the Smithay fork at `e61b7f7a`; both
  Viewport Smithay pins and the lockfile now name that commit.

- [x] **97. A paste out of the picker served the newest entry instead of the
  text that was picked.** `Clipboard::record` retired the paste mark (`ours`)
  on any arriving capture, and a capture is not the event that ends the offer.
  A client's selection is captured from an idle after `new_selection` and read
  back on a reader thread, so a capture begun *before* a picker paste lands
  after it: `take` had just made the picked entry the offer's text and the
  seat went on advertising the compositor's `Owner::History` offer, but the
  late capture cleared the mark and `paste_text` fell through to
  `entries.first()` — the client that pasted got somebody else's text, and a
  blank capture from before the paste did the same.
  The mark now lives exactly as long as the offer it belongs to. `offer_made`
  is called by `offer_clipboard` and spends a mark naming a text the new offer
  does not carry (a remote session's copy fills the history without a picker,
  so the offer is the newest entry); `offer_ended` is called by
  `SelectionHandler::new_selection` — a client's copy, a clipboard manager's,
  or a client giving the selection up — and by Xwayland's `new_selection`,
  which sets the seat's selection without going through the Wayland handler.
  `record` no longer touches the mark: an identical copy while the offer is
  live is still that offer and is not re-recorded, while a fresh copy of the
  same text is recorded once the clipboard changes hands, which is the property
  `FIXES` #18 asked for. Guard tests
  `clipboard::tests::a_capture_that_lands_after_the_paste_leaves_the_offer_alone`,
  `a_blank_capture_that_lands_after_the_paste_leaves_the_offer_alone`,
  `a_replaced_selection_ends_the_paste_mark`,
  `an_offer_serves_the_newest_entry_when_the_mark_names_an_older_one` and
  `handlers::selection::tests::a_paste_is_served_the_live_offers_text`: the
  first two fail on the unmodified logic (`left: None, right: Some("older")` —
  the offer had nothing of its own left to serve) and pass on the fix.

- [x] **98. A layout with none of the keys the restore path reads replaced a
  good one.** `session::check_layout` accepted any JSON object, so
  `viewport msg session.save --state '{}'` — a page that serialised the wrong
  thing, or a script — wrote over the stored layout with a document
  `data/shell/session.js` restores as nothing: `restoreSessionImpl` returns
  unless the top-level `version` is `1` and takes its trees from
  `saved.workspaces`. The file kept its bytes and the desktop came back empty,
  which is the loss the empty and truncated refusals beside it already exist to
  prevent. `check_layout` now requires a top-level `version` of `1` and a
  `workspaces` object; the rest of the document is still not looked into, so
  unknown keys survive a rewrite untouched. Pinned by
  `session::tests::session_recovery_refuses_a_document_without_the_keys_the_restore_reads`,
  which fails on the unmodified check (`{}` saved) and passes on the fix.
  *(D6 later narrowed the compositor's half to the `version` header alone —
  `check_layout` neither requires nor reads `workspaces`, which is the shell's
  to refuse on restore; the test is now
  `session_recovery_refuses_a_document_without_a_version_header`.)*
