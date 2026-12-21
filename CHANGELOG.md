# Changelog

All notable changes to this project are documented here.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Releases are tagged `vX.Y.Z`. The list below starts at the release the tree is
currently cut from; earlier history lives in `git log`, which this file exists
to summarise rather than to duplicate.

## [Unreleased]

### Added

- `viewport mcp` is a persistent stdio MCP server on one control-socket
  connection, exposing `capture`, `screenshot`, `click`, `scroll`, `type`,
  `key`, `set_value`, `move`, `wait_for`, `run_steps` and `capture_after`.
  `capture` mints a `snapshot_id`, focused view, per-window tokens
  (`sXXXXXXXX:ID`) with the compositor's trusted rect and pid, `since` diff
  reads, and honest `stale_token` / `stale_snapshot` / `session_locked`
  refusals; window-token input focuses the window and injects through the
  seat (`path: foreground`, `verified: false`). `view.query` now ends with
  `viewport.snapshot.complete` carrying `seq` and `focused`, and trusted
  readers get `rect` and `pid` on `view.added`.
- AT-SPI element tokens in `viewport mcp`: captures attach each window's real
  accessibility tree (`elements`, `role`/`name`/`actions`/`value`/`text`) with
  per-element tokens (`sXXXXXXXX:ID:eN`), correlated from the compositor's
  trusted pid through `org.a11y.Bus` and `GetConnectionUnixProcessID`.
  `click(element=...)`, `type(element=...)` and `set_value(element=...)` act in
  the background (`path: ax`) and report `verified: true` /
  `effect: confirmed` only after a fresh accessibility read-back; absent bus
  or app degrades to `elements: []` with `a11y_unavailable` / `a11y_no_app`
  instead of failing or hanging.
- `scripts/bench-cua-mcp.py`, a headless benchmark comparing the Node
  `mcp-viewport` path against the bridge and bridge+AT-SPI on the same GTK4
  fixture. `docs/cua-efficiency-benchmark.md` records the measured tables
  (bridge 0 child spawns / 7.4 ms vs Node 18 spawns / 423.0 ms on the scripted
  task; AT-SPI 0 spawns / 930.6 ms with read-back verification), and
  `docs/cua-model-comparison.md` notes what the bridge borrowed from
  cua-driver and where it differs (pid trust, no per-window background
  pointer).

### Fixed

- Menus and other popups belonging to a floating window now draw above its
  border sides instead of being painted over by the border stripe. A
  non-finite or negative policy opacity also falls back to the default instead
  of feeding `NaN` into the renderer's opacity arithmetic.
- Touch and tablet taps focus managed X11 windows rather than mistaking them
  for override-redirect windows. X11 fullscreen, maximized and hidden state is
  now answered only on real transitions, including transitions initiated by
  the shell, and maximize/minimize requests look up the intended X11 view.
- Synthetic button injection now releases input grabs while locked, touch
  injection uses the lock-aware helpers, and tablet motion/proximity and drag
  starts are guarded while locked. Tablet actions in a locked session no
  longer count as deliberate user activity.
- The built-in lock zeroes and frees partially allocated PAM response buffers
  on an allocation failure, and handles a null dynamic-loader error pointer
  instead of constructing a C string from it.
- Forcing GLES no longer requires `libvulkan.so.1`. A Vulkan-to-GLES fallback
  now recomputes dmabuf feedback and capture capability, and removes the
  background-effect global when the surviving renderer cannot provide blur,
  rather than leaving clients with the old renderer's advertised features.
- Renderer and device recovery restores output gamma and HDR state, and an
  inactive DRM device is skipped before rendering. Recovery also carries the
  reopened device's updated backoff state instead of making a pacing decision
  from the pre-reopen slot.
- D-Bus work that could wedge a worker now has deadlines and reconnect paths:
  GlobalShortcuts signals, portal and ScreenSaver connection setup,
  NetworkManager connect/disconnect/radio operations, and the power/logind
  sleep watcher. A disconnected NetworkManager or power worker exits cleanly
  and can be spawned again by the next request.
- GlobalShortcuts persistence uses a unique mode-0600, no-follow temporary
  file, refuses symlink targets, and fsyncs both the file and its parent
  directory. Saves share a bounded writer, repeated idle-activity simulation
  is coalesced, and GlobalShortcuts and ScreenCast session tables are capped
  at 32 entries with the protocol's failure response at the ceiling.
- Tray menu updates and repeated registrations are coalesced instead of
  growing an unbounded worker queue, and D-Bus deadline waits share one timer
  thread rather than leaving a sleeping thread behind for every fast reply.
- The servoshell event log and returned batches are bounded by bytes as well
  as item count. Transient HTTP accept failures back off, permanent listener
  failures stop the accept loop, embedded Servo queues live events during a
  drain, and GTK, Chromium and Servo rate-limit queue-full warnings.
- Graceful shutdown drains pending asynchronous `settings.json` writes before
  the compositor's final `_exit`, so a last-moment `config.save` is not lost
  behind the settings writer's queue.

### Changed

- Rendering and frame pacing avoid repeated work on hot paths: the shell
  DMA-BUF is imported once per unlocked render pass, surface-tree traversal
  reuses its output buffers and avoids double-locking surface state, popup
  alpha maps are shared, frame-barrier walks short-circuit once waiting is
  known, and empty VRR/damage cases return before allocating.
- Background-effect commits compare raw blur-region operations before cloning
  or resolving them. Region subtraction uses inline rectangles and reused
  scratch storage, and elements rejected by the effects budget no longer
  allocate their region lists first.
- Cross-GPU cache hits skip dmabuf-format queries and allocator construction,
  common buffer keys keep up to four planes inline, and single-GPU DRM render
  passes avoid secondary-GPU temporary lists. Connector scans defer naming
  work for connector-less devices, and nested WPE startup reuses the resolved
  EGL render node.
- The shell skips duplicate relayouts and settings redraws for an unchanged
  config, writes only changed output styles, and caches bar, keybinding,
  wallpaper and animated-border rebuild inputs. Session-restore map walks
  apply their entry budgets before materialising values.
- `config.save` prepares and validates the overlay on the caller thread, then
  coalesces the atomic write, fsync, rename and directory fsync on a bounded
  per-path writer. Immediate validation and enqueue failures are still
  refused; a later worker failure is logged and leaves the previous file
  untouched. Unchanged extension roots skip directory rescans, no-op extension
  updates do no rescan, and unchanged cursor themes are not rebuilt on reload.
- CI now runs the OLED wallpaper and stall-watch refusal tests in their
  intended suites and builds the documentation site on pull requests without
  deployment credentials. Headless integration runs no longer auto-spawn a
  WebKitGTK shell that cannot enter its bubblewrap sandbox, and the view IPC
  harness drains pending configures around its unmap probe.
- Rebased the Smithay fork onto upstream `ac5991ed` (fork tip `365144ae`) and
  moved `viewport-vulkan` to `d9088a47`. Upstream now carries the X11
  `_NET_WM_DESKTOP` unmap-deadlock fix, and the optional DRM-lease handler
  interface replaces Viewport's obsolete dummy lease fallback.
- Updated the root workspace lockfile (68 packages), the CEF lockfile (49
  updates and nine additions), and the Servo lockfile. CEF remains on the 151
  API line; Servo's source revision and its `winit`, `url` and `euclid` pins
  are unchanged.
- Updated the documentation toolchain to VitePress 1.6.4, Wrangler 4.176.0
  and Vite 7.3.8. GitHub Actions now use `setup-node` 7.2.0, `checkout` 7.0.1
  and `wrangler-action` 4.1.3, with Dependabot coverage and grouping added for
  the site and Cargo lockfiles.
- Refreshed the flake's `nixpkgs`, `crane` and `rust-overlay` inputs. The WPE
  WebKit source pin follows nixpkgs' WebKit from 2.54.2 to 2.54.3.

## [0.13.0] - 2026-12-16

### Fixed

- Release builds now say when they refuse `VIEWPORT_IPC_TRUST_EXE`. The
  refusal was silent, which from outside the compositor is indistinguishable
  from a debug build that honoured the variable — and
  `scripts/integration.sh result/bin/viewport` is a documented invocation.
  The three suites that drive the control socket from `python3`
  (`output-order`, `output-revert`, `workspace`) now read that line and skip
  (77) against a release binary with the debug build named, instead of
  exporting the variable anyway and failing at their first privileged
  request. The CI job builds `target/debug/viewport` for them, as it already
  did; `scripts/integration.sh` now documents that as required rather than
  incidental.
- `VIEWPORT_STRICT_TESTS=0`/`false` now wins over CI. `scripts/integration.sh`
  force-set the variable under CI, and every suite's own `strict_tests()`
  then consulted `CI` again, so the documented opt-out did not exist at all:
  a CI-shaped run that genuinely could not have a dependency could not skip
  it. An explicit value now decides in both the script and the suites.
- `VIEWPORT_RULE_TEST_SKIP_SHELL` now exempts only `window-rule-blur` from a
  strict-mode exit-77 failure. It exempted every suite, so any missing
  dependency anywhere in the run passed as a skip — the hole strict mode
  exists to close.

- The barrier clock's quiet stretch is now a second of wall time, not sixty
  ticks. The tick is armed at the fastest output's period, so counting ticks
  stopped the clock after a quarter of a second of empty rounds on a 240 Hz
  desk instead of the documented second — the backstop that keeps a
  commit-timing client from waiting on a compositor that stopped looking
  expired four times early.
- A tabbed or stacked workspace root could survive forever in a dynamic
  tiling mode. `shapeOf` compared only direction and children, so when the
  children already matched the wanted arrangement `arrangeWorkspace` skipped
  the adopt that resets `layout` to `split` — the root stayed tabbed under
  master-stack/spiral/bsp/grid. `shapeOf` now includes each split's `layout`,
  so a mismatch forces the adopt that clears it.
- Dynamic arrangements are cached by window order, mode and aspect instead
  of being rebuilt on every relayout. A gesture frame previously paid the
  O(N²) nest rebuild, two shape strings and a live area measure only to
  discover nothing had changed; the last build is now keyed on its whole
  input, the aspect memo keeps the pair it last returned, and the shape
  comparison still decides adoption, so divider-drag weights survive.
- A spiral or bsp workspace with more than 64 windows lost its tail on
  restart. Both arrangements build a right-leaning nest whose depth is
  N−1 for N windows, but the session restore capped tree depth at an
  independent 64, so `reviveNode` dropped everything past it and the
  windows beyond simply never came back. The depth bound is now derived
  from the node budget (`MAX_SESSION_DEPTH = MAX_SESSION_NODES − 1`:
  depth can never exceed nodes − 1), which refuses nothing the budget
  would have allowed, and the walk is iterative so a nest the budget
  allows deep cannot overflow the call stack on the way back up.
- The matrix layout's gap is clamped against the area before anything is
  placed. `columnX` was built from the raw configured gap, so a gap wider
  than the screen (200px on 100px, or the `1 << 20` the compositor accepts
  over a file or the settings panel) put the column clean off the output
  and every secondary window drawn nowhere; and an edge gap wider than the
  output made `matrixAreaOf` answer null, which blanked the workspace.
  The effective gap and the edge inset are now both clamped to the area
  they have to fit in, so both degrade to a narrow gap rather than to no
  windows. The config-file path also takes the runtime `config.gaps`
  ceiling (`1 << 20`), global and per-workspace, instead of refusing only
  a negative gap.
- `VIEWPORT_SHELL_INSPECTOR` now requires exactly `1` to enable the inspector.
  The check was presence-only, so `0`, empty, or any other value opened
  Chromium with `--auto-open-devtools-for-tabs` (and the equivalent inspector
  on the other engines) — unlike `VIEWPORT_ALLOW_REMOTE_SHELL`, which has
  always required `1`. The `--inspector` flag is unchanged.
- A Chromium shell whose attach was exhausted waited for ever. Once the
  browser had refused `Target.attachToTarget` the bounded number of times
  (or a dropped reply spent the last attempt, or a failed `install_bridge`
  write spent the session id on a half-installed bridge), the attach was
  cleared with nothing left to say so: the announcements that restart the
  attempt may never come, so the shell sat unattached while its pre-load
  queue shed past its bound in silence. The session now reports the
  exhaustion (`attach_exhausted`), and the Chromium driver arms its
  recovery deadline on it — and on startup, where no pipe loss exists to
  arm one — so a browser that neither attaches nor exits is exited within
  the settle window for a fresh shell process, with the shed count named.
- An unknown IPC message type now has its name truncated before it is echoed
  back. The name a refused message reports itself under was carried in the
  error event's `context`, repeated in its message, and written to the debug
  log on every refusal with no cap, so a 100 KB `type` string — well inside
  the 1 MiB framing bound — was copied into all three per refused message.
  Names past 64 bytes are now shown as a char-boundary prefix plus `…`; the
  longest name either side dispatches is 28 bytes, so every real type is
  still named in full.
- `input.scroll` and `tray.scroll` clamped their wheel counts to a physical
  range at parse time. Both carried a bare `i32` of notches, so a scripted
  `{"dy":2147483647}` reached the focused window as `3.2e10` units of axis
  distance with a v120 that had already saturated to `i32::MAX`, and a tray
  item was told `i32::MAX` steps of volume. Each count is now clamped to
  ±255 notches — a hundred ordinary detents of headroom, far past any wheel
  flick — in `viewport-ipc` (`MAX_WHEEL_NOTCHES`), so the socket, `viewport
  msg` and the shell page are bounded in one place, and `Tray::scroll`
  clamps again at the bus boundary for a direct caller.
- A not-responding dialog could be answered only by a user, and only by a
  deliberate click or Escape: it had no lifetime, it is drawn over the windows,
  and it holds the keyboard while it is up — so a user who missed it left it
  there over a window that had usually recovered, with Force Quit and stray
  presses meant for the app as the only ways out. A dialog nobody answers is now
  resolved as `wait` ten seconds after it goes up: the compositor takes it down,
  the shell hands the keyboard back to the window it took it from, and the
  window is pinged again — so a client that stalled under load (a browser's main
  thread can stall past the five-second deadline) comes back to its window
  instead of being disconnected over a card the user never got to. A ping
  Smithay refuses because the earlier one is still unanswered now keeps the
  window watched too, which is what makes a quiet window asked about again on a
  later round rather than silently dropped from the watchdog.
- A second not-responding window going quiet while a dialog was already up
  replaced that dialog and its id outright, so the first window was never
  shown at all: its answer was ignored as stale and it was auto-waited when
  its grace ran out without ever being asked about. Simultaneous dialogs now
  queue in the shell — the second waits its turn and comes up when the first
  is answered, and one resolved (grace, pong, or the window going) while
  queued is dropped without disturbing the dialog that is up.
- `session.save` refuses a layout that carries no version header. `check_layout`
  accepted any JSON object, so a client that sent `{}` — a page that never
  built a layout, or a script — replaced a good layout with a document the
  shell restores as nothing: `data/shell/session.js` returns unless the
  top-level `version` is `1`. A top-level `version` of `1` is now required,
  and the previous layout is kept otherwise. Everything below the header,
  `workspaces` included, is still the shell's and is not inspected or required
  here; a tree the shell can not restore is refused there, when it reads the
  file back. Keys this version has never heard of are still stored byte for
  byte.
- `viewport msg` fails when the compositor never confirms the message was taken,
  instead of exiting 0. A message nothing answers is followed by a synthetic
  `viewport.msg.barrier` — a type no build dispatches, refused before dispatch on
  that connection alone — and only that refusal proves the message in front of it
  was handled. When it never came back (a compositor wedged, or still busy with
  something ahead of the barrier) the client reported success for a message it
  had no idea about, so a script could not tell a command that landed from one
  that was never read. Silence is now a non-zero exit with the type named, and
  `--timeout` is how long the confirmation is given. `quit` is unaffected: a
  compositor that exits closes the socket, and a close still reads as success.
- The pre-load event queue is bounded by bytes, not only by a message count. A
  shell that connects before its page has loaded holds the compositor's events
  until a document can take them, and it shed the oldest past 512 of them — but
  a `view.layout` is a few hundred bytes while `session.restore` and
  `extensions.list` carry the shell's own state, and the reader accepts a line
  of up to 64 MiB, so counting messages bounded a kilobyte in the ordinary case
  and 32 GiB in the worst one. The queue now spends at most 4 MiB of event
  JSON, the same budget the outbound queue spends, and still drops the oldest
  when either bound is reached; a single event larger than the budget is kept
  rather than refused, so one large payload still reaches the page that needs
  it.
- An animated cursor keeps turning on a desktop where nothing else is drawing.
  The compositor picks the frame from the theme's own per-frame delays, and
  every frame it presents asks for the one after it; before this the frame was
  chosen by the wall clock at whatever moment some unrelated damage forced a
  frame, so a wait spinner sat on one frame until the pointer moved and then
  skipped several. A cursor hidden by `cursor.hide_after_ms`, by a key press, by
  a touch or by the client's own `Hidden` schedules nothing and stops; a theme
  that ships one frame, or several with no delays between them, is drawn as a
  still cursor rather than animating at a rate it never asked for. The next
  frame is never armed sooner than one refreshes the panel, so a theme with a
  1 ms delay cannot have the compositor building frames it throws away.
- A DEBUG-only log no longer stamps the arrival instant of every shell frame.
  The ring behind `shell-pacing:` is read only by the line
  `VIEWPORT_SHELL_RATE=1` prints, and `report_shell_rate` returns before it
  computes the window when the variable is off; debug logging alone still
  prints the `frames/s` line, so the instants that session was paying a clock
  read per frame to record were never read by anything. The ring is now filled
  only while the variable is set, which is the gate `shell_pacing` describes.

- A CDP-driven shell says how many desktop events the pre-load queue shed. The
  queue holds what arrives before `Page.loadEventFired` and past 512 events it
  drops the oldest and counts them, but nothing in the Chromium/CEF path ever
  read that count — the push return was discarded — so a page slower than the
  desktop silently lost up to the whole bound, unlike the WebKitGTK shell,
  which reports it at commit. The count is now said once, when the page can
  finally receive anything, and the disallowed-origin discard that empties the
  queue reports what it discarded instead of leaving the tally behind.

- A CDP shell whose page session dies mid-`evaluate` keeps the events it was
  delivering. `drain_queued` put the refused event back, but left `ready`
  true and returned the error — and the caller's `?` exits the process — so a
  renderer crash or detached page lost the very queue the disconnect path
  exists to preserve, instead of holding those events for the next page. A
  refused evaluate, whether draining the queue or dispatching one live
  compositor event, is now logged and routed into the disconnect state
  (`handle_disconnect`): the session id is forgotten, the load gate shuts, and
  the undelivered events wait for a fresh page to attach and load rather than
  being shed with the process.

- A dialogue opened by another window is listed under it rather than as its own
  program. The foreign-toplevel global has advertised version 3 — whose only
  addition is the `parent` event — since it was written and never sent one, so a
  taskbar binding it showed a save dialogue, or a portal's file chooser, under
  its own app id as though the user had started it. A handle is now told which
  handle is its parent's when the window is announced, when the taskbar starts
  after the window exists, when a parent is announced after its dialogue, and
  when a window is claimed by another one after it mapped; it is told the parent
  is gone when that window closes. A manager that binds below version 3 is sent
  nothing its protocol does not have.
- The control socket takes at most 64 clients. Each connection costs a
  descriptor shared with the Wayland clients, a framer, and up to 64 MiB of
  events it has not read, so a same-user process opening the socket in a loop
  spent the descriptors until the session stopped taking Wayland clients at
  all. Past the cap a connection is now closed as it is accepted, before it
  is given any of the three; the shell this compositor itself spawned is
  exempt, so a squatter cannot keep the desktop from reconnecting after a
  restart. A script that leaves connections open is refused the same way
  until it closes some.
- `clipboard.history` carries a bounded preview of each entry — its first
  4096 bytes, backed up to a character boundary — instead of the whole text.
  The picker draws one line per row and cuts each entry itself, and
  `clipboard.paste` answers by id with the whole entry the compositor kept,
  so nothing pasted changes; what goes away is a default history of capped
  entries serialising to over six megabytes on the socket's one-megabyte
  backlog, which could get a momentarily slow shell dropped for being stuck.
- The clipboard history is bounded in bytes as well as in entries, and the
  limit a config file asks for is clamped to the same ceiling the socket
  refuses against (10,000). Counting entries alone allowed ten thousand
  256 KiB entries — gigabytes of compositor memory — and a file saying an
  absurd limit turned trimming off entirely; the history now drops its
  oldest entries until it is under 2 MiB, always keeping the entry just
  copied, and the `config` event reports the limit actually in force.
- `output.configure` refuses a mode that resolves to no modeline. A size
  the connector never advertised, with no refresh to build a custom mode
  from (`999x999@0`), used to report success, apply nothing, and arm the
  twelve-second revert countdown for a desktop that had not moved. The
  whole message is refused before anything becomes provisional, so a
  position or scale carried beside it is not applied either; a zero refresh
  still means any rate at a size the connector does offer.
- `output.configure` refuses a power change on a mirror sink. Turning one
  off left a head that was enabled, absent from the layout, and had no
  `wl_output` global — a monitor no client could name, recoverable only by
  detaching the mirror. Power now joins mode, scale, transform and
  position among the fields an attached group refuses; asking for the
  power the head already has stays a no-op, and the change applies once
  the mirror is detached.
- `network.connect`, `network.disconnect` and `network.radio` act with no
  picker open, and so do `bluetooth.power` and `bluetooth.device`. The
  documented `viewport msg` verbs were started and then silently dropped
  until a picker opened, telling the caller nothing. They now run and
  report through the `network.update` / `bluetooth.update` snapshot that
  follows them — the only path their `error` has to reach a caller. Only
  the signal-driven refresh still waits for a picker.
- An encrypted network is never classified, or joined, as an open one.
  Enhanced Open (OWE/OWE-TM) now classifies as `owe` — drawn with a lock,
  joined with a `key-mgmt=owe` section and no passphrase box — EAP Suite B
  192 joins the enterprise branch, and any other unrecognised key
  management falls through to `wpa-psk` rather than the open answer.
  Joining that classification from the socket with no saved connection and
  no passphrase is refused with an error instead of persisting an open
  profile NetworkManager would then keep activating, shadowing the real
  join for that SSID; a saved connection still activates, and an open
  network still joins as before.
- A disk that cannot be measured no longer reads as a disk that is full.
  A failed `statvfs` answered zero free and zero total — exactly a
  completely full filesystem — so the bar's disk widget vanished at the
  one reading it exists for. It now answers `-1`, the unavailable sentinel
  the other numeric levels use, and a genuinely full disk draws `0B`.
- `viewport msg` bounds the line its reader accumulates at 64 MiB, the
  same bound the shell bridge reads at and the size at which the compositor
  drops a client's backlog. A peer that kept writing a line it never
  terminated grew the client without limit, a byte at a time across read
  timeouts if it liked; a line past the bound is now refused instead of
  parsed, a line of exactly the bound still parses, and a short
  unterminated line from a peer closing mid-line still parses as it did.
- The saved layout lives in `session-<display>.json`, one file per
  compositor instance named for its Wayland display socket, written
  through a per-process temporary file. Every instance of a user used to
  share `session.json` and its fixed temporary name, so a nested compositor
  removed the desktop's staged file between write and rename — or replaced
  the desktop's arrangement the first time one of its windows moved. Two
  instances can no longer reach each other's file; a layout saved under the
  old fixed name is not read by the new one, so the first start after this
  comes up with an empty layout for that display.
- The layout a save replaces is kept as that file's `.bak`, one generation
  deep, and loaded when the primary is missing or is not a layout at all.
  A complete document can still describe nothing — a page that lost track
  of its windows writes `{"version":1,"workspaces":{}}`, which parses — so
  the previous arrangement is moved aside before the rename into place
  (after the new blob is written in full, so a failed save touches neither
  file) rather than being the only copy that ever existed. The primary
  still wins when it is a layout; two broken generations read as no saved
  layout rather than a startup failure.

## [0.12.0] - 2026-11-29

### Added
- The compositor measures how *evenly* the shell paints, not only how much.
  `VIEWPORT_SHELL_RATE=1` counted frames over a one-second tick, and a count
  cannot separate a steady 26 frames a second from a 26 that stops for 200 ms
  once a second — which is the sentence the smoothness section of
  `docs/benchmarks.md` ended by admitting, and the reason both numbers were
  called evidence about pacing rather than a measurement of hitching. Every
  shell frame's arrival instant is now kept in a bounded ring while that
  verbose gate (or debug logging) is open; the gate is the same early return as
  before, so a desktop nobody is measuring still pays neither a clock read nor
  a byte. Once a second the line that carries the rate carries the gaps behind
  a `shell-pacing:` marker — `window_ms`, `count`, `period_ms`, and the p50,
  p95 and worst gap in milliseconds, plus how many gaps were hitches (over
  twice the panel's refresh period, never under 50 ms, two frames missed being
  what a person notices) and stalls (over 250 ms, the desktop visibly frozen
  rather than dropping frames). A second in which the shell painted fewer than
  twice reports its count and no gap statistics at all, because an idle desk's
  interval is not a hitch. Gaps belong to the second their later frame landed
  in, so a pause that straddles the tick is counted once and never lost.
  `scripts/bench-shell.py` reads the tail of that line as plain `key=value` and
  records `shell_gap_p50`, `shell_gap_p95`, `shell_gap_max`, `shell_hitches`
  and `shell_stalls` with the per-second pair, degrading to no gaps rather than
  raising when a log has no pacing line — an older compositor, or one whose
  shell painted nothing — and `scripts/bench-shell.sh` prints the columns
  beside `steadiness`. `--nested` runs the same pipeline without `--drm` and
  marks the result `"nested": true`, which the summary prints as indicative
  only: it proves the pipeline end to end without a TTY and is never a number
  to quote.

### Fixed

- A virtual-keyboard client can no longer kill the compositor by declaring a
  keymap length past the end of its descriptor or truncating the file while it
  is being installed. The Smithay fork bounds keymaps to 1 MiB, validates and
  snapshots the descriptor before compilation, and refuses malformed input
  without replacing the last valid keymap.
- A pointer lock no longer outlives the window that asked for it. The
  compositor deliberately does not re-aim a captured pointer — a position is
  aim to the client that holds the lock — and that also suppressed the
  `wl_pointer.leave` the capture would otherwise end on, so a lock survived
  everything short of the client destroying it: a window the shell took off
  the screen (`view.visible:false`, which is what a workspace switch and a
  minimized window send), a keyboard moved to another window, the overview, or
  a launcher. The cursor stayed hidden and clicks kept landing in a window
  that was no longer there. The compositor now ends such a capture with
  `unlocked` — on a put-away, when the keyboard leaves the window for another
  one or for the shell's page, and when the desk is handed to the overview or
  an exclusive layer surface — and holds the ended lock off until the window
  has the keyboard again, so the next motion over it cannot re-take it. A
  menu or overlay opening over a captured game still does not end its capture.
  Pinned by `crates/viewport/tests/pointer_lock_release.rs`, a real client
  driven through the two put-aways and the focus change, plus the relayout
  under a held capture that must hand it neither a leave nor a position.
- Headless lock clients receive frame callbacks on every virtual output, so a
  locker no longer stalls after its first buffer waiting for presentation that
  the frame timer never offered it.
- `ext_session_lock_v1.get_lock_surface` now refuses a surface that committed a
  buffer before being given the lock role with `already_constructed`, instead
  of granting the role after pending buffer state had been cleared.
- A locker superseded because it never drew now receives
  `ext_session_lock_v1.finished`, both when another locker takes over and when
  the built-in lock does, instead of waiting forever on a session it no longer
  owns. Its stale surfaces still cannot paint, take the keyboard, or unlock the
  replacement.
- The screens are put back the way they were found on every exit. The
  restore was only ever run by the DRM device's `Drop`, which a real exit
  does not reach — the device can outlive the compositor's teardown — so
  the commit that lights the console again was never attempted, and the
  gamma LUT a session left behind stayed. It is now run explicitly before
  the session ends; on a Steam Deck the restore ran and the kernel
  accepted it with a night-light LUT live at quit.
- The lock screen follows the outputs: a monitor unplugged, moved or
  reconfigured while the session is locked re-draws the panes, so the
  password box cannot be stranded on a screen nobody can see.
- A monitor that drops and reconnects (every DisplayPort wake) comes back on
  the workspace it was showing instead of the starting one.
- A layout announcement that changed nothing no longer tears down and
  re-applies every wallpaper extension; the background restarts only when the
  selection actually changed.
- A refused `config.save` is shown in the settings panel in the compositor's
  words, not as the standing "not saved yet" hint.
- Quitting, powering off or rebooting writes the pending arrangement before
  the message that ends the session, so the last second of layout is not
  lost.
- HDR is refused on an output whose renderer has no colour pipeline (the
  conversion is Vulkan-only), so a session on GLES can no longer put a panel
  into BT.2020/PQ and light it with an SDR image while telling every client
  it is HDR.
- A shell restart no longer prints a 0-fps second: the rate mark is reset
  with the frame count, so the first window after a restart is measured
  against the new page.
- A config reload that names no `lid` leaves the runtime lid policy and the
  announced value alone, so `config.lid --action ignore` is not undone by an
  unrelated edit.
- A cleared extension registry or workspace rule set is saved as an empty
  collection rather than omitted, so the clear survives the next start
  instead of coming back from the file.
- A locked session refuses `view.close`, `output.configure`, the tray actions
  and notification actions, which previously acted behind the lock screen;
  every request is now either refused while locked or allowed on purpose.
- A destroyed shell or wallpaper surface can no longer reach the backends'
  presentation-feedback, dmabuf-feedback or frame-callback passes, where it
  panicked the same way a dead lock surface did.

- A client that floods `zwlr_screencopy_v1` with copies, or
  `ext-image-copy-capture` with frames, can no longer make the compositor
  serve the whole backlog of offscreen composites and framebuffer readbacks
  in one pass. Each queue is bounded, and an entry past the bound is told
  `failed` rather than held.

- A layout clip with a negative width, or a frame rectangle at the wire's
  coordinate floor, no longer kills the frame build. The clip was honoured
  down to negative dimensions and the renderer builds its rectangle with a
  size that is only ever non-negative — a panic in a debug build, a
  far-edge-below-origin rectangle in a release one — and the frame
  rectangle was never bounded anywhere before the redaction bounds
  subtracted the output's origin from it in raw `i32`. A negative clip now
  means what the documented empty one means ("none of this window"), and a
  frame outside the accepted layout is dropped the way a clip that cannot
  meet its window already was, so the window is still placed.

- `viewport msg -t config.wallpaper_options --options` sends the object.
  The global string-field table carried `options` for the keyboard block's
  xkb spelling, so the wallpaper extension's options were quoted into a
  string on the way out — a document the extension cannot parse, from the
  one path the settings panel's write-back has from a terminal. The xkb
  `options` keep their comma-and-colon text through the per-type override
  the tray's `id` already uses.

- A shell overlay or screencast rectangle at the wire's coordinate floor no
  longer kills the frame build. `shell.overlay` and `screencast.rect`
  arrived as bare `i32`s with no bound anywhere: the frame build subtracts
  the output's origin from the rectangle's in raw `i32`, so a rectangle at
  `i32::MIN` on a monitor at a positive origin — any shell that miscounts
  a notification's position — panicked in a debug build and wrapped in a
  release one, and with the wrap the overlay was drawn and hit-tested
  against a nonsense local rectangle. Both requests now keep their
  rectangles inside the same accepted layout monitors are bounded to, and
  a rectangle outside it is dropped the way a zero-sized one always was.

- The exit restore runs. The smithay pin is bumped to the fork revision that
  makes `Drop for AtomicDrmDevice` commit something the kernel can accept:
  the old restore replayed every captured property in one `ALLOW_MODESET`
  commit — a connector's DPMS, which the atomic API refuses by design,
  immutable properties, the framebuffer objects themselves — and was
  answered `EINVAL` on every exit, so the getty was lit again only by the
  console's next repaint. The fork now captures only what the atomic uAPI
  can accept back, keeps what can go stale (the mode, the colour LUTs, HDR
  metadata) as blobs of its own rather than as pre-session ids our own
  modesets can invalidate, and leaves what cannot be restored — a CRTC
  whose connectors went away while we ran, a plane whose framebuffer died
  with a previous compositor's fd — out of the commit rather than failing
  it for the outputs that can come back. The gamma residue is covered by
  the same change: the night-light LUT a session leaves behind (the legacy
  gamma ioctl becomes the CRTC's GAMMA_LUT in the kernel, and nothing was
  putting the pre-session one back) is part of the state the restore puts
  back, where before a tint outlived the compositor until the console
  reprogrammed its colour map. `docs/RUST-REWRITE.md` § "Known rough edges"
  keeps the anatomy of the old failure.

- Unplugging a monitor runs `destroy` for the custom widgets mounted on its
  bar. The removal loop already stopped the film, cleared the wallpaper
  extension and closed the calendar on the way out — and then removed the
  output element with every widget still mounted in it, the one removal
  path that never revisits the element to run the hook. A widget that did
  what the contract advises in `mount` (a timer, an observer, a live
  subscription — the things `destroy` exists to undo) kept all of it after
  the monitor went, and a replug mounted a fresh instance beside whatever
  the old one left running.

- `viewport msg` can send `config.border --animated` and the idle dim pair.
  The compositor's setters have handled `border.animated`, `idle.dim_after`
  and `idle.dim_floor` since they landed, and `docs/configuration.md` says
  both dim keys "ride the runtime `config.idle` setter" — but the typed
  CLI's field lists and `docs/ipc.md`'s rows were never taught them, so
  `-t config.idle --dim_after 120` was refused with "has no field" before
  anything was sent, and only `--raw` could reach the arms. The rows are
  written in the table's own voice now, and the builder tests pin the
  three fields so the drift cannot come back silently.

- A profile load redraws what the profile changes. The `vcgt` half of a
  profile is a CRTC ramp and shows the moment it is programmed; the baked
  cube reaches the screen only through a frame — and nothing in the load
  marked one. A config reload that changed nothing but the `icc` profile
  left the two halves of the profile in visible disagreement on an
  otherwise still desk (the calibration visibly moved while the transform
  that compensates for it waited for the next frame some other change
  happened to cause), and a profile that stopped describing a transform
  kept drawing through the old cube the same way. Loading now marks a
  frame whenever the cube it hands the renderer changes, in both
  directions.

- A profile's `vcgt` calibration applies with the colour pipeline off. The
  `outputs.<name>.icc` key reads two things, and only one of them belongs to
  the pipeline — but the gate that skips the transform when
  `render:cm_enabled` is false returned before the calibration ramp was
  read, so turning the pipeline off silently took the monitor's calibration
  away too, with a log line that said only the transform was skipped. The
  ramp is a KMS gamma ramp, the one part of ICC support that does not need
  a colour-management engine; it is now read and programmed whichever state
  the pipeline is in, exactly as `docs/configuration.md` records and as the
  gate's own comment always claimed.

- `config.layout_extensions` over the socket stores the resolved URL, not
  the message's own value. The arm already ran the same resolver the config
  file uses — the one that refuses a remote URL — but only for its error:
  the resolved `file://` URL was dropped and the raw path stored, so a
  relative path (the shape the config file takes) reached the shell as a
  bare `wave.js` that a `script.src` resolves against the page instead of
  the config directory, never loaded, and `config.save` wrote the raw value
  into the overlay where nothing resolves it. The shell now receives the
  same encoding both paths produce, as the arm's own comment always
  claimed it did.

- `config.save` keeps the settings the newest keys carry. The settings
  overlay had no field at all for `game_mode` or for the selected wallpaper
  extension's `wallpaper_options` — the write-back path the panel uses for
  both — and `settings::apply` read the saved overlay's `border` and `idle`
  blocks but copied only the fields they carried the day it was written,
  dropping `border.animated`, `idle.dim_after` and `idle.dim_floor` on the
  merge. A panel that set any of the five and pressed Save wrote them out
  and then lost them at the next start, which is the opposite of what the
  saved tier is documented to do ("it holds whatever the runtime tier was
  last asked for"). All five round-trip now, pinned by the same
  field-survival tests that caught the motion tree's copy of this.

- A hostile or corrupt ICC profile cannot poison or wedge the display
  transform. The matrix path answered a NaN input channel with a NaN output
  channel — which samples as a black pixel, not a colour — because
  `f64::clamp` passes NaN through; the matrix branch now clamps the way the
  LUT paths already clamped. An MPE pipeline whose chain of CLUT stages runs
  past four is refused with the rule that refused it: a CLUT whose output
  range the incoming PCS never reaches puts every vertex of the bake on the
  bounded out-of-gamut fallback, and a few hundred such stages out of the
  256 the position table allows was minutes of solving out of a file
  kilobytes long. That fallback no longer runs its seven closed-form cell
  solves for a target outside the range every node covers — they cannot hit
  their tolerance there — which roughly halves what an honest narrow-gamut
  display costs to bake. Every rule is held to its contract by a
  hostile-profile harness in the crate's own test suite: `for_profile`
  either refuses quickly or bakes a cube whose entries, and whose answers
  for out-of-range and NaN inputs, are finite and in [0, 1].

## [0.11.0] - 2026-11-24

### Added
- LUT-described ICC display profiles are transformed, not just calibrated.
  `outputs.<name>.icc` already read a matrix-and-curve profile backwards into
  the cube the Vulkan renderer samples; a profile that describes the display
  as tables instead was refused, and only its `vcgt` ramp applied. The
  PCS-to-device direction a screen needs is the profile's `B2A`/`B2D` tag, so
  it is read forwards — nothing is inverted — through the same bake: `B2D1`
  (v4 float) first, then `B2A1`, then `B2A0` when the relative-colorimetric
  tag is absent, the order LittleCMS reads an output profile in. A profile
  that carries only device-to-PCS tables (`A2B1`/`A2B0`/`A2B2`, `D2B1`) is
  read the other way, the pipeline inverted at bake time: output curves
  inverted, the 3D CLUT solved with Newton on the tetrahedral interpolant and
  a bounded bisection fallback, the input curves and matrices inverted, and a
  PCS that lands outside the device gamut clamped deterministically to its
  boundary. The tag types (`mft1`, `mft2`, `mBA `, `mAB ` — the same tables
  the other way round — and `mpet`) decompose into per-channel curves, a 3D
  CLUT and an optional matrix; the CLUT is tetrahedral-interpolated, the
  interpolation LittleCMS uses by default (and trilinear when a 16-bit or
  8-bit `B2A` CLUT is indexed in Lab), the PCS meets the 16-bit tables in
  1.15 fixed point and the float tag at full scale, and the v4 segmented
  curves (`curf`, sampled and the three formula types) evaluate as that engine
  evaluates them. Both `XYZ ` and `Lab ` PCS are read: v2's 16-bit legacy Lab
  in `mft2`, v4's 16-bit and v2's 8-bit Lab in `mBA `/`mAB `/`mft1`, and v4's
  float Lab in `mpet`. A profile carrying both descriptions keeps the matrix
  transform it shipped with. Still refused rather than half-read: a non-RGB
  device space, any present tag that cannot be read whole, and any curve,
  matrix or CLUT whose inverse is not well-defined — the log names the rule
  that refused it. Cross-checked against LittleCMS 2.19's own answer for the
  same profiles, the check the matrix path already carries.

### Fixed
- The rectangles the shell floats over the windows follow what they measure.
  The compositor draws that part of the page a second time, cropped to each
  rectangle, above the windows, so a rectangle that no longer matches its
  element shows the page underneath it — the desktop's own wallpaper. The
  launcher is built once and only its list is rebuilt, so a filter that
  shortened the list left the rectangle the picker opened with: a band of
  wallpaper under the last row, in front of the window the picker was over,
  until the list grew back to fill the old rectangle. It is measured again on
  every answer. The notifications column is now one rectangle per card rather
  than one around the column, because the column's own rectangle includes the
  gaps between cards, where the page has nothing but the same wallpaper — it
  was drawn between notifications, over the window behind them.

## [0.10.0] - 2026-11-18

### Added
- `programs.viewport.chromiumBinary` in the NixOS module, and the matching
  `chromiumBin` package override: the browser the `chromium` backend drives,
  named by path instead of nixpkgs' `chromium`. The backend links no engine
  and speaks the DevTools protocol to whatever it starts, so any
  Chromium-family browser answers — Google Chrome is the same Blink with the
  same protocol. The path is set as `VIEWPORT_CHROMIUM_BIN` on the shell
  process with `--set-default`, so the environment still overrides it at
  runtime. The other backends ignore it.
- `programs.viewport.userConfig` in the NixOS module: the session starts
  without `--config`, leaving the bootstrap config to the user's
  `~/.config/viewport/config.json` — the mode for a config a home-manager
  `xdg.configFile` writes, which a generated `--config` file would shadow
  rather than merge with. The config-rendering options are not written in
  this mode, and a warning names any that are set alongside it.
- Widget extensions can declare an `options` schema, the same shape wallpaper
  extensions use, and the settings panel draws it as real controls: a "Widget
  extensions" section with a group per custom widget on the bar (a `bar_items`
  override wins over `bar_widgets`, as the bar draws it), a repeated name drawn
  per instance. Changing a control writes the whole bar list back through
  `config.bar_items` / `config.bar_widgets`, remounting the widget on the new
  options. The schema is validated at registration. Documented in
  `docs/custom-widgets.md`.

### Changed
- The Smithay fork is rebased onto upstream `7ff0ede4`, nine commits on:
  xdg-decoration v2 with proper destroy handling, the Xwayland pidfd, a
  tablet grab deadlock fix, a keymap null-terminator fix, and additive
  output/input-method/libei surface. The four fork patches rebase unchanged
  (`git range-diff` shows `=` for each); the old tip is preserved as
  `pre-rebase-d44f753b`. `viewport-vulkan` follows to the same upstream
  commit, so the two pins agree and the `[patch]` stays a redirect. The one
  new trait item, `decoration_destroyed`, is answered with the policy mode
  like the other decoration handlers — the shell draws the frame whether or
  not the client keeps the decoration object. `cargo update` moves 27 other
  packages to their highest compatible versions; deny reports no new
  advisories.
- The shell backends share what they repeated. The frame guard and the load
  gate live in `viewport-shell-bridge` as `DocumentGuard`, wiring included,
  so cef inherits chromium's guard tests and its navigation behaviour (see
  Fixed); the startup every backend repeated — the log subscriber, the
  origin-checked option parse, the urandom hex, the private directory it
  names, the extra-args environment split — lives there once; and the
  injected bridge script is one template in `viewport-ipc` with a hole for
  each backend's transport. The input dispatch is split into per-event
  handlers, the chromium command pipe writes through one `File` with a
  `VecDeque` queue and one drain helper, servoshell's events poll is
  assembled from the log rather than re-serialized, and the embedded servo
  bridge reads its query in one pass.

### Fixed
- Auto-HDR re-evaluates on every path that moves its inputs. A shell
  `view.fullscreen`, a taskbar's foreign-toplevel request, a minimize or a
  hide now mark the re-evaluation the client-request paths already asked
  for: an HDR game put fullscreen by the shell or the taskbar kept the
  screen in SDR until something else happened to move, and a minimized or
  hidden fullscreen HDR window held the screen in HDR.
- The cef backend's load gate, three behaviours chromium already had and
  cef's copy had lost: a top-frame navigation or a cleared execution
  context closes the gate, a method result never reopens it (the reload's
  own `Page.reload` result could), and the first install waits for the load
  event before draining the queue. Events are no longer evaluated into a
  half-loaded document after a navigation or a reload. The gate is the
  shared `DocumentGuard` now, so the fix is structural rather than a second
  copy to keep in step.
- The injected bridge's origin check refuses UNC-style `file://host/path`
  URLs — the same rule the Rust classifier it mirrors
  (`viewport_ipc::js::is_local_shell_url`) already applied. The JS had
  accepted any `file:` URL; both Servo backends share the fixed script, and
  the token is quoted as a string literal in both.
- `output.query` is answered to any same-user script. It was privileged and
  ran the layout-changed reconcile path, so an untrusted helper — the
  screenshot binding's output picker, talking to the socket from python —
  was refused, and the freeze-frame screenshot flow silently fell back to
  selecting on the live desktop. The query now answers the asker alone with
  the layout as it is, reconciling nothing, and joins the read-only class
  beside `view.query`, `clipboard.query` and `notification.list`.

## [0.9.0] - 2026-11-17

### Added
- `motion.fade_dim` and `motion.fade_popups`, Hyprland's `fadeDim` and
  `fadePopups` leaves. `fade_dim` eases a window's opacity toward its target
  over the leaf's duration, so focus moving dims an inactive window smoothly
  rather than in one frame; `fade_popups` fades a popup in as it arrives. Both
  are compositor-drawn (the dimming is an opacity multiplier, popups are
  compositor surfaces) and reuse the close fade's curve and spring arithmetic.
  They inherit from the motion block's root, not `windows`; absent is a fifth
  of a second, and motion off snaps as before.
- `misc.enable_anr_dialog`, Hyprland's "window is not responding" prompt. The
  compositor pings each mapped xdg window on a timer; one that does not answer
  within five seconds is flagged and the shell shows a wait-or-force-quit
  dialog over the windows. Force quit uses the protocol's own unresponsive
  error to disconnect the client; a window that answers again takes its dialog
  down. Absent is on; `false` leaves a quiet window alone. Only xdg windows are
  pinged — the liveness contract is `xdg_wm_base`'s.
- Two bind flags, Hyprland's `auto_consuming` and per-device `device`.
  `auto_consuming+` consumes the key only when the dispatcher has something to
  act on — a `close` or `focus` with no focused window gives the key back to the
  client instead of swallowing it. Because Viewport's actions run after the
  keyboard filter returns, whether the action can act is read from the state at
  match time rather than reported by the dispatcher. `device:NAME+` restricts a
  binding to named libinput devices (`device:!NAME+` excludes them; several
  prefixes accumulate a list), matched against the device each key or button
  arrives from. Both apply to physical input.
- The `keep_aspect_ratio` window rule, Hyprland's effect of the same name. A
  matching floating window keeps its width-to-height ratio when resized by
  hand — the Mod4+right-drag or the keyboard resize mode: the axis the hand
  moved more drives, and the other follows the ratio the window had before the
  step, so it locks in at the first pull and does not drift. A tiled window's
  resize is a share of its container rather than a rectangle, so the rule
  applies to the floating resize that changes a window's own size.
- Virtual (headless) monitors can be plugged into a running session on any
  backend, not only under `--headless`. `output.test_add` brings the
  virtual-output subsystem up lazily the first time one is asked for — a
  surfaceless GLES renderer and a frame timer that drives only the virtual
  outputs, beside the real backend's own render loop — so a DRM or nested
  desktop gains a monitor it can place windows on and screencopy, the way
  Hyprland's `output create headless` does. `output.test_remove` unplugs one
  (default: the last virtual output) and refuses a real output's name.
- The `confine_pointer` window rule, Hyprland's effect of the same name. A
  matching rule holds the pointer inside the window while it is focused — the
  cursor stays on a game's monitor without the client asking for a constraint
  of its own. The shell resolves the rule and sends `view.confine_pointer`;
  the compositor's pointer confinement clamps motion to the window's box, and
  a client's own pointer lock still takes precedence. Turning the rule off (or
  unfocusing the window) releases the pointer.
- `motion.windows_out`, Hyprland's `windowsOut` close animation. A closing
  window no longer vanishes: the compositor photographs the last frame it drew
  of the window into a buffer it owns and fades that out, because the client
  destroys its surface before the shell hears of the close — there is nothing
  left for the page to animate. The leaf takes `fade`, `slide`, `slidefade` or
  `zoom`, a duration, and a curve or physical spring, inheriting from
  `motion.windows` then the block's own pace; absent is a fifth of a second
  fading, and `motion.enabled: false` removes at once as before. The snapshot
  is taken in the render pass (where a renderer lives) on every backend, the
  ghost is drawn above the windows until its fade is spent, and a window nobody
  can see — minimized, hidden, capture-forbidden, or a locked session — is
  removed without a ghost. A surface that dies before the photograph falls back
  to the instant removal this replaces.
- `cursor.no_warps` and `cursor.warp_on_change_workspace`, Hyprland's warp
  policy. The compositor never moved the pointer on its own before — focus
  moved, the pointer stayed — so `warp_on_change_workspace` adds the one warp:
  a workspace switch moves the pointer to the centre of the window the shell
  focuses on the new workspace. `0` (the default) leaves it where it was, `1`
  warps, `2` forces the warp even when `no_warps` is set; `no_warps` is the
  master switch over compositor-initiated warps and suppresses mode 1. The
  switch is read from the active set moving in `workspace.list` and paid on
  the `view.focus` that follows it, so an empty workspace — focus to the shell
  — moves nothing. Both keys ride `config.cursor` at runtime and the `config`
  event, and `viewport msg -t config.cursor` names them. A client's own
  `wp-pointer-warp-v1` and a scripted `input.pointer` are asks, not warps, and
  are untouched.

### Changed
- **`chromium` is the default backend** — `nix build`, `nix run`,
  `.#viewport-smithay` and `programs.viewport.shellBackend` all land on the
  browser this flake does not link, where they landed on `cef`. The engine is
  nixpkgs' `chromium` itself, so it tracks every security update nixpkgs
  ships; `cef` embeds the same Blink as a prebuilt blob that moves only with
  `cef-binary`, and the crate has to track that line by hand. It paints at
  0.261% of a core per frame against cef's 0.230 and webkitgtk's 0.240, at the
  same rate, for about 45 MB more PSS than `cef`. `cef` remains the cheapest
  per painted frame and a name to ask for; see `docs/benchmarks.md`.

### Fixed
- The `cef` shell crash-looping against the packaged engine. A dependabot
  bump moved the crate to the 156 line while nixpkgs' `cef-binary` is 151:
  the bindings declared API version 15600, libcef refused it ("Request for
  unsupported CEF API version 15600"), and every call after died on version
  -1 — SIGTRAP, a blank desktop and the built-in layout fallback. The crate
  is pinned to `151.8` again, and dependabot now ignores its major bumps: a
  major is an engine upgrade, and lands with `cef-binary` by hand.
- A shell commit restoring the window that had just been minimized.
  Minimizing the focused window leaves the keyboard idle, and the idle
  floor every shell commit runs picked the newest mapped window with no
  minimized filter — activation restores, so the first commit after the
  minimize brought the window back. A crash-restarting shell did it
  between restarts (the view-ipc CI failure); a live page's next redraw
  after a chord-minimize is the same shape. The rescue layout's focus
  fallback had the same hole. Both implicit paths now skip minimized and
  hidden windows, and with none left the shell takes the keyboard;
  explicit activation — taskbar, foreign-toplevel, `view.focus` — still
  restores.

## [0.8.0] - 2026-11-16

### Added
- Wallpaper extensions: a user script can draw the desktop background, the
  same shape as a layout extension or a custom bar widget. The
  `wallpaper_extensions` manifest names local scripts — the compositor
  validates each name and resolves its path to a file:// URL, remote URLs
  refused — `wallpaper_extension` selects one, and `wallpaper_options` is
  handed to it untouched. The shell calls the selected wallpaper's
  `apply({root, options})` and `clear` on replacement, so two wallpapers are
  never both in force; while one is selected it replaces the picture, film
  and colour wallpaper. Because the extension draws in ordinary DOM and CSS
  it works under every renderer, Vulkan included — no GLSL shader path that
  would silently do nothing on the default renderer.
  `examples/wallpapers/gradient.js` is an animated demo, and
  `docs/wallpaper-extension.md` documents the contract.
- Per-output wallpaper extensions: the `outputs` block gains
  `wallpaper_extension` / `wallpaper_options`, carried to the shell in the
  `config` event as `output_wallpapers`, so each monitor can run its own
  scene. The page-level selection stays the default; an output that names
  none follows it, and an empty extension is no extension on that output —
  the ordinary picture shows there while its neighbours run a scene.
- An OLED drive-budget guard for wallpaper extensions:
  `wallpaper_oled_guard` is `off`, `warn` (the default) or `refuse`.
  `data/shell/panel.js` measures four metrics in linear drive — mean drive,
  the fraction over half drive, the peak, and the fraction over 25% grey —
  reading back what CSS actually painted by rasterising the live desktop
  with the windows and bar stripped, so the measurement is the background
  alone. Warn logs the offending frame and its metrics; refuse also takes
  the extension down and returns to the ordinary wallpaper.
- A live panel-drive bar widget: name `panel` in `bar_items` and the bar
  shows the wallpaper's current mean linear drive as a percentage, with the
  peak, the fraction over half drive and the wash in the tooltip. It samples
  each output's wallpaper every five seconds through the shared panel.js
  rasteriser, and the timer only runs while a bar actually carries the
  module — a desk that never asks for it pays nothing.
- Wallpaper extension options in the settings panel: a descriptor may
  declare an `options` schema — number, text, toggle and choice entries,
  validated at registration — and the panel draws a control per option when
  the extension is selected. Changing a control writes back through
  `config.wallpaper_options`, the same runtime tier as `config.wallpaper`;
  nothing is written to disk. The gradient demo declares angle and duration.
- Notification extensions: the `notification_extensions` manifest and
  `notification_extension` selection complete the extension family — layout,
  widget, wallpaper, notification. A descriptor may define
  `filter(notification)`, returning false to keep a popup off screen while
  the notification still reaches the centre and history, and/or
  `render({notification, el})` to decorate the popup the shell built. Both
  are contained, so a throw is logged and the popup shows as built rather
  than letting a bad script silence the desktop. A badges demo ships in
  `examples/notifications`.
- An idle dim ramp before the blank: `idle.dim_after` / `idle.dim_floor`
  ramp a brightness multiplier from 1 down to the floor across the window
  from `dim_after` to `blank_after` (or, with no blank set, over the minute
  following `dim_after`), holding at the floor until the blank. The dim is
  applied through the compositor gamma, scaling whatever curve the output
  already wears, so a dimmed desk keeps its ICC calibration and any
  night-light client's tint. Any deliberate input brightens it again at
  once. Both keys also ride the runtime `config.idle` setter and the
  `Config` event.
- `border.animated`, a dim drifting focus border for OLED panels: the
  focused border becomes dim and low-saturation — saturation capped at 25%,
  lightness fixed at 42% — and its hue wanders by three sines whose periods
  are pairwise incommensurate, so the load is shared across the red, green
  and blue subpixels and the composite never loops back to the same colour
  at the same time. One custom property written five times a second; nothing
  is redrawn per frame, and it works under every renderer, Vulkan included.
  Absent is off; an explicit false takes the colour back to the ordinary
  focus colour.
- A game mode toggle: `game_mode` in the config file, the
  `config.game_mode` runtime setter (absent toggles, like
  `config.dark_mode`) and a game-mode bind action all reach the same flag.
  The shell zeroes the motion pace — keeping the configured pace to restore
  on the way out — hides the bar, and pauses the wallpaper extensions'
  drift through their optional pause/resume hooks, with a CSS fallback for
  extensions that declare none.
- An idle lock stays blanked, and `lock_transparent` draws the built-in lock
  screen as a translucent scrim over the wallpaper instead of an opaque
  cover. An idle lock no longer turns the outputs back on when its delay
  runs out: the session locks while the screen stays off, and the lock
  screen appears only when input wakes it; a manual lock keeps the
  blank-then-show behaviour. The scrim is only safe because the shell hides
  the desktop furniture while locked, is tunable through `--lock-scrim`,
  and absent is off — the opaque fail-closed cover.
- Lock before suspend: the compositor holds logind's `sleep` delay inhibitor
  and listens for `PrepareForSleep`, so any suspend — the power menu, the lid,
  a `systemctl suspend` — locks the session before the machine goes down and
  resumes on the lock screen. The lock is immediate (the cancellable
  `idle.lock_delay` black window would resume unlocked) and follows the idle
  lock policy: `idle.lock_after` zero or absent, the deck's setting, does not
  lock. Only the session's own compositor (the DRM backend) holds the
  inhibitor; nested and headless instances leave the desktop's suspend alone.
- Gated geometry tracing for placement bugs: load the shell with
  `?vpdebug=1` and the page narrates the tree, the DOM and what the
  compositor was last told — every `view.layout` and `view.visible` it
  sends, every strip render with its column widths and scroll math, every
  pump arm and stop with the reason, FLIP and strip releases, fade and tween
  lifecycles — with a two-second heartbeat snapshotting, per window, the
  last sent box and clip against the measured hole. Off by default and free
  when off: every trace point is a no-op without the flag.

### Changed
- Mod4+Shift+b now locks and blanks — the leaving-the-desk chord. The blank
  chord used to turn the panels off and leave the session unlocked, the desk
  dark but open; it now takes the idle deadline's arrangement through
  `lock_session`, so the outputs go off at once, the lock keeps them off when
  it lands, and input wakes them to the lock screen, never the desktop.
  `lock` and `blank` remain verbs of their own, and Mod4+Shift+x is
  unchanged.

### Fixed
- A shell overlay opened over a captured pointer no longer moves the game's
  camera when it closes: the re-aim guard in `refresh_pointer_focus` now
  checks the pointer constraint on the surface holding the pointer's focus,
  where the lock lives, instead of only the surface under the cursor — an
  overlay has no constraint, so the old check let a leave/enter churn through
  whose enter-back Xwayland delivered to the locked client as an absolute
  motion (aim). The capture-overlay test counts until the event stream
  settles rather than sleeping a fixed window, so a late motion can no
  longer slip past the last count.
- Multi-GPU: a client buffer the scanout card cannot import is copied, not
  dropped. A client that ignores its per-surface feedback and allocates for
  the wrong card used to leave a hole in every screen on the card that
  refused its buffer. The scanout renderer now imports a refused buffer on a
  helper card, draws it into a shadow allocated on the scanout card and
  samples that — the shadow cached per source buffer with a 32-entry
  least-recently-used cap, so the price is a blit per buffer, not a blit per
  frame, with a CPU readback and upload behind the GPU blit for cards that
  share no renderable format. One card: no wrapper, the path is unchanged.
- The shell's copy-buffer modifiers answer to every online card, not the
  primary: on a two-card desk the shell is sampled by both cards in turn,
  and a modifier the second card refused left the shell missing from that
  card's monitors — the shell-shaped hole of the same cross-GPU gap the
  client-buffer copy closed. Offline cards are skipped, so a card mid-reset
  cannot narrow the choice to nothing.
- The geometry pump keeps sampling through a stalled animation: under VRR
  at 240Hz the frame pipeline can pause mid-transition, and the pump read
  three unchanged frames as "settled" partway into a strip scroll — the
  compositor kept drawing the mid-flight scroll, one window over its
  neighbour, until an unrelated relayout re-sent the geometry. The pump now
  asks `document.getAnimations()` whether a transition is still in flight,
  bounds bouts in wall-clock milliseconds rather than frames, and steps
  through a timer watchdog when `requestAnimationFrame` starves.
- Tiled windows clip to the content box, not the border box: a column
  scrolled just past the content edge still met the border box — which
  includes the edge-gap padding the strip and the tiling tree live inside —
  so the compositor drew a few pixels of the client in the gap, a sliver at
  the monitor edge read as a window that never landed in its place. Floating
  windows keep the border box, their rect being in that space and allowed to
  sit over a gap by design.
- The built-in lock screen can find libpam on NixOS: the lock screen opens
  `libpam.so.0` with dlopen, and a NixOS loader has no global library
  directory to find it in — every password was refused and a locked session
  had no way back in from the front. pam joins the wrapper's library path
  for every backend, the NixOS module declares
  `security.pam.services.viewport`, and both dev shells name pam so a
  `cargo run` that locks finds it too.

## [0.7.0] - 2026-11-14

### Added
- Per-device `scroll_button`, `scroll_button_lock` and `drag_3fg` under the
  `input` block (Hyprland's `input:scroll_button`, `input:scroll_button_lock`
  and `input:drag_3fg`): the button scrolling waits for while
  `scroll_method` is `on_button_down` — an evdev button code, not an X11 one,
  so the middle button is 274 and not 2 — whether that button toggles scroll
  mode instead of having to be held, and dragging with three fingers down
  instead of a tap followed by a drag. libinput makes the last of these the
  same device setting `tap_drag` programs, so the two share one state. Also
  set at runtime through `config.input` on the control socket, and carried in
  the `config` event's `input`.
- `cursor.follow_mouse_shrink`, Hyprland's `cursor:follow_mouse_shrink`: the
  invisible rectangle a window presents to focus-follows-the-pointer is inset
  by the given logical pixels on each side, so a pointer over a client's
  shadow or decoration margin no longer moves the keyboard. Clicks, the wheel
  and drags hit the window wherever the pointer really is; only the hover
  focus is shrunk. Zero — the default — keeps the whole bounding box.
- Per-window `blur` rules (Hyprland's rule effect of the same name): the
  compositor draws the framebuffer blur behind the window's whole surface
  tree — the same effect a client gets from `ext-background-effect-v1` —
  whether or not the window asked for it, popups included, so a menu over a
  blurred window blurs too. The shell resolves the rule per window and sends
  it over a new `view.blur` message, the way it already does for `tearing`
  and `opacity`; a rule that stops matching turns the blur back off, because
  the shell re-sends current policy on every rule match. Drawn only where the
  renderer can run the effect — a renderer that cannot draws the window
  sharp, exactly as it would a layer-rule blur. X11 windows keep their
  existing path: their surfaces carry no per-surface effect metadata for the
  request to hang on.

### Fixed
- A tablet pen's position maps across every connected output — the bounding
  box of the layout, the same region the pointer is clamped to — instead of
  being folded onto the first output: with a second monitor plugged in, half
  of every tablet's surface was unreachable. Pressure is unchanged and needs
  nothing: libinput normalizes it to 0..1 and the compositor passes it
  through as it is.

## [0.6.0] - 2026-11-12

### Fixed
- Automatic HDR reads the declared description from a window's whole surface
  tree, not only its toplevel. Wine's Wayland driver puts a D3D swapchain on a
  subsurface — the one DXVK presents through — so a fullscreen Proton game's
  HDR10 buffer was declared on a child surface while its toplevel stayed sRGB,
  and the switch never happened. That is the missing half of the report from
  Resident Evil 2: the game declares `windows_bt2100` (the log shows a PQ,
  BT.2020 description arriving) and the screen still never lit.
- Automatic HDR now notices a fullscreen window that starts declaring HDR
  while it is already fullscreen, and counts HLG as HDR content the way the
  documentation always said it did. The switch used to be re-evaluated only on
  a fullscreen transition and on a configuration reload, so a game that goes
  fullscreen first and enables HDR from its options afterwards — Resident Evil 2
  is one — sat on an SDR output with HDR content and looked dark until
  something else caused a transition. A surface changing its image description
  now schedules the same check, and `is_absolute` (which only PQ satisfies) is
  no longer the test for "is this HDR": PQ and HLG are.
- A new window is scrolled into view by the same layout pass that places it,
  instead of waiting for the compositor to echo the focus request back. The
  scrolling strip scrolls to whichever window it believes is focused while it
  renders, and the shell only learned about a focus it had just asked for when
  that echo arrived — a layout later at best, and in the reported case nine
  seconds later, leaving a signing prompt as a ten-pixel column at the edge of
  the monitor until something else (pressing Mod4) relaid the workspace out.
  The shell now takes the focus it is about to be given before placing the
  window; the echo still arrives and still corrects the rest of the state.
- A window the shell placed no longer stays invisible when no submitted frame
  ever carries it. The compositor now records when a `view.layout` placed a
  window and when a queued flip last carried it, and a placement the frames
  have not caught up with after 250ms gets a warning, a forced redraw and a
  second request before it is reported — with whether the rectangle overlaps
  any output at all, which tells a shell placement fault from a frame-building
  one. This is the reported "new window is not drawn until Mod4 animates the
  bar in": the window was placed, so the placement watchdog had stood down,
  and a client that had already painted had nothing left to commit. Bounded to
  three steps per placement, so a genuinely undrawable window costs log lines
  rather than a redraw per turn of the loop.
- A window the shell faded to zero opacity and never raised again no longer
  stays see-through with only its frame around it. Frames *do* carry such a
  window, which is why the watchdog above never saw it: what they carry is a
  fully transparent window, with the desktop showing through the hole where
  its contents should be. The shell's fade is a debt — it sends
  `view.opacity 0` and is expected to raise it frame by frame — so a visible,
  placed window drawn at zero for longer than any fade takes is paid out
  opaque, with a warning naming how long it waited. The watch survives a blank
  or a lock rather than being lost with the screen. Dimming a layout does is
  untouched: a window the shell means to keep dim rests above zero.
- A `view.layout` whose crop for the window has area but does not meet it is
  dropped and the window drawn uncropped, with a warning naming the crop — that
  cannot be the shell's own intersection with its reserved area, so it is a
  disagreement between the two. An *empty* crop is honoured instead: that is
  how the scrolling layout hides a column scrolled out of its strip, and
  drawing it anyway is how one monitor's column gets painted onto the next.

### Added
- `render:cm_enabled` (Hyprland's master switch, absent on): off means no
  `wp_color_management_v1` global, every client taken as sRGB, every output
  driven as sRGB, HDR neither offered nor kept on, and ICC transforms not
  applied — the profile's calibration ramp still is. Read at startup, like
  Hyprland's, because a Wayland global cannot be taken back from clients that
  already bound it; a reload that changes it says a restart is needed.
- Per-window `tonemap` rules (Hyprland's rule of the same name): `on` (the
  default) and `limited` fold the part of a window's range a dimmer output
  cannot show into the headroom that is left, so highlights keep their detail
  and mid-tones keep their slope; `clamp` scales the source peak onto the
  target's and clips what remains; `off` leaves the clip. The mode rides on the
  surface into the renderer, which carries it in the push block, so an SDR
  window on an SDR screen takes the ordinary path and pays one comparison for
  the feature existing.
- `render:cm_sdr_eotf` — what SDR content is assumed to be encoded with when a
  client declares no image description: `default`/`srgb` (the protocol's
  answer), `gamma22` for undeclared buffers, or `gamma22force` which takes
  declared sRGB as a pure power curve as well. An output with an ICC profile
  always assumes sRGB, because the profile's cube maps sRGB into that panel;
  the assumption rides on a surface's buffers, so a reload takes effect at each
  window's next commit.
- Automatic HDR, Hyprland's `render:cm_auto_hdr` (`0` off, `1` switch to HDR,
  `2` the same with EDID primaries, absent is `1`): a fullscreen window whose
  buffers declare an HDR transfer function — PQ or HLG, through
  `wp_color_management_v1` or a Windows HDR description — switches the output
  it covers into HDR, and the output goes back when the window leaves
  fullscreen or closes. Only a switch the compositor made is undone, so a
  display put in HDR by hand stays there. A `no_auto_hdr` window rule exempts a
  window, and so does a connector that cannot do BT.2020 with PQ. The decision
  runs on the loop turn rather than inside the commit handler that notices the
  window change, because switching a screen costs two atomic commits.
- ICC display profiles are applied, not just read. The transform a profile
  describes is baked into a 33³ cube; the Vulkan renderer uploads it once per
  profile and samples it after the parametric conversion, so each output is
  drawn in its own panel's space rather than sRGB. A display without a profile
  keeps exactly the pipelines it had — the cube variants are separate pipelines
  built on demand, the compositor states the frame's cube before every draw,
  and the renderer skips an upload for a cube it already holds. GLES and YCbCr
  video keep the parametric path; both gaps are written down in the renderer's
  README.
- The rest of Hyprland's group rules: `group.drag_into_group` (a window dropped
  on a group becomes one of its tabs), `group.merge_groups_on_drag` (drag a
  group by its tab strip and drop it on another to merge the two), and
  `group.group_on_movetoworkspace` (a window moved to a workspace whose only
  window on display is a group joins it). The tab strip is the groupbar a group
  is dragged by, and the dragged group and its drop target are shown while the
  hand moves. `group.lock` refuses all of them the way it refuses `auto_group`.
- Per-workspace `animation` and `layout_opts` rules. `animation` names the
  style a switch to that workspace runs (the `motion.workspaces` styles), and
  wins over the leaf's own style for that workspace only. `layout_opts` is the
  layout's own string map for the workspace, handed to it as `context.opts` —
  the hook a `layout_extensions` script is configured through — and both are
  written back by `config.save`.
- The motion tree: `motion.windows`, `motion.windows_in`, `motion.windows_move`
  and `motion.workspaces`, each with its own `style`, `duration`, `ease`,
  four-number `bezier` or physical `spring` (mass/stiffness/damping, integrated
  closed-form), inheriting pace, curve, spring and the on/off switch from
  `windows` and then from the block. Named styles for window entrances (`fade`,
  `popin`, `zoom`, `slide`, `slidefade`, `gnomed`) and for workspace switches
  (`fade`, `slide`, `slidefade`), with a window's entrance scale composed onto
  the layout's own scale and reported to the compositor. Springs drive the
  frame-driven animations — entrances and the relayout slide; CSS flex
  transitions keep their curve. `layers` and `border` leaves are there too: the
  shell's own furniture (bar, notifications, panel and screen-share openings)
  and a window's frame changing colour. `windowsOut` remains for a later
  change — a closing window is unmapped before the shell hears about it, so the
  fade has to be compositor-side.
- Per-workspace `decorate` and `float_gaps` rules (Hyprland's workspace rules of
  the same names). `decorate: false` draws a workspace's windows bare — no
  border, shadow or groupbar — while rounding stays its own rule, and
  `float_gaps` insets the work area floating windows are centred in and clamped
  to, in the `css_gaps` spelling (one to four numbers). Both travel to the shell
  with the rest of the workspace policy and are saved by `config.save`.
- `hyprcursor` themes are read: a manifest plus one zip per shape, per-size
  images, per-cursor resize methods (`nearest`, `bilinear`, `none`), animation
  delays, `define_override` aliases and `nominal_size`, from
  `~/.local/share/icons`, `~/.icons` and `$XDG_DATA_DIRS/icons`. Enabled by
  `cursor.enable_hyprcursor` (absent is on, Hyprland's default), named by
  `HYPRCURSOR_THEME`/`HYPRCURSOR_SIZE` or the configured cursor theme, and
  falling back to the XCursor theme of the same name for a shape hyprcursor
  does not answer — SVG shapes are the one kind this does not render.
- `keyboard.numlock_by_default` latches Num Lock on when the session starts
  (Hyprland's `input:numlock_by_default`). A startup setting applied once after
  the configured keymap is on the seat; a reload or a later `config.keyboard`
  never forces it back on over a manual toggle.
- Per-workspace `no_border` and `no_rounding` rules (Hyprland's workspace rules
  of the same names). `no_border` drops the coloured frame but keeps the focus
  ring; `no_rounding` squares the frame and reports `square` so the compositor
  stops cropping the client to a rounded corner. Both are carried through
  `config.workspaces` and persisted by `config.save`.

## [0.5.0] - 2026-11-12

### Changed
- The Smithay fork is rebased onto upstream master (`8fd9fe0`), 51 commits on
  from `cf43a02a`, with `git range-diff` showing `=` for all four patches; the
  fork's `master` (a plain upstream mirror) is fast-forwarded to match, and the
  old tip is tagged `pre-rebase-fdb4a860`. The renderer followed to the same
  commit in its own repository, so the two pins agree again. Two compositor
  call sites moved with upstream's API: text injected through a client's
  `ei_text` device now arrives as `InputEvent::Special` rather than as its own
  `EiInputEvent` arm, and a virtual keyboard's keymap is applied with
  `set_keymap_from_keymap_file` rather than by stringifying the `KeymapFile`
  (which no longer implements `Display`).
- Crates.io dependencies refreshed to the latest versions their requirements
  allow (zbus 6.2, ureq 3.5, cc 1.11, gtk4/webkit6 0.11.5/0.6.1, and the rest
  of the lock file's patch bumps), in the compositor's workspace and in the
  CEF shell's own lock file.
- Flake inputs updated to their latest heads (nixpkgs to 2026-11-07, crane,
  rust-overlay, flake-utils). That moves the pinned stable Rust toolchain to
  1.99 and nixpkgs' WebKit to 2.54.2, so the WPE backend's WebKit follows to
  2.54.2 — nixpkgs' `fix-bubblewrap-paths` patch was re-verified against the
  2.54.2 tree before the bump. The CEF backend is unaffected: nixpkgs'
  `cef-binary` is still on the 151 line, where the `cef` crate stays.
- GSAP 3.15.0 to 3.15.1; the vendored file and its hash are refreshed and
  verified against the npm tarball.

### Added
- The window-rule `group` matcher (grouped windows only) and the `decorate`
  effect (per-window server/client frames), the last two mechanical pieces of
  the Hyprland rule vocabulary. `group` is re-evaluated as a window moves in
  and out of a tabbed or stacked container; `decorate` overrides the global
  decorations policy for one window and hands the decision back when the rule
  stops matching, over a new `view.decorations` message.
- Two more bind flags, the escape hatches: `dont_inhibit+` fires even while
  a client holds an inhibitor, and `allow_input_capture+` fires even while
  input is captured by a client. Both are pseudo-modifiers like `locked`,
  and neither is shadowed by a plain binding on the same chord.
- Input-capture sessions are offered the clipboard on the same terms as
  remote-desktop ones: `RequestClipboard` before `Start`, `clipboard_enabled`
  answered from that ask, and text bridged through the clipboard history in
  both directions. A plain screen share still may not ask — it has no input
  of its own to paste into.
- The remaining runtime config setters, the ones that needed new machinery
  rather than just a stored value: `config.idle` (with `config.lid`),
  `config.keyboard`, per-device `config.input`, `config.notifications` and
  `config.magnify`. Each is a request variant, an apply arm, a `Config`
  field and an overlay field, so each persists through `config.save` and is
  re-announced in the `config` event. `config.idle` re-arms the idle
  timers, so a deadline turned on while the desk has been quiet gets a full
  period and nothing is woken; `config.keyboard` replaces the seat's
  keyboard, recompiling the keymap, and a keymap xkb refuses is rejected
  over the socket rather than warned about; `config.input` names its device
  (`vendor:product:name`, or `*`) and reconfigures the connected devices at
  once; `config.notifications` re-reads the sound player and the history;
  and `config.magnify` carries the clamped, effective step and ceiling, with
  a lowered ceiling repainting as a reload does. With these, every
  config-file setting that can be changed at runtime has a setter — the
  startup-only ones are listed as file-only by design in `docs/roadmap.md`.
- `config.cursor` on the control socket sets when the pointer image leaves
  the screen — `hide_after_ms`, `hide_on_key_press` and `hide_on_touch`, the
  `cursor` block's runtime half. Zero is off (the cursor never hides), a
  negative deadline is refused whole, and a bare `config.cursor` toggles
  the deadline between never and the shipped 2000ms for keybindings.
  Turning it off while the image is hidden draws it again at once. The
  value rides the `config` event's `cursor` and `config.save` writes it, so
  the settings panel can show and keep the switch. This is the first of a
  series: every config-file setting is meant to gain a runtime setter, and
  the ones that do not have one yet are listed in `docs/roadmap.md`.
- `idle.lock_delay` (seconds) stands the outputs black after a lock is asked
  for, before it actually locks — every lock path, idle deadline, `session.lock`,
  lid and binding alike. Zero or absent is off, and locking is immediate.
  Deliberate input in the black phase cancels and wakes; the release of the
  chord that asked for the lock does not.

### Fixed
- A confined cursor no longer escapes at the output edge. A constraint
  requested while the pointer is not yet over its surface is now
  activated on the first motion with the pointer over it (before, it stayed
  inactive forever, which a native Wayland client requesting once hits
  while Xwayland's re-requests masked it), and the last resolved confinement
  is remembered and held while the pointer stays inside its region, instead
  of a rebuild-window motion resolving to no confinement and crossing onto
  the next monitor. Cleared when the constraint is genuinely removed.
- `config.gaps` and `config.border` refused messages used to partly apply:
  the valid field stayed in `state.config` while the invalid one was
  rejected and the shell was never told. Both setters now validate the whole
  message before changing anything, like `config.wallpaper` already did, so
  the next `view.query` agrees with what the shell draws.
- A headless run no longer plays notification sounds. The sound player
  connected to whatever PipeWire was reachable, which on a desktop is the
  host's, so the integration suite's notification tests sounded through the
  user's speakers; headless is now silent and a nested or DRM session keeps
  its sounds.
- `viewport msg -t` now offers all five request types it was missing —
  `view.opacity_rule`, `view.tearing`, `view.idle_inhibit`, `gesture.capture`
  and `ai.login` — which previously exited 2 with "unknown message type"
  without sending anything while `--raw` delivered them. The completeness
  test now reads the offered set off `viewport_ipc::Request` itself instead
  of pinning the count to a literal, so the next missing type fails loudly.
- `cargo clippy` under rustc 1.99 (which newly lints `chunks_exact` and
  `drain(..).collect()`): six call sites moved to `as_chunks`/`as_chunks_mut`
  and one to `std::mem::take`. Purely mechanical; no behaviour change.
- The IPC tests' scratch directory shrank (`v-ipc-*`): with a long `TMPDIR`
  (what `nix develop` sets) the control-socket path sat one byte past the
  107-byte unix limit, depending on how many digits the thread id had, and
  failed `cargo test --workspace` under `nix develop` while passing
  elsewhere.

## [0.4.0] - 2026-10-20

### Added
- An X client's emulated input now reaches the desktop. Xwayland ≥ 23.2 can
  hand a client's XTEST calls to libei and negotiate the session through the
  RemoteDesktop portal, and the compositor now starts it that way — the switch
  on, and the session bus in an environment smithay otherwise clears — so
  Steam Input's desktop layout moves the real cursor, `xdotool` works outside
  X11, and a controller that used to need a uinput bridge has a second path
  with a consent prompt in front of it. The prompt asks about the cursor, and
  the cursor is what the request is offered: the shape asks for the keyboard
  too, and an X client's keys already have a path to this seat.
  `tests/xwayland-xtest-portal.test.sh` follows the request from the X client
  to the refusal that stands in for a chooser on a headless runner.
- Animated wallpapers. A GIF — or an animated WebP or APNG — is a
  `background-image` the engine animates by itself, with all five fittings
  including `tile`; the shell tests now pin that path down. A video cannot be
  a `background-image`, so the shipped shell plays a `.mp4`, `.m4v`, `.mov`,
  `.webm`, `.ogv` or `.mkv` in a muted, looping `<video>` under the desktop:
  `fill`, `fit`, `stretch` and `center` become `object-fit`, `tile` fills the
  screen because a film has no still frame to repeat, and a terminal behind
  the page stops and unloads the film instead of leaving a decoder running
  where nothing can be seen. Which codecs actually play is the engine's, as
  with any picture format. A config event about something else does not
  restart the film, and switching back to a picture unloads it.
- `input.scroll` turns the wheel over the control socket, in notches on
  either axis — positive up, positive right, as `tray.scroll` counts them —
  completing the synthetic-input family `input.pointer`, `input.button` and
  `input.key` began. Each notch goes out as one detent: fifteen units of axis
  distance and a hundred and twenty of v120, the same conversion
  remote-desktop discrete scroll passes through, so a scripted scroll and a
  remote one reach the client as one event (`crates/viewport/src/input.rs`'s
  `inject_scroll`, `wheel_notches` in `crates/viewport/src/screencast/
  remote.rs`). Like the rest of the family it is refused on an untrusted
  client and while the session is locked.

### Changed
- The smithay fork is rebased onto upstream master (`cf43a02a`) and its
  virtual-keyboard patches are gone: upstream's own rework of
  `zwp_virtual_keyboard_v1` — requests arrive as ordinary input events from a
  device on the seat, through `process_virtual_keyboard_event` — landed the
  same idea they carried, keys from a script reaching the compositor's
  bindings, chords and grabs the way ones from a real keyboard do, so they
  dropped out of the rebase as it was arranged they would.
  `crates/viewport/src/input.rs` consumes the upstream shape now: the
  duplicate of the lock floor and the chooser that the old hook carried is
  deleted, the device's keymap is activated on the seat while its keys are
  read and the seat's own is put back when the device goes, and the fork's
  delta is three patches — asynchronous flips, the renderer's acquire point,
  and the `_NET_WM_STATE` read-back the fullscreen fix in Fixed rides on.
  Upstream's text-input activation hooks arrive with it too, so the
  keyboard-state read the OSK depends on runs on both edges of a client's
  `enable`/`disable` (`TextInputActivation`) instead of waiting for the next
  repaint or focus change. The renderer's own pin moves to the same upstream
  commit (its `ab93b4c4`), because the `[patch]` redirect only holds while
  the two name the same one.
- **`cef` is the default backend** — `nix build`, `nix run`,
  `.#viewport-smithay` and `programs.viewport.shellBackend` all land on the
  embedded Chromium again, where they landed on `servoshell`. Of the three
  backends that build no engine, `cef` is the cheapest per painted frame
  (0.230% of a core against `webkitgtk`'s 0.240 and `chromium`'s 0.261) at the
  same rate, for about 145 MB more resident than `webkitgtk`. `servoshell`
  remains the lightest desktop measured and the slowest to paint (14 frames a
  second against 43 to 48); see `docs/benchmarks.md`.

### Fixed
- Screen sharing works again on a machine that has run tests. The
  desktop-wide bus names — the portal backend name,
  `org.freedesktop.Notifications`, `org.freedesktop.ScreenSaver` and
  `org.kde.StatusNotifierWatcher` — are now asked for only by the session's
  own compositor, the one on DRM, which is the rule `main.rs` already applied
  to `export_session_environment` and this extends. A `--headless` or nested
  instance answering on the session bus is a leftover test answering for a
  desktop nobody is looking at: one such instance can hold the portal name for
  hours, and every screen share from the session's applications is then routed
  to its stuck state ("screencast: the session is locked") while the compositor
  the user is looking at sits queued behind it. A name queued behind a dead
  holder comes back by itself; one queued behind a live holder that never
  exits does not. A test's claims on its own private bus are unchanged — that
  is one where the test instance IS the desktop, and the integration tests
  grep the log for `claimed ...` to see it.
- A game that sets fullscreen by writing `_NET_WM_STATE` itself opens
  fullscreen. Wine is the client that does this: it sets
  `_NET_WM_STATE_FULLSCREEN` by writing the property after mapping its window
  rather than by sending the EWMH `ClientMessage`, and nothing read the write
  back — the property said fullscreen while the window sat in its tile. The
  smithay fork re-reads the property on `PropertyNotify` and offers the change
  to `WmWindowProperty::NetWmState`, but only when the value actually differs,
  so the compositor's own writes never arrive at the handler as if a client
  had asked; `crates/viewport/src/handlers/xwayland.rs` implements
  `property_notify` to answer it exactly as the `fullscreen_request` path
  does. The pre-map property and the post-map `ClientMessage` shapes already
  worked, which is why this hid for as long as it did: Final Fantasy XVI's
  Proton launch is the case it was chased through, and `request` and
  `unrequest` from Wine now open and leave fullscreen like anything under
  wlroots.
- A plain `xdg-dialog-v1` hint no longer floats a window. GTK's GDK takes
  an `xdg_dialog` object for every toplevel it commits and only toggles
  `modal` on it, so every GTK window — ghostty's terminal among them —
  carried the bare "this is a dialog" hint and opened as a floating box.
  Only the modal reading floats now — the one that still means a window
  that came up to be dealt with and go away — and a non-modal dialog that
  is one still floats by its parent, as every parented dialog does.
- HDR works in games under Proton. `wp_color_management_v1` was bound at
  version 1 and refused both of the protocol's pre-defined Windows
  descriptions, `create_windows_scrgb` among them — and Wine reads the feature
  advertising that request, not the monitor, as the answer to whether the
  display can do HDR at all. Every output therefore reported no HDR, a DXGI
  output's colour space stayed sRGB, and no game offered an HDR mode whatever
  the compositor's own `Mod4+Shift+p` said. The global is now version 3, both
  descriptions are implemented (`windows_bt2100`, the HDR10 one, only exists
  from version 3), a client bound at two or more gets `ready2` and
  `preferred_changed2` rather than the deprecated single-number forms, and
  `get_information` on a well-known description answers `no_information` as
  the protocol requires. Wine still needs the output itself in HDR before it
  calls a display HDR-capable, so `Mod4+Shift+p` comes first — the same order
  KDE asks for.
- Scrolling works in Chromium-family clients, Steam's included. The axis path
  refreshed the pointer focus before forwarding each scroll, and that refresh
  is a pointer *motion*: an absolute event with no relative component.
  Xwayland posts such a motion on the absolute pointer device rather than the
  relative one it drives everything else through, and a Chromium-family client
  reads scroll valuators per device — so the notch that arrived after the
  switch was dropped. The wheel did nothing at all in Steam or Chromium while
  `xev` still received buttons 4 and 5 and Firefox still scrolled, because the
  scroll was being delivered the whole time to a client that had stopped
  reading it. The refresh was also redundant: the motion path runs the same hit
  test for every pointer event, and the paths that change what is under the
  pointer — a map, an unmap, a relayout — refresh it themselves. The shell's
  own scroll still asks that hit test, directly, and only while the shell is up.
- Copying in a Wayland client is visible to X11 applications. The clipboard is
  one selection spoken by two protocols, and Xwayland owns the X11 side on the
  compositor's behalf only when it is told to — nothing else calls
  `SetSelectionOwner` for it. The compositor told it about copies made *by* X
  clients and about nothing else, so a copy made in a Wayland client left the
  X11 CLIPBOARD owned by nobody: `XGetSelectionOwner` answered `None`, and
  pasting into Steam, a browser or an X terminal read nothing at all. Both
  places a selection is set now hand it over — a Wayland client's copy, in
  `SelectionHandler::new_selection`, and the clipboard history, in
  `offer_clipboard` — and `tests/xwayland-clipboard.test.sh` fails against a
  compositor that does not.
- A new window no longer opens in the top-left corner. A window joins the
  shell's `views` before its element leaves the template's detached fragment,
  and `flipFrom` — which animates a relayout by inverting it — reads the
  rectangle it measured there to decide where the window came from. A detached
  element measures `0,0,0,0`, and zero is a *truthy* rectangle, so the guard
  that exists to skip new windows (`if (!from) continue`, commented "was hidden
  or is new") let every one of them through and parked it at the page origin to
  slide it back in from there. The compositor follows the frame by resampling
  the window's rectangle, transforms included, so the client surface really was
  told it was in the corner — and a client that ignores the configure it is
  handed, which is every fixed-size dialog, sat there until the next relayout
  happened to ask again. Switching windows is such a relayout, which is why the
  window looked like it corrected itself once you looked at something else;
  `pinentry` shows it more than anything, because it is spawned by gpg-agent
  with a parent and `min == max`, so it is floated and takes this path every
  time, while the application that summoned it is still working. A rectangle
  with no extent now carries no position to animate from, so a new window
  appears where it belongs and the FLIP is left to the windows that moved.
  `pumpGeometry` also resets its frame ceiling on every re-arm rather than only
  when it starts a loop: a window opening while a pump was winding down
  inherited the frames that loop had left, which was routinely fewer than its
  own 130ms slide needed, and sampling stopped with it still in flight.
- `viewport msg -t view.capture --capture true` is no longer reverted. The
  compositor re-derived a conservative `capture: false` answer on every title,
  app-id, tag, icon or content change (`notify_props`) and on config reload, so
  an explicit grant was undone the next time the window's identity changed —
  which Chromium does constantly while loading a page. A window now carries
  whether a `view.capture` has resolved it, and the conservative re-derivation
  stops once it has: the answer stands until another `view.capture` arrives,
  and the shell still re-resolves on the changes that matter. Losing a shell —
  its process dying, or the embedded web process — drops those resolutions and
  the conservative rule stands again, so the fail-closed answer does not go
  with the shell that gave it.
- A fixed-size X11 window floats rather than being tiled. Steam's self-updater
  is the window that made this concrete: SDL gives it `WM_CLASS`, a title, a
  `WM_NORMAL_HINTS` whose minimum and maximum are the same 320×140, and an
  `_NET_WM_WINDOW_TYPE` of `NORMAL` — the type that means "an ordinary window",
  which says nothing about being a dialog — with no `WM_TRANSIENT_FOR`, so the
  one size it will accept is the whole of what it says about itself.
  `wants_floating` read type,
  transient and size, but its size check sat below an xdg-only early return,
  and the bounds it compared came from the surface's xdg cached state, which is
  empty for every X11 client. Both answered "no opinion", so the updater was
  tiled into a column built for something else, Xwayland resized it to the
  tile, and the client painted its 320×140 of content into one corner of it.
  The check is reached by either protocol now and an X11 window's bounds come
  from Xwayland's parsed `WM_NORMAL_HINTS` — which also means `view.added`'s
  `min_width`/`min_height`, zero for every X11 window until now, say what the
  client accepts.
- An X11 window that paints before Xwayland has paired it with a surface is
  announced anyway. The window arrives over the X11 connection and the surface
  it paints into over the Wayland one, and nothing orders the two against each
  other, so a client that maps and paints in one go — SDL does, and Steam's
  self-updater is an SDL window — could have its first commit dispatched while
  the pairing was still in flight. That commit found no window to attribute it
  to, and a client with nothing left to draw never commits again: the window
  was never announced, so it was never placed, so it was never sent the expose
  that would have made it paint again. The pairing now runs the check that
  commit would have. Reproduced on a loaded machine, where it was one window in
  five.
- A screen share no longer redraws every monitor on the desk. `feed_casts`
  asked every output's render pass for a frame — its gate was "does any share
  want a frame", with nothing about which screen the share was of — and the
  line that kept a share flowing set `needs_render`, which draws all of them.
  Sharing one screen therefore redrew the others, and a redraw is what invites
  every client on an output to paint again, so a recorder on a second monitor
  repainted its own preview thirty times a second for a picture nobody was
  sharing. That line was also the only thing keeping a share alive, and it was
  reached only on a turn where a frame was due: a still desk showed one frame
  of a share and then froze until the mouse moved, which is the freeze the
  comment above it says it exists to prevent. The deadline is the share's own
  now, on a timer of its own, and only the output a share is served from is
  asked to draw.
- `viewport msg -t input.button --button 272` sends a number, not the string
  `"272"`. The CLI types a bare flag value against one global list of field
  names, and the tray's `button` — a word, `primary` or `menu` — is on that
  list, so every evdev code left as text and the compositor refused it as a
  bad body: no spelling of the flag could click a button from a script. The
  tray entry now carries its own `strings` list, the mechanism its `id`
  already used, and `button` is the number `input.button` takes everywhere
  else.

## [0.3.0] - 2026-09-09

### Fixed
- The floating bar's blur no longer blurs the bar itself. The overlay's
  framebuffer effect was pushed *before* the shell texture in the render list,
  which is front to back, so it rendered on top of the bar and captured the
  bar's own pixels — workspace numbers, window titles and widgets came out
  smeared. It is now pushed after the texture, so it captures the windows
  underneath and the bar is drawn sharp over it, the same order the
  client-surface path already uses.
- Notifications are drawn again on a monitor that is not fullscreen. Popup
  suppression asked whether *any* workspace in the session held a fullscreen
  window rather than whether the workspace the message was about to be drawn on
  did, so a video taken fullscreen on the second monitor silenced every
  notification on the first, and a claim left on a workspace nobody was looking
  at silenced them for the rest of the session. The sound kept playing because
  the compositor plays it on the D-Bus thread before the shell is asked for
  anything, which is what made a notification heard and never seen. The gate
  now asks the per-output question the bar is already hidden by
  (`fullscreenOn(output.workspace)`), and a window's claim is cleared by id on
  the close and client-unfullscreen paths so it cannot outlive the window or
  follow it to a workspace the entry was never updated for.
- Portal screenshots are answered again. `service_screencopy` returned early
  when the `zwlr_screencopy` queue was empty — which is the ordinary case —
  before it reached `service_portal_screenshots`, and the DRM backend only
  called it at all when a screencopy or image-copy request was waiting. With no
  unrelated capture client in flight, an `org.freedesktop.impl.portal.Screenshot`
  request sat in `pending_screenshots` until the portal frontend timed out. The
  portal half is now served first, the DRM gate includes `pending_screenshots`,
  and `handle_screenshot` marks the desktop dirty so an idle output renders the
  frame the screenshot is taken from.
- A portal screenshot of a rotated or flipped output is the right way up. The
  region and the encoded size were taken from the untransformed mode while
  `read_output_pixels` renders into `transform_size(mode.size)`, so on a
  90°/270° monitor the readback was cropped on one axis. It now uses the
  transform, as the image-copy path already did.
- Image-copy capture frames whose window has closed or whose output has been
  unplugged are failed rather than held for the rest of the session. Nothing
  served them once their target left every output pass, so the client's buffer
  was pinned, the client waited for a `ready` that could never come, and the
  capture buffer pool could not be released. `reap_pending_capture_frames` runs
  on the housekeeping tick beside the screencopy reap.
- Portal-granted global shortcuts no longer fire while the session is locked.
  The `locked` flag added in the previous commit gates the configured bindings
  through `match_binding`, but the global-shortcut path is matched before that
  and was left open — a grant that launches a command or drives push-to-talk
  ran at the lock screen and swallowed the key instead of forwarding it. It is
  skipped while locked, and the key reaches the lock screen as before.
- The media widget draws again after a player exits and returns. Clearing the
  widget detached its cached elements but left `el._mpris` pointing at them, so
  every later update wrote into detached nodes and the widget stayed blank for
  the session. The cache is cleared with the children, a node is re-appended if
  it is detached, and the cover is created up front and hidden rather than
  appended after the text when art arrives late.
- Closing a window on a background scrolling workspace keeps that workspace's
  column. `collapse` asked `layoutModeOf()` with no workspace, which answers for
  the one being rendered, so a close on a scrolling workspace behind a tiling
  one inlined its only column into the root and turned a stack into side-by-side
  columns. The workspace is threaded through from each caller.
- The first frame of a scrolling strip no longer slides in from the left. The
  code read `scrollOffsets.has(workspace)` after writing the map, so the branch
  that starts a new strip at its final offset was dead. It is read before the
  write now.
- Clicking the overview thumbnail of the workspace an output is already showing
  closes the overview instead of switching to the previous workspace, which is
  what `workspace_auto_back_and_forth` did with a switch to where you already
  are.

### Added
- The remote-desktop clipboard works. `org.freedesktop.impl.portal.Clipboard` is
  served, `RequestClipboard` is answered through `Start`'s `clipboard_enabled`
  field, and `SelectionRead`/`SelectionWrite`/`SelectionWriteDone` bridge text
  between the remote session and the compositor's clipboard history — so a
  remote desktop can paste what was copied locally and the local side can paste
  what the remote copied. Text only, like the history itself; input-capture
  sessions still answer false.
- `outputs.<name>.icc` loads a monitor's calibration from an ICC profile. Only
  the `vcgt` tag is read — the table a profiler stored for the video card — and
  it is composed under any client gamma ramp, so a night-light client and a
  monitor profile both reach the screen. Hyprland's `render:icc_vcgt_enabled`
  is the same idea, and this is the first half of ICC support: the `vcgt` tag
  is a table, not a colour transform.
- `ext-background-effect-v1` is advertised on DRM again, through the Vulkan
  renderer. `VulkanFrame` grew `FrameContext`, a render-pass-safe capture into a
  downsampled offscreen image, and a nine-tap blur pipeline — the same kernel
  the GLES path runs — so the DRM backend offers the global when its renderer
  can draw the blur. Nested and headless sessions already had it; on real
  hardware no client got it at all before this.
- The shell's own chrome can blur the windows behind it. An `OverlayRect` sent
  in `shell.overlay` may carry `blur: true`, and the compositor draws the same
  framebuffer-effect element a client's request would under that piece of the
  shell's texture. The floating (`auto`) bar uses it, so the windows under the
  bar are glass rather than an opaque strip.
- `"bar_blur": false` leaves the floating `auto` bar flat. The blur is a
  compositor framebuffer effect, so a desk that would rather not pay for it —
  or would rather see the windows under the bar sharply — can turn it off
  without giving up `bar: auto`. Docked and hidden bars never blurred.
- A top-level `env` block sets environment variables for the session and every
  program it starts. It is applied before any backend opens, so the compositor
  itself sees it, and handed explicitly to each child so a value changed on
  `reload` reaches the next program. The `gpu`, `pixel_format` and `cross_gpu`
  keys and their flags still win for the variables they own.
- Workspace rules gained Hyprland's `persistent` (keep an empty workspace),
  `default_name` (the name a workspace takes when it is first created) and
  `on_created_empty` (a command run the first time a workspace is switched to).
  A ruled workspace is now made when something switches to it rather than at
  config load, so `on_created_empty` starts nothing for a workspace nobody
  visits.
- A `binds` entry may be an object with an `action` and a `description` —
  Hyprland's `bindd`. The description is shown instead of the raw action in the
  tutorial on an empty desktop and in `bind.list`; an object with no `action`
  claims the chord and does nothing, as a `null` does.
- Bindings carry eight more flags, written as pseudo-modifiers the way `locked`
  already was. `release+` fires on the key coming up rather than going down,
  `non_consuming+` (or `transparent+`) runs the action and still lets the key,
  button or scroll through, and `ignore_mods+` matches whatever modifiers are
  held. `repeating+` fires again at the keyboard's repeat delay and rate while
  the key is held, `long_press+` fires only after a half-second hold,
  `universal+` (or `submap_universal+`) matches in every binding mode, and
  `click+` / `drag+` fire a button binding on the release depending on whether
  the pointer moved past `drag_threshold`. The two halves of a chord do not
  shadow each other, so one chord can do one thing on press and another on
  release.
- Per-device `scroll_factor` and `emulate_discrete_scroll`. The factor
  multiplies the continuous amount and the discrete steps alike, so a wheel
  and a touchpad on the same device move together; the emulation synthesizes
  wheel-like steps for a touchpad that only reports a continuous amount.
- `cursor.hide_on_key_press` puts the cursor away on the next keystroke and
  brings it back on the next pointer motion — Hyprland's setting of the same
  name, and the opposite half of the existing `hide_after_ms`.
  `cursor.hide_on_touch` does the same for a finger on a touch screen.
  `keyboard.rules` and `keyboard.model` name the xkb rules file and keyboard
  model beside the layout, variant and options that were already there.
- Named special workspaces, Hyprland's `special:NAME`. A rule can send a window
  to one, `special.toggle NAME` shows or hides that space as an overlay on the
  active output, and `special.move NAME` sends the focused window there. The
  bare `scratchpad` is the same space under the name its chord already used, so
  existing configs are unchanged; a named special is saved with the window and
  restored hidden.
- A `group` block controls what a new window does when it opens from inside a
  tabbed or stacked container. `auto_group: true` joins it, `false` splits
  beside it, and absent keeps the historical axis rule. `group.lock` locks the
  focused container against new windows — Hyprland's `deny_from_group` for the
  whole container — and toggles back.
- Window rules match Hyprland's vocabulary beyond `app_id` and `title`:
  `class`, `initial_class` and `initial_title` take the same `contains`,
  `equals` and `regex` conditions, and `xwayland` and `modal` take a boolean.
  The compositor now says whether a window is an X11 client, which the page
  cannot work out for itself; `modal` is a floating window with a parent, and
  `content` matches the `wp_content_type_v1` declaration — re-sent as
  `view.props` when it changes, so a game that starts playing is matched then.
  The
  shell-side effects gained `focus: false`, `animation: false` and
  `min_width` / `min_height` / `max_width` / `max_height`. The compositor-side
  effects `tearing: true` and `idle_inhibit: true` are honoured too, through
  new `view.tearing` and `view.idle_inhibit` messages.
- A `motion` block tunes the shell's animation without shipping a stylesheet.
  `duration`, `slow` and `ease` land on the `--anim`, `--anim-slow` and
  `--ease` custom properties every transition and tween already runs on, and
  `enabled: false` is the system's reduced-motion setting in another form. The
  system setting still wins, and the read-once timing cache is cleared on
  reload so a changed pace takes effect on the next transition.

### Changed
- VRR's desired state no longer walks every window's whole surface tree — popups
  and subsurfaces included — once per output per frame. `Off` and `Always` are
  answered by the configured mode alone, which is the default desktop; the
  traversal now only runs for the modes whose answer actually depends on
  fullscreen or content type.
- A screencast's targets are resolved once per output frame. `draw_into_casts`
  resolved them itself and `feed_casts` resolved them again, cloning output
  handles each time, so the comment claiming a single resolution was not true
  of the code. The list is resolved once and handed to both.
- The IPC writability sweep allocates only when a client actually has a backlog.
  The `any` guard that made the common case a scan and no allocation was removed
  by the previous performance pass; it is back, with the single collection pass
  kept for the case that needs it.
- Cursor lookups no longer build a `String` key on every frame. The cache is
  keyed by name and then by scale, so a frame that draws the pointer looks up
  the already-loaded cursor by the borrowed name it was asked with.
- The IPC framer remembers how much of its accumulator it has already scanned.
  A message larger than one 4 KiB read was re-scanned from the start on every
  chunk, which is quadratic in the message size — a 1 MiB `shell.overlay` cost
  on the order of a hundred million byte comparisons.
- The shell's command queue coalesces pointer motion and axis. The web thread
  drains only between GLib iterations, so a pointer moving while WebKit is
  inside a long task accumulated one queue entry per event and replayed a stale
  path once it caught up; only the latest position before the next event
  matters, and any other command seals it in place so a motion before a button
  press is still delivered before it. The message mailbox the page posts into
  is capped as well, dropping the oldest rather than growing without bound.
- Notification sounds are played by one worker thread through a bounded queue
  instead of a fresh thread and PipeWire client per sound. A burst could
  otherwise start threads and bus clients without limit; the queue drops the
  newest once it is full rather than blocking the D-Bus thread.
- NetworkManager's saved connections are cached instead of re-read on every
  property signal. `read` runs for every `PropertiesChanged` — most of which
  are a single access point's strength moving — and rebuilding the list cost a
  `ListConnections` plus a `GetSettings` per saved connection each time, almost
  always to be discarded by the unchanged-snapshot comparison. Opening the
  picker clears the cache so its one-click-join flags are fresh.
- The shell indexes leaves by `treeGeneration` instead of walking every
  workspace on every `findLeaf`. `workspaceOf` is called once per window per
  geometry pass — several times a frame — which made the walk quadratic in the
  number of windows. An entry is believed only while the parent it names still
  holds the leaf under the root it names, so a missed generation bump costs a
  walk rather than a wrong answer.
- `output_wants_tearing` returns before walking the space and locking the
  output's layer map when no surface has asked to tear, which is the common
  case and runs once per output per frame.
- Hit testing resolves a window's scale and clip once instead of three times.
  `surface_under` and `window_under` called `clipped_out` and `unscaled`, and
  each looked the view up again — three index lookups per window per pointer
  motion for two values.
- `cursor::clamp` reads the output geometries in one pass and allocates
  nothing, instead of collecting them into a `Vec` on every pointer motion.
- Dependencies are current. The lockfile catches up under its existing
  requirements, and the five crates.io dependencies whose major version had
  moved are bumped: `ureq` 2 to 3 (its API is `http`-crate shaped now, and its
  three per-phase timeouts are one end-to-end one), `base64` 0.22 to 0.23,
  `pipewire` 0.9 to 0.10, `glow` 0.16 to 0.18 and `cef` 149 to 152. The Smithay
  fork is rebased onto upstream `0ff00983` — two documentation commits, with all
  four patches replayed unchanged — and the renderer follows to the same base,
  which keeps the workspace's `[patch]` a redirect rather than a downgrade, and
  the flake's `outputHashes` are rehashed to the same revisions.
  `flake.lock` moves to the current nixpkgs and rust-overlay; the compiler is
  unchanged. The Servo shell's engine pin moves from 0.5.0 to 0.6.0; the public
  embedding surface it uses is unchanged, and `webgl` is named explicitly
  because 0.6.0 made it an optional feature.

## [0.2.0] - 2026-09-06

### Changed
- The Nix build compiles the dependency graph once and reuses it. `flake.nix`
  builds the compositor and the CEF shell through crane: `buildDepsOnly` keys
  the dependency layer on the lock file, the manifests and the native inputs
  alone, so editing a `.rs` file no longer rebuilds smithay, the renderer and
  the rest in the sandbox. A full clean build is unchanged; a one-line change
  went from nine and a half minutes to three on the servoshell backend. The
  two git pins and their content hashes carried over — and had quietly stopped
  checking anything, which the next entry fixes.
- The Smithay fork is rebased onto upstream master at `809004787`: the four
  patches — the async flip, the two virtual-keyboard hands-over and the
  acquire point — replayed clean. The compositor's pin moves to the rebased
  tip, the renderer follows upstream to the same base it was rebased onto,
  and the rest of `Cargo.lock` picks up what had drifted since.

### Added
- `wp-color-representation-v1` lets a client say what its Y'CbCr buffers mean:
  the matrix, the quantisation range and the chroma siting a DMA-BUF cannot
  carry. Only the three matrices the Vulkan sampler can be told are advertised,
  the declaration is double-buffered like other surface state, and a commit
  verifies it against the buffer's format. The renderer applies it at import in
  place of the height-based matrix guess and the narrow-range default; the
  import cache gained the honoured declaration in its key.
- `ext-background-effect-v1` now provides bounded, region-aware blur for normal
  Wayland surfaces on nested and headless GLES backends. Effects follow surface
  trees and associated popups through display and capture, remain behind private
  redactions and lock isolation, and are not advertised by unsupported
  DRM/Vulkan renderers.
- Ordered `layer_rules` can match layer-shell namespaces by substring, exact
  value or regex and compose opacity, capture exclusion, blur intent and a
  same-protocol-layer `z_index`. Mapped surfaces update in place on config
  reload; capture denial blacks out their full tree including popups, while
  lock-screen ordering remains absolute.
- Input capture portal support for sharing the local keyboard and pointer with
  tools such as input-leap after explicit shell consent. Sessions use receiver
  libei contexts, activate only across validated exterior output barriers, and
  are revoked on lock, VT pause, topology change, frontend loss, or
  `Ctrl+Alt+Escape`; touch is not advertised.
- Layouts can claim live touchpad gestures without taking unmatched sequences
  from clients. The scrolling strip follows a three-finger swipe one for one,
  while the canvas zooms continuously under a two-finger pinch; configured
  discrete gestures retain priority.
- Window opacity policy now supports active, inactive and fullscreen
  compositor-side multipliers, plus per-window rule multipliers. Policy composes
  with existing layout and fade opacity instead of overwriting animations.
- XWayland clients can now start validated interactive move and all eight-edge
  resize grabs from their own titlebars. They share the native Wayland
  shell-owned delta path and are cancelled if the target disappears.
- Notification popups can be silenced manually with `Mod4+Shift+i` or
  `notifications.dnd on|off`, and are silenced automatically while any window
  is fullscreen or a screencast is active. Existing popups disappear at once,
  while every notification remains available in history and is never replayed.
- Volume, microphone and brightness bindings now show a transient,
  pointer-transparent OSD on the active output. Built-in typed actions perform
  each change and read back its result without requiring a visible status bar.
- Native xdg-shell titlebar move and resize requests now use validated pointer
  grabs and the existing shell-owned delta path, including all eight resize
  edges, without moving layout policy into the compositor.
- Positive numbered workspaces can override `output`, `layout`, `tiling_mode`
  and individual `gaps` fields through the `workspaces` config object. The
  shipped shell keeps 1 through 9 by default, creates larger IDs lazily, honours
  ext-workspace create/remove/activate/assign, and saves names, empty workspaces,
  homes and runtime layout choices in existing session state.
- Existing windows now re-evaluate first-match rules when identity properties
  change or configuration reloads. Newly explicit layout actions apply without
  destructively undoing manual state when a rule disappears, while capture
  permission is resolved on every change and tightened conservatively first.
- Minimize now works across native Wayland, Xwayland, shell IPC, taskbar
  activation, and foreign-toplevel management. Minimized windows retain their
  prior layout place and taskbar entry, lose focus, and restore on activation.
- Native Wayland, Xwayland, and foreign-toplevel maximize requests now fill the
  usable workspace while preserving the bar, gaps, border, and prior window
  placement. `Mod4+m` toggles the same state.
- Window rules accept `capture: false`. Output, region, desk and direct-window
  captures replace matching client pixels, native and related X11 popups, and
  the shell frame with opaque black; portal source selection and restore omit
  private windows. Denials apply before the shell answers, so privacy fails
  closed during shell startup or failure.
  Sandboxed clients no longer receive direct screencopy globals and must use
  the consent-bearing portal.
- Outputs can explicitly mirror another same-GPU physical head. Mirror sinks
  scan out the source scene without creating a second desktop, workspace or
  input rectangle; settings and `output.layout` still expose every physical
  head. Per-output VRR now supports `off`, `always`, `fullscreen` and
  `game-or-video`, with configured and effective state published separately.

### Fixed
- The `outputHashes` for the two git dependencies pin what the build actually
  compiles. They key on the whole Cargo.lock `source` string now, the way crane
  looks them up; under the `name-version` keys buildRustPackage used every
  lookup missed since the crane migration, and crane takes a miss as a warning
  and an unchecked `fetchGit` — the vendored smithay and renderer contents had
  no hash standing behind them.
- ScreenCast now refuses a request when no trusted consent UI is available
  instead of silently sharing the first source. The Screenshot backend now
  accepts calls only from the current desktop-portal frontend.
- The screencast restore integration test now checks the permission model the
  compositor implements: restore while its application-scoped, in-memory row
  still exists, and ask again after a compositor restart. Its private D-Bus has
  no activation directories, so the host's real portal frontend cannot take
  the fake frontend's name between passes. The notification-centre test now
  sends a replacement from the same D-Bus connection as the original; two
  `gdbus` processes have different owners and were correctly refused.
- Out-of-process shells now have a four-megabyte, byte-counted outbound IPC
  queue. The old 64 KiB batch limit bounded one write but left the channel
  behind it unbounded, so a page producing messages faster than the compositor
  drained them could grow the shell process without limit. Overflow now closes
  the connection instead of dropping an arbitrary state-changing command.
- Launcher commands now expand Desktop Entry field codes according to the
  specification: file and URL placeholders remove only themselves, `%%`, `%c`,
  `%i` and `%k` are expanded, and an unterminated quoted command is refused.
  In particular, an argument after `%U` is no longer mistaken for part of the
  placeholder and silently discarded.
- The launcher finds entries below subdirectories of `applications/` and uses
  their desktop-file IDs for overrides. Its worker caches the parsed tree for
  two seconds and keeps only the newest pending filter query, so typing no
  longer queues a filesystem scan for every stale keystroke.
- The default device — where the shell allocates, what clients are told about,
  the card behind the capture targets and the shell's copy modifiers — is the
  first GPU that is online rather than `devices[0]` no matter its state. A
  primary card that is mid-reset or gone during a hotplug previously answered
  as if it were live, so a screen share or a shell copy read a renderer whose
  GPU was not; the default is now the card that actually answers, and
  `devices[0]` only when none of them do. `devices[0]` was the right answer
  all along on the only path that existed — a single GPU — so nothing changes
  there, and it is the one the multi-GPU audit named as the assumption left
  behind.
- Taskbars drawn per monitor are told which monitor each window is on. The
  wlr foreign-toplevel protocol carries an `output_enter`/`output_leave` pair
  for exactly this, and announce time was the only place it was ever sent — a
  window announced onto an arrangement that already existed named its screen,
  and then never again: moving a window to the other monitor, plugging one in,
  or switching workspaces left every taskbar in the session convinced the
  window was still where it started. The lists are now kept true wherever the
  space changes under them, and the update diffs against what was last said,
  so the shell laying every window out on every frame of an animation sends
  nothing at all.
- A `shell.overlay` carrying more than 4096 rectangles is refused at parse.
  The compositor already refused to *store* more than that; refusing there
  meant the message had still been parsed whole and the sender told nothing
  until after it had been built. The bound now sits at the same boundary as
  the workspace-list one, so a hostile list is a parse error against
  `shell.overlay` rather than a silence.
- A tearing refusal is forgotten the moment the thing it was measured under
  changes. Adaptive sync toggled off, or a mode set, were exactly the
  conditions a display had refused tearing in — the user's own answer to a
  display that tears badly — and the latch used to outlive both until the
  render pass happened to notice. The clear is now eager, and takes the
  failure count with it: three refusals under one mode say nothing about the
  next.
- A notification closing no longer shows the desktop background where it was.
  The compositor draws the notification strip over a window by redrawing that
  piece of the page cropped to the rectangle the page reported, and what is
  behind a notification inside that rectangle is the wallpaper rather than the
  window — so the exit's fade was a rectangle of background fading *in* over
  whatever the notification had been covering, and the shrink that went with
  it left the same background around the edges, because a transform moves what
  is painted and not the layout box the rectangle is measured from. Both
  animations are now the box itself collapsing and growing, so the shrinking
  rectangle and the shrinking picture are the same shrinking thing.
- Dark mode is announced in both settings namespaces rather than one. The
  toggle emitted `SettingChanged` for `org.freedesktop.appearance` only, so
  everything reading that namespace followed and everything reading
  `org.gnome.desktop.interface` — GTK3, which goes by the theme *name* rather
  than the scheme — kept whatever it had read at startup. Half a desktop
  switching looks exactly like a portal that does not work. The values are now
  taken from the same functions `ReadAll` answers from, so what is announced
  is what a client that re-reads on the signal is handed; announcing one value
  and answering with another is worse than announcing nothing.

### Added
- Rich window rules can match the active opening workspace (1 through 9).
  Rules and `window.pseudotile.toggle` can pseudotile a client at capped,
  centred preferred or natural dimensions while its tree slot stays full;
  dimensions survive sessions and layout changes. Rules can also safely
  swallow descendants: native Wayland process ancestry is verified from kernel
  credentials and procfs start times, only proven ancestor view IDs cross IPC,
  child rules can opt out, and every move/float/special/fullscreen/close path
  dissolves or restores the exact leaf without timing or focus guesses.
- Window rules now support `contains`, `equals`, and regular-expression
  matching across `app_id`, title, and `xdg-toplevel-tag`, plus scratchpad and
  output-pinned floating windows. `scratchpad.toggle`, `scratchpad.move`, and
  `window.pin.toggle` expose the policy to bindings.
- Per-device libinput settings can match the logged `vendor:product:name`, with
  wildcard defaults and live reload. Discrete swipe and pinch gestures can run
  any existing binding action while unmatched gestures still reach clients.
- Layouts can claim typed live touchpad sequences without splitting client
  gestures. The scrolling strip follows three-finger swipes one for one, and
  the canvas zooms continuously under a two-finger pinch.
- Explicit local `layout_extensions` register through a stable shell API and
  load before mapped-window replay. The shipped monocle example demonstrates
  the contract; failed or invalid extensions fall back to tiling.
- Display settings can derive a conservative recommended scale from valid EDID
  dimensions and arrange all connected outputs horizontally or vertically.
- Physical input hotplug events now reach tablet, touchscreen, and device
  configuration lifecycle handling instead of being discarded by the udev
  callback.
- Dependency policy is checked by `cargo-deny` in CI and the commit hook:
  advisories, accepted licenses, registries and the two deliberate Git sources.
  Workflow actions are pinned to full commits, with Dependabot responsible for
  updating those pins.
- A power menu. Until now, leaving meant `Mod4+Shift+e` and a TTY, and a desk
  with no keyboard — a touch screen, a kiosk — had neither. The battery
  widget's picker, which already lists the power profiles, ends with the four
  rows that are on whether or not a daemon offered a profile: suspend, power
  off, reboot and quit. The first three go to logind through the UPower
  worker — `Suspend` is the call the lid policy makes on a hinge close, and
  `Reboot` and `PowerOff` its siblings — and they are answered whether or not
  a battery widget is on the bar, because a lid set to off and no daemon is
  still a machine that can be told to lie down, to go away, or to come back.
  Quit is not a fourth verb handed to logind: this compositor is the session,
  so it goes out as its own `quit`, and two ways to leave does not mean two
  different things. Opened by the battery widget or the `power` shell
  command. One new message, `power.action`.
- A launcher of its own. `Mod4+d` used to be `exec wmenu-run` — a
  layer-shell client with its own theme, its own configuration file and no
  idea what the layout is: it could not open on the monitor that asked for it,
  or know which workspace what it launches would land on. The shell now draws
  the picker, on the same terms as the clipboard and the two radios, and the
  compositor feeds it: the `.desktop` scan is the compositor's, because the
  page cannot read `XDG_DATA_DIRS` any more than it can read `/proc`, and the
  filter is answered by a re-scan rather than applied to a cached list, so a
  package that installs a new entry shows the moment the field is next typed
  in. What a row starts is the entry's `Exec`, field codes dropped the way the
  Desktop Entry specification says a launcher with no files and no URLs must
  drop them, and `Terminal=true` entries run in the configured terminal. The
  process is handed an xdg-activation token minted for it, so the window that
  appears opens focused rather than behind whatever the user moved on to —
  the launcher knows where the window is going, because it is the thing that
  asked for it, and the token is how it says so. Icons are looked up in the
  installed themes the same walk the tray uses and sent as `data:` URLs, with
  a letter where there is none or the file is too large to send. Two new
  messages, `launcher.query` and `launcher.launch`, and a `launcher.list` in
  answer; `menu` in the config file names an external menu — `wmenu-run`,
  `fuzzel`, whatever — and `Mod4+d` runs it when one is named.
- A notification centre. A notification was a popup and then it was nothing:
  one that arrived over a fullscreen window, or while the screens were
  blanked, was never seen and could not be gone back to — which is what every
  desktop's notification centre is for, and what a second daemon is usually
  installed to keep, while the only copy that ever existed was already in this
  process on its way to the shell. The compositor now keeps the last 50
  (`notifications.history`; `0` keeps none) and the shell draws them at
  `Mod4+Shift+m`, with the application's own action buttons still on each row.
  Popups that expired or were dismissed stay in the list; ones that were acted
  on, or withdrawn by the application that sent them, leave it. The record is
  the compositor's rather than the page's because the shell restarts when it
  crashes and reloads when its stylesheet changes, and a history kept there
  would be lost by both. Two new messages, `notification.list` and
  `notification.forget`, and `notification.add` now carries the time it
  arrived.
- Global shortcuts: `org.freedesktop.impl.portal.GlobalShortcuts`, which is
  how a chat program gets push-to-talk and a recorder gets a start key that
  works while somebody is typing in another window. X11 gave those out as
  server-side key grabs and Wayland does not, deliberately — a client that can
  grab one chord can grab every chord — so what replaces the grab is a
  question, and the compositor is the only thing in the session that can
  answer it: the chord has to be resolved before the focused client is offered
  the key. The dialogue is the one the screen-share and remote-control
  requests already use, with a third sentence at the top and the chords listed
  as the config file spells them, because the person answering is comparing
  them against the keyboard in front of them. The desk's own keymap wins: a
  shortcut is matched only after the built-in chords and everything in `binds`
  have declined the key, so an application asking for `Mod4+Return` gets a
  grant that never fires rather than a terminal that stops opening. A trigger
  this keymap cannot read is refused before anybody is asked, since agreeing
  to a chord that can never fire is agreeing to nothing while telling the
  application it has something. A grant is remembered — by application and by
  chord, in `~/.local/state/viewport/shortcuts.json` — which is the opposite
  of what this compositor does with a remote-desktop grant and for a reason
  worth stating: that one is a process that could type anything on the
  strength of a file, this one is a single chord reaching a single application
  while it runs, and asking again at every login is how somebody learns to
  agree to dialogues without reading them. Both halves of a press are
  announced, because a push-to-talk key holds a microphone open and nothing
  else would ever say it came back up.
- Modifier state sent back to a libei client, over `ei_keyboard.modifiers`.
  A remote client composes a capital the way a keyboard does — press Shift,
  press the letter, release both — against its own idea of the seat's state,
  and that state has two sources the client cannot see: somebody at the
  machine pressing Shift, and a key the client itself sent latching Caps Lock.
  Nothing told it about either, so a session drifted and typed capitals nobody
  asked for until something unrelated resettled it. Sent on a change rather
  than per event, since typing at the desk moves the modifier state twice per
  shifted character and none of that concerns a remote client that has not
  drifted; a client is caught up outright the moment it binds a keyboard,
  because until then `ei_keyboard.modifiers` has no device to go to and a
  session that started under a locked Caps Lock would otherwise hear about it
  only when somebody pressed Caps Lock again. The four numbers go in libei's
  order, which is not `wl_keyboard`'s — depressed, locked, latched, group,
  with the middle pair swapped — and there is a test for that alone, because
  getting it wrong is silent and reads as a held Shift that never comes up.
- The two D-Bus interfaces that keep a screen awake: `org.freedesktop.
  ScreenSaver`, which is what Firefox and mpv reach for, and
  `org.freedesktop.impl.portal.Inhibit`, which is where a sandboxed
  application's request arrives from the portal frontend. Wayland's
  `idle-inhibit-v1` was already honoured and is not the interface anything
  actually uses — it postdates the bus one, and every toolkit already had code
  for that — so a film on this desktop was watched with the screen blanking
  under it, and the fix a user finds is to turn the idle policy off for
  everything. Both end in one registry that the idle timer reads where it
  already reads the Wayland inhibitors, so a hold of either kind holds off the
  same two deadlines. The screensaver interface is served at
  `/org/freedesktop/ScreenSaver` and at `/ScreenSaver`, because software asks
  at both. A hold is released when the connection that took it goes, not only
  when the program remembers to give it back: a player killed mid-film never
  calls `UnInhibit`, and waiting for one would keep the screens lit for the
  rest of the session with nothing on screen to say why. A cookie may only be
  released by the connection that took it, since the session bus is reachable
  by every process in the session and one program guessing another's cookie
  would turn the screen off in the middle of somebody's film. The portal
  interface is version 1 deliberately — version 2 adds the logout dialog and
  the wait for its answer, and there is no logout here to be about — and
  `GetActive` answers false rather than erroring, because a client that gets an
  error there sometimes concludes the whole interface is missing and stops
  inhibiting with it.
- An EI server, so `org.freedesktop.impl.portal.RemoteDesktop` answers
  ConnectToEIS and the interface advertises version 2. The Notify calls it
  sits beside are one D-Bus round trip through the portal frontend per input
  event — a remote pointer moves hundreds of times a second — and libei
  replaces the whole of that with a socket the application speaks directly.
  The bus thread makes a `socketpair`, answers the call with one half and
  sends the other to the compositor, because an EI context is read by a
  calloop source and the D-Bus reply is synchronous; neither thread can do
  the other's job. Events off the socket go through `process_input_event`,
  the same path libinput's take, because smithay's `backend_libei` presents
  an EI client as an `InputBackend` — so a remote chord is filtered by the
  table a typed one is filtered by and counts as the same activity against
  the idle timer. Only the granted devices are created, so a session allowed
  a mouse and not a keyboard has nothing to type with rather than something
  to be refused per event; the client is sent the keymap the seat is actually
  using, and an absolute pointer or touchscreen is told where the monitors
  are in the layout's own coordinates, refreshed when they move. Closing the
  session closes the socket — as does the portal frontend disappearing, which
  is the case nothing else would catch — and whatever the client was holding
  down when it went is released, because a process killed mid-drag would
  otherwise leave a button or a modifier latched in the one real seat.
- An on-screen keyboard, HTML and CSS drawn by the shell rather than a second
  Wayland client — `input-method` and `virtual-keyboard` were already wired
  up and touch was already complete, so the last piece was a keyboard to type
  on. It comes up on its own when the focused client enables a
  `zwp_text_input_v3` (`osk.wanted`), or by hand with `Mod4+Shift+k`, and it
  types by pressing keys rather than by committing text: `osk.key` is handed
  straight to `inject_keysym`, the same call remote-desktop keyboard
  injection already used, because `zwp_input_method_v2`'s `commit_string`
  only reaches a client that has bound text-input and enabled it — every
  toolkit does for a real field, a terminal emulator typically does not — and
  a keyboard that only worked one of those ways would go silent on exactly
  the desks that need it most. Letters and symbols are always sent in their
  base, unshifted form, with the shell wrapping a tap in a real `Shift_L`
  press of its own whenever the key it drew needs one, because this
  compositor can press a key but not a glyph; Caps Lock is the same trick
  played once, toggling the seat's real lock modifier so every letter after
  it needs no wrapping at all. Nothing here repeats a character on a timer —
  a key held down is `pressed: true` once and `false` on release, exactly
  like a hardware one, and the seat's own keyboard repeat does the rest.
- An `"osk"` config key for the on-screen keyboard above: `"auto"` (the
  default), `"manual"` or `"off"`. A boolean was not enough, because "stop it
  popping up while I have a real keyboard" and "I never want to see it" are
  different requests — the first still wants `Mod4+Shift+k` to reach it, and
  only the second wants the chord dead too, which `"off"` makes it, on
  purpose. `"auto"` also changed its own default behaviour: it now raises the
  keyboard only once the seat has actually seen a touch device, rather than
  for any client that enables a text-input regardless of hardware, so a desk
  with just a keyboard and a mouse no longer gets a keyboard fighting its own
  keyboard for a login prompt. Applies immediately on a config reload,
  including hiding a keyboard that was pinned open by hand before `"off"` was
  set.
- Wi-Fi and Bluetooth pickers. The bar has always reported link throughput,
  which says a network is being used and nothing about which one or how to
  get on it. NetworkManager and BlueZ both live on the system bus, which the
  page cannot reach, so the compositor talks to them and the shell draws the
  lists — the same split the tray and the power picker already run on, and a
  client of whatever already manages the machine rather than a second thing
  with an opinion about networking. `Mod4+Shift+n` opens the Wi-Fi picker (so
  does clicking the bar's network module) and `Mod4+Shift+t` the Bluetooth
  one. Joining a network that is saved or open is one click; one that is
  neither gets a real passphrase field, which asks the compositor for the
  keyboard with `shell.focus` and hands it back afterwards. A network joined
  here is an ordinary NetworkManager connection that `nmcli` and every other
  applet can see, and the passphrase goes into NetworkManager's secret store
  rather than anywhere in this compositor. Pairing registers a
  `NoInputNoOutput` agent — the piece `bluetoothctl` makes you type `agent on`
  for — and deliberately not as the session's *default* agent, because that
  would auto-accept incoming pairing requests as well. Neither radio is
  touched until a picker opens and both stop when it closes: a scan is the
  radio transmitting, and one nobody is looking at is a battery cost with
  nothing on screen to account for it. New messages: `network.update`,
  `bluetooth.update`, `network.scan`, `network.connect`, `network.disconnect`,
  `network.radio`, `bluetooth.scan`, `bluetooth.power`, `bluetooth.device`.
- The RemoteDesktop portal. `org.freedesktop.impl.portal.RemoteDesktop`, so an
  application can drive this machine and not only watch it — remote support, a
  call where the other end takes the mouse. It is the ScreenCast interface with
  input added and it is served from the same object, the same bus name and the
  same session table: the frontend uses one session handle across both, so a
  configuration that answers one of them from another backend cannot work, and
  `data/portal-config` now names this compositor for both. CreateSession,
  SelectDevices and Start, then one call per input event, each checked against
  the devices the person at the machine allowed and handed to the seat through
  the `inject_*` helpers in `crates/viewport/src/input.rs` — which grew three:
  `inject_pointer_relative` for a mouse that moved rather than one put
  somewhere (a client with the pointer locked reads nothing else),
  `inject_axis` for scrolling, and `inject_keysym` for a caller that has a
  character rather than a key. Consent goes through the screen-share chooser
  with the device set named in it, because being watched and being typed into
  are different questions. A grant is never remembered — `restore_data` is the
  right trade for a picture and the wrong one for a keyboard — and a session is
  refused outright when no desktop page is drawing, rather than falling back to
  granting it the way a screen share falls back to sharing the focused window.
  ConnectToEIS and the version the interface advertises are the entry above
  this one, which is the other half of the same portal.
- A battery widget, lid policy and power-profile picker. UPower's
  DisplayDevice is the charge the bar should show, `LidIsClosed` is the
  hinge, and the power-profiles daemon is `power-saver` / `balanced` /
  `performance`. The compositor reads them — the page has no bus — and only
  talks to UPower when a `battery` widget is on the bar or a lid policy is
  in force. `"lid"` is `lock`, `blank`, `suspend` (via logind) or `ignore`;
  absent is lock when `idle.lock_command` is set, otherwise blank. Clicking
  the widget opens a picker of the profiles the daemon listed.
- `docs/layout-extension.md`, the contract a sixth layout implements: what
  it must plan, render and clear, what it may not transform, how session
  restore differs, and the three name lists that have to stay in agreement.
  There is no plugin loader; adding a model is still a file and those lists.
- `inject_pointer`, `inject_button` and `inject_touch_*` next to `inject_key`,
  so a scripted pointer, a scripted finger and a real one share a path. The
  RemoteDesktop portal calls these; the on-screen keyboard does too.

- A clipboard history, kept by the compositor and drawn by the shell. A
  Wayland selection is not a buffer anywhere — it is an offer from the client
  that owns it, and it dies with that client, which is why closing the
  terminal you copied from empties the clipboard and why every desktop grows a
  manager for this. The compositor is already the program every selection
  passes through, so keeping the last few is reading what is being offered
  rather than standing up a daemon to hold a `wlr-data-control` connection
  open. `Mod4+Shift+v` opens a picker; choosing an entry puts it back on the
  clipboard with the compositor as the owner, so it can be pasted long after
  the application that copied it has exited. Text only and the clipboard only:
  the primary selection would mean an entry for every word dragged over with a
  mouse. `clipboard_history` says how many to keep and `0` turns it off
  entirely, on reload as well as at startup.
- Pasting into a Wayland window from an X11 one works. The compositor
  advertised XWayland's selection to every Wayland client and then answered
  nothing when one asked for it, because `SelectionHandler::send_selection`
  was never implemented — copying in an X application and pasting in a Wayland
  one did nothing at all, with nothing in the log. The server-side selection
  now records who owns it, so a request is either forwarded to the XWM or
  answered from the clipboard history.
- A media widget for the bar: what is playing, and the buttons to drive it.
  Every player on a Linux desktop publishes MPRIS — a bus name beginning
  `org.mpris.MediaPlayer2.`, an object, and metadata behind it — which is why
  `playerctl` works everywhere and why `mpris` in `bar_widgets` needs nothing
  installed. The compositor reads it rather than the shell, because the page
  has no bus and a widget shelling out to `playerctl` twice a second would be
  two processes a second on an idle desktop. It is the one widget that is not
  a line of text: a cover, previous, play/pause, next and the track — and only
  the buttons the player answers for, since `CanPause` is false on a live
  stream that can only be stopped and a button that does nothing is worse than
  no button. Where several players are running the one that is playing wins,
  which is the rule `playerctl` uses. With no media widget on the bar the
  compositor opens no connection for it and follows no player at all, the same
  rule that already keeps `wpctl` from being spawned for a bar with no volume
  widget.
- Tray menus are drawn by the shell. An item points at a
  `com.canonical.dbusmenu` object — Canonical's specification, which the tray
  one says nothing about, and which is what GTK and Qt both publish a menu
  through — or it implements `ContextMenu` and draws its own window. Both are
  in use, so the shell asks the same question for every item and the
  compositor decides which it was: a menu object is read here and sent over,
  and everything else is asked to draw its own. Reading one is `AboutToShow`
  and then `GetLayout` at depth −1, because a menu is usually built when it is
  asked for and because a round trip per submenu would be a menu that opens in
  stages. Rows an application marked invisible are dropped rather than sent to
  be hidden, labels lose the mnemonic marker the toolkit would have drawn, and
  a row's icon is resolved the same way an item's is. Submenus open in place
  rather than flying out: everything the shell draws over a window is one
  rectangle it has to name, and a panel outside that rectangle would be drawn
  behind the window it is meant to be over. Choosing a row and dismissing the
  menu are both reported to the application — several rebuild their menu on
  close, and one that is never told keeps serving a stale one.
- A system tray. The compositor claims `org.kde.StatusNotifierWatcher` and a
  host name beside it, follows every application that registers an item, and
  forwards the tray to the shell, which draws the icons on the bar — the same
  arrangement notifications have had, and for the same reason: the shell is
  the desktop, and a tray drawn by a separate bar would be a second program
  with a second configuration language floating over a compositor that already
  knows where everything is. There is no Wayland protocol for this and there is
  not going to be one, so Discord, Steam, Nextcloud and everything else that
  lives in a tray had nowhere to live on this desktop at all. Both
  registration forms are accepted, because both are in use — Qt sends a bus
  name and Ayatana's library sends an object path, and handling one of them is
  a tray that works for half the desktop. Icons reach the shell as `data:`
  URLs: an icon name means nothing to a browser and a `file://` path is refused
  in a shell loaded over `http://`, so a name is resolved against the icon
  themes and a pixmap is encoded as a PNG here — uncompressed, because a
  deflate implementation is a lot of machinery to save two kilobytes on a
  message sent when an application starts. Left click activates, right asks
  for the menu, middle is the secondary action and the wheel scrolls. Items
  Items that publish a `com.canonical.dbusmenu` object have their menu read
  and sent to the shell to draw; items implementing `ContextMenu` draw their
  own window. `"tray": false` turns the whole thing off, on reload as well as at
  startup, and `icon_theme` says which theme names are resolved against.
- `docs/roadmap.md`, which is what is missing and why each part of it belongs
  in this program rather than in a daemon beside it.
- Live configuration reload (`--watch-config`, or automatically when `--watch-shell`
  watches local shell assets). Editing `~/.config/viewport/config.json` patches
  live state (gaps, borders, bindings, wallpaper, rules) and notifies the shell
  without losing the session.
- The `org.freedesktop.impl.portal.Screenshot` portal implementation, letting
  desktop screenshot requests capture whole outputs, windows, or interactive
  regions directly via the compositor.
- A shell that has given up is believed. `viewport-shell-gtk` counts its tries
  — three web-process crashes ask to be started degraded, five slow reloads
  are spent there — and when those have died too it exits with status 88
  rather than reload for ever. The compositor used to answer every exit with
  another turn of the restart treadmill, so 88 bought exactly what the cap
  exists to end: the same page rebuilt on the same GPU, at whatever pace. The
  code means what the shell meant by it now. Exit 88 is logged loudly and that
  slot stays down; the rest of the session goes on around it, and the page
  comes back only through something human — a monitor arriving while another
  page is still running starts every planned page afresh — or a session
  restart. Kept apart from exit 87, which asks for one specific second chance
  and gets it. See `docs/shell-backends.md`.
- A lock screen the shell draws, and PAM behind it. Locking used to mean one
  thing — run `idle.lock_command`, which is `swaylock` unless the config says
  otherwise — and the compositor's whole part in it was being a correct
  `ext-session-lock` server for whatever that program turned out to be. Every
  other modal surface on this desk is drawn by the page: the launcher, the
  power menu, the notification centre, the on-screen keyboard. The power menu
  was moved here on the argument that a desk with no keyboard — a touch
  screen, a kiosk — could not otherwise leave; that same desk could not get
  back *in*, because a locker in another process cannot reach
  `data/shell/osk.js` and swaylock has no keyboard of its own. So the surface
  with the strongest case for being drawn here was the one surface that was
  not. Now, with no `idle.lock_command` set, locking draws a clock on every
  monitor, a password box on the one being looked at, and a button that raises
  the on-screen keyboard. The password goes to PAM on a thread of its own,
  because `pam_authenticate` reads a file, hashes with a deliberately slow KDF
  and sleeps up to two seconds inside `pam_fail_delay` on a wrong one — and
  pam_sss or pam_krb5 talk to the network — every second of which on the event
  loop is the whole desk frozen while somebody types at the lock screen.
  libpam is opened with `dlopen` rather than linked, so a build on a machine
  without PAM headers still runs and a machine without libpam at all gets a
  lock screen that refuses every password rather than one that accepts any.
  `idle.lock_command` is unchanged and is still the escape hatch: somebody who
  configured swaylock keeps getting swaylock, and setting the key back is the
  way out of the built-in screen. The `lock` binding, `idle.lock_after`, the
  lid action and the power menu's new Lock row all go through the one
  `lock_session`, as that function was always documented to guarantee.
- A lock screen that fails closed, which is the part that had to be got right
  before any of the above was worth having. The page drawing the lock screen
  is the same page that draws the desktop, out of the same buffer, so "draw
  the shell" and "show the user's email client" are one instruction apart —
  and a lock screen that fails open is worse than no lock screen. The
  compositor therefore draws no part of the shell's buffer on a locked screen
  until the page has said, naming *this* lock, that it painted a lock screen,
  *and* a frame has landed after it said so. The message alone is not enough,
  because a page can send one from a handler and then never paint again; a
  live process is not the test either, because a page that is running and
  stuck is exactly the case. The page sends it from a double
  `requestAnimationFrame`, which runs after the frame the lock screen was
  rendered into was submitted, so every buffer arriving after the message has
  the lock screen in it. Both facts are dropped on anything that could
  invalidate them — a new lock, the shell process dying, its toplevel going
  away, a reload — and the session stays locked through every one of them. A
  shell that crashes, hangs or is reloaded while it holds the lock is a black
  screen, which is an unhelpful failure; the desktop reappearing would be a
  way past the lock, and that is the one this refuses to have. An output the
  page's rectangle does not cover is black for the same reason.
  `tests/lock-builtin.test.sh` locks a session that has no shell able to draw
  and captures the screen: black, still black after a message claiming the
  lock screen was drawn, and still black after a password on the control
  socket — and the second half of it checks that `idle.lock_command` still
  runs the program it names.
- A settings panel, on `Mod4+Shift+comma`. `docs/configuration.md` has opened
  by justifying two tiers of configuration with "a settings UI cannot run on a
  display that is not working" since the file was written, and named a settings
  panel twice more as the thing the runtime setters were for — while the
  runtime tier stayed three keys deep against a config file with dozens, so the
  argument for the design and the extent of the design drifted apart. The panel
  now exists and the setters it needed were written as it needed them: dark
  mode, the wallpaper and its fitting, the gaps, the window border, and each
  monitor's mode, scale and rotation. Every control sends the runtime setter
  for what it changes, so the desktop is already that shape while you are
  looking at it, and the panel draws nothing it has not been told — a value it
  has just sent is not shown until the compositor has echoed it back, so a
  refusal cannot be mistaken for a change.
- `config.dark_mode` sets the colour scheme applications are told to draw
  themselves in, and the `config` event now carries `dark_mode` so the shell
  can read it back. `appearance toggle` on a chord was the only way in, which
  left a panel able to move the setting and unable to show where it was — and a
  switch drawn from a guess shows the wrong state until it is pressed twice.
  Absent still toggles, which is what a key wants; a named state is what a
  switch wants.
- `config.save` writes the runtime settings into `settings.json` beside the
  config file, and that file is applied over the config file at every start and
  every reload. A settings panel whose every change is lost at the next restart
  is not a settings panel — but the config file is hand-written JSONC and no
  round trip through a JSON parser keeps its comments or its formatting, so
  nothing writes back into it. Saving is one explicit request rather than
  something each setter does, because the same setters are what a wallpaper
  cycler uses and a cycler that wrote the disk would rewrite the file
  twenty-four times a day. Delete `settings.json`, or a line out of it, to put
  the config file back in charge; the command line still beats both. Answered
  with `config.saved` naming the file, and `outputs.enabled` is now a config
  key so that a screen deliberately left off can be written down at all.
- A screen magnifier. `Mod4+Alt+equal` blows up the part of the screen under
  the pointer, `Mod4+Alt+minus` comes back down and `Mod4+Alt+0` goes straight
  to 1:1; the region follows the pointer and is held to the monitor it is on,
  so moving toward an edge slides it along rather than showing a strip of
  whatever is laid out beside that screen. This is not `canvas.zoom`, which is
  a layout the shell draws at a scale and whose own comment records that input
  only lands where it is aimed at 1.0 — the opposite of what magnifying a
  screen is for. Here the pointer is not magnified and the picture is: the
  cursor stays at the real place it was and is drawn through the same transform
  as everything else, so clicks, drags, resize edges and focus-follows-mouse
  all land on the thing under the drawn cursor without any of them being told
  the magnifier exists. The one exception is input that names a place on the
  glass rather than a movement — a touchscreen, a tablet in absolute mode —
  which is mapped back through the magnification before anything sees it.
  `magnify.step` and `magnify.max` configure it; both are clamped rather than
  refused, because a maximum below 1.0 is a magnifier that cannot magnify and
  the useful response to a configuration mistake is a working compositor.

- Every surface the shell can put on screen can now be finished with a
  keyboard. The launcher and the network picker had `keydown` handlers because
  each has a text field; the tray menu, the clipboard history, the notification
  centre and the power menu had none, so each was opened by a chord and then
  handed to the mouse — the same gap as a power menu a touch screen could not
  open, which is the gap that got it built. Arrows choose, Enter acts, Delete
  forgets a row where a list has a notion of forgetting one, Escape dismisses,
  and a ring that no picker's own styling can paint over says where the
  keyboard is. The half that was not obvious is that a `keydown` handler on
  those surfaces would have received nothing: the shell is a Wayland client,
  the window under it has the keyboard, and only the two surfaces with text
  fields ever asked for it. Every surface now asks on the way up and hands it
  back on the way down.

- Roles and names on the shell's markup, so that the accessibility tree the
  engine builds out of the desktop is worth reading: `dialog`, `listbox` and
  `menu` on the surfaces, `aria-selected` following the keyboard, `aria-live`
  on the clock and the notification strip, and an explicit label wherever a row
  is drawn out of private-use glyphs — a Wi-Fi row's strength is four bars in
  an icon font, and read aloud that is a nonsense syllable in front of the
  useful part.
- A calendar under the clock, and a clock that is not one American's. The bar's
  clock passed the literal `'en-US'` to `toLocaleDateString` and assembled the
  time by hand out of `getHours()`, so every desk in the world read an American
  date and a twenty-four-hour clock whether or not that is how it writes one,
  and there was no key to ask for either. A `clock` block now carries three
  things to the page: `locale`, a BCP 47 tag; `hour12`, which absent leaves to
  the locale; and `format`, a strftime-style template for the whole module —
  a string rather than a further pile of booleans, because what people change
  is the *arrangement*, and every flag that could be added would be a worse
  spelling of one line of `date(1)`. Absent is not `en-US` and is not any other
  tag written into the shell: it is the locale the engine is running under,
  which is what `LANG` already said and the one answer the compositor cannot
  give on the page's behalf. One session-visible consequence of that: a desk
  running in `en_US` now gets a twelve-hour clock where it used to get a
  twenty-four-hour one, because that is what the locale writes;
  `"clock": { "hour12": false }` asks for the old one back without giving up
  the names. Clicking the clock now opens a month grid under
  it — on the monitor whose clock was clicked, anchored like the tray menu
  rather than centred like the pickers, dismissed by the same document click
  that dismisses them, and taken down with the bar it hangs off when `bar:
  auto` hides it. The grid inherits the same locale for its month name, its
  weekday headings and the day its week starts on, which is not a property of
  the language: `en-US` starts its week on Sunday and `en-GB` on Monday, so
  nothing short of asking about the region can be right. It draws six rows
  whatever the month needs, because a panel that changed height as somebody
  paged through the year would move the rectangle the compositor is drawing it
  in. None of it needed a compositor change beyond carrying the three config
  fields: a month is arithmetic a page can do. Every call into `Intl` is
  guarded and falls back to English names, because the shell is drawn by
  whichever engine the backend names and a clock that went blank looking up a
  month name would be worse than one in the wrong language.
- `xwayland.scale` in the config file: `"off"` (the default, and what every
  release before this one did), `"auto"`, or a whole number. X11 clients have
  always drawn a buffer of logical pixels that the compositor then magnifies
  onto a HiDPI panel — the right size and blurry — because per-output `scale`
  is honoured for Wayland clients and nothing at all reached Xwayland. The key
  scales the Xwayland connection, so the X screen has that many times the
  pixels and everything coming back is divided by the same number, and
  publishes the XSETTINGS that tell the toolkits to spend them:
  `Gdk/WindowScalingFactor`, `Gdk/UnscaledDPI` and `Xft/DPI`. Both halves or
  neither — half of it is every X11 window at twice or a quarter of the size
  it asked for.

  It reaches GTK 3, GTK 4, Qt 6 and Chromium. It does not reach Qt 5 without
  `QT_AUTO_SCREEN_SCALE_FACTOR`, and it cannot reach xterm, SDL, GLFW or
  Java/AWT at all: those come out sharp and half the size, which is why the
  default is off rather than `"auto"`. `docs/protocols.md` records that trade,
  the mixed-DPI case that has no right answer, and why `GDK_SCALE` in the
  child environment was refused — it reaches only programs the compositor
  spawned, and nothing at spawn time knows whether the program will turn out
  to be an X11 client or a Wayland one.
- `gpu` chooses which graphics card renders and which one clients are told
  about — `--gpu`, `$VIEWPORT_GPU` or the config file, flag over variable over
  file, matched as a substring of a device path so `card1`, `renderD129` and a
  whole `/dev/dri/by-path/...` all work. Only the environment variable existed
  before, which is a poor place to keep a standing preference. Every card is
  opened either way; this names the primary, and on a hybrid laptop that is the
  choice between battery and frames, which is not something the hardware
  answers.
- `cross_gpu` says what clients are told they may allocate when there is more
  than one card. `native`, the default, advertises everything the primary's
  renderer can import, which keeps the tiled and compressed modifiers a window
  that never leaves its card should have. `portable` advertises only what every
  card can import, for the desk where windows are dragged between two cards'
  monitors all day and for the client that ignores the per-surface feedback that
  would have told it to reallocate — at the cost, paid by every client, of the
  modifiers only one card understands. Nothing at all on a machine with one
  card.

### Changed
- Modifier state is computed only when a page can read it. `shell_modifiers`
  ran on every key, button and axis event whatever the build, and in one
  without the web engine the answer went nowhere; a build without `wpe` now
  skips the work outright rather than computing what nothing consumes.
- `Event::Config` travels boxed. It is far the largest thing the event enum
  carries — a keymap, the window rules, a theme, the whole right side of the
  bar, and now the clock — and it is sent twice a session, while an enum is as
  big as its widest variant: inline, every `view.geometry` in a resize gesture
  was carrying that much dead space around the event loop.

### Fixed
- The Wi-Fi, Bluetooth, power-profile and clipboard pickers no longer open
  between the two monitors on a two-monitor desk. The shell is one page
  spanning the whole output layout — two 2560x1440 monitors are one 5120x1440
  canvas to it — and all four were centred with `top: 50%; left: 50%`, which
  is the middle of that canvas rather than the middle of either monitor; on
  the usual two-monitor desk that middle is the seam between them. Each is now
  docked over the active output's own rect, the same way the on-screen
  keyboard and the screen-share chooser already were, with the visible dialog
  centred inside that per-output box instead of inside the page. Their
  `max-width`/`max-height` moved from `vw`/`vh` to percentages for the same
  reason: a canvas-wide viewport unit let a picker grow wider than the very
  monitor it was centred over.
- Starting an application with a large tray icon no longer takes the desktop
  down with it. Electron's tray publishes one 512x512 pixmap and no smaller
  copy, so picking the pixmap nearest the bar's 22 pixels picked a megabyte of
  ARGB; this file's PNG writer does not compress, so a megabyte is what came
  out, and the 1.4MB data URL was a single control message larger than a
  client's whole backlog allowance. The compositor dropped the shell's
  connection the moment such an application started — after which no window
  was ever placed, the bridge broke, and the shell died and restarted, which
  is what opening a music player looked like from the outside. Pixmaps are now
  scaled down to four times the size asked for before they are encoded, with a
  box filter over premultiplied alpha so a shrunken logo keeps its strokes and
  grows no dark halo.
- A control client is no longer dropped for being sent a lot at once. The
  backlog test asked how much a client was owed and not whether it was reading
  any of it, so one oversized event killed a connection that had done nothing
  wrong — and the connection was usually the shell, because the shell is what
  everything is sent. A client over the limit now has five seconds to take
  some of it, any successful write clears the clock, and only a genuinely
  stuck reader is reaped. An absolute ceiling still bounds what that patience
  can cost the compositor's heap.
- The three or four pixels of wallpaper at the corners of a floating window,
  for real this time. Two more places were copying the page's background over
  the window underneath. The corner wedge is a copy of the shell's buffer, and
  with a radius much past the border's width the hole's square corner pokes
  *outside* the page's rounded frame — where the buffer is not border but
  whatever the page drew behind the frame, which is the wallpaper. The wedge
  is now held to the frame's own outer arc. And the border sides drawn above
  the windows underneath used the same outward-rounded staircase as a window's
  corners, which put their edge a pixel past the page's antialiased arc — the
  right direction for a client, which covers those pixels, and exactly the
  wrong one for a piece of the shell's buffer. Shell pieces round inward now;
  the two directions are separate constructors, and tests hold each staircase
  to its own side of the curve. Verified on a nested session with a window
  lifted over another: the pre-fix build paints page background between the
  ring and the window below at every corner, the fixed build paints none —
  headless runs never composite the shell buffer at all, which is how the
  earlier "verifications" of this bug passed without testing it.
- A setting changed over the control socket reaches the windows at once. The
  shell applies a `config` message by writing custom properties and reading
  them back on the next geometry pass — and nothing runs a geometry pass on
  its own, so on a desktop nobody was touching the new value sat in the page
  until something else moved. `config.border --radius 20` did nothing until a
  window opened, and turning `border.smart` off did not bring the corners
  back; opening a second window is what "fixed" both, because opening one lays
  the desktop out again. A config message now does that itself.
- A rounded window is no longer scanned out square. `RoundedRenderElement`
  offered the wrapped element's buffer for direct scanout, and a hardware
  plane draws a rectangle — a buffer, a source rectangle and a destination
  rectangle, with nowhere to say "with the corners taken off" — so on DRM a
  window that was a candidate for a plane went to the display controller whole
  and the band splitting that does the rounding never ran. Headless and nested
  composite everything, which is why nothing here ever saw it. An element that
  actually rounds something now declines the plane; a fullscreen window is
  drawn square anyway and still takes one.
- A lone window keeps its rounded corners. `border.smart` used to default to
  following `gaps.smart` — smart gaps push a lone window against the edge of
  the screen, and a rounded corner there is a notch of wallpaper in the corner
  of the monitor. The argument holds; the default did not. A radius that had
  been asked for went unhonoured on every desktop with one window on it, and
  came back the moment a second window opened, which reads as a broken setting
  rather than as a rule being applied. It is its own setting now and off unless
  asked for: `"border": { "smart": true }` is sway's `smart_borders`.
- The last few pixels of wallpaper in the corner of a window. The rounding
  used to put the boundary between the client and the shell's border curve
  *on* the curve, by rounding to nearest — which leaves the outermost pixel of
  each row one the page antialiased, part border and part hole, and the hole
  in the shell's buffer is the desktop's own background. Over a window a
  floating one is lifted above, that showed as three or four pixels of
  wallpaper at each corner. The boundary is rounded down now, a hair outside
  the curve, so every pixel the compositor takes from the border is inside the
  border and the client covers the rest; the corner is a pixel squarer than
  the page's own arc and nothing shows through it. The two halves are derived
  from one function, because a pixel that belongs to neither falls through to
  the desktop.
- The corners a floating window's border curves into no longer punch four
  wedges of wallpaper through the window underneath. The corners were copied
  back from the shell as whole squares — the curve *and* the piece of the hole
  inside it — on the reasoning that the client covers the inside. A client
  covers what it is drawn on, and a terminal is a few pixels short of its hole
  in each direction because it rounds down to whole cells, so what showed in
  that margin was the desktop's own background, over whatever the window was
  floating above. Only the wedge the curve actually occupies is copied now,
  which is the complement of the rounding the client is cut to and is derived
  from it so the two cannot disagree; where a client falls short of its hole,
  the window underneath shows through, as it does along the straight edges.
- VRAM climbing for as long as a screen share was open — a couple of hundred
  megabytes a minute on a shared 1440p screen, none of it given back until the
  session ended. Two things were doing it, and a share is what made both
  visible: it keeps every client painting, and an idle desktop paints nothing.
  - The Vulkan renderer keeps one image per shared-memory `wl_buffer` it has
    uploaded, so a client that paints every frame is not reallocated and
    re-uploaded every frame. Those entries are keyed by the buffer's object id
    and the renderer offers `forget_shm_buffer` for the compositor to call when
    one dies — which nothing ever did. `buffer_destroyed` was an empty body, so
    every shm buffer any client had ever destroyed left its image behind for
    the life of the session. Destroyed buffers are now queued there and
    forgotten once a turn of the event loop, which is before the renderer is
    moved out to draw with.
  - A capture composited into a buffer it allocated and freed per frame: a
    whole screen off the GPU, thirty times a second, for every share on the
    readback path — and one `vkCreateImage` and one import per frame with it.
    The buffers are now kept between frames by shape, at most four of them, and
    let go of once nothing is being captured.
- The screencast test's stand-in frontend never claimed
  `org.freedesktop.portal.Desktop`, so every call it made was refused as soon
  as the compositor started checking that every caller on the impl interface is
  the frontend. It claims the name now, and retries the first call while the
  compositor's watcher catches up with the signal. What still fails there is a
  token that no longer survives a compositor restart, which is a question about
  the remembered table rather than about the test.
- A share that was resized never went back to being drawn into directly. Only
  the Vulkan renderer can allocate the buffers a consumer imports, and the
  renderer is generic where a resize is answered — so the DRM backend answered
  every renegotiation with no buffers at all, which is the offer of a DMA-BUF
  format withdrawn. One resize of a shared window, and the share spent the rest
  of the session compositing into an offscreen and reading it back. The
  allocation is now asked of whichever renderer is drawing, through
  `Captures::cast_targets`; GLES still answers with nothing, which is what puts
  a nested session on shared memory as before.
- A floating window's rounded corners are drawn over the windows underneath
  it. Everything the shell paints is one buffer under every client, so a
  lifted window's border is copied back on top as four sides — and four sides
  stop at the client's rectangle, while the border's curve crosses into it.
  The piece between the client's own rounded corner and the corner of its hole
  therefore stayed where the shell drew it, under whatever the window was
  floating above: a dialog over a browser had a browser-coloured notch at each
  corner instead of a border. The corners are now copied back as well, behind
  the client rather than in front of it, so the client covers the part of each
  square it fills and the curve is what shows.
- Reloading the config no longer writes to the process environment. The cursor
  loader could only be built from `XCURSOR_THEME` and `XCURSOR_SIZE`, so every
  reload that touched the cursor block wrote the pair into environ with
  `set_var` for the constructor to read straight back — a setenv on a live
  multithreaded process, undefined against every thread that might be mid-
  `getenv`. The theme can be asked for by name now, the environment is read
  once at start-up as before, and nothing writes it again; children started by
  the compositor were already told the pair explicitly rather than by
  inheritance.
- A screen share is no longer answered before it exists. PipeWire names a
  stream on its own clock — usually within a couple of milliseconds of being
  asked — and the portal reply carried that name, so a reply sent before the
  daemon had answered went out with the placeholder node number,
  `u32::MAX`, and an application that connected to node 4294967295 connected
  to nothing. The reply now waits for the real name and leaves the moment it
  arrives; a 500 ms deadline refuses the share if it never comes, tearing the
  half-made stream back out of the compositor rather than leaving a stream
  nobody can reach. A remote-desktop session that drives without watching is
  still answered straight away, since its grant is the whole answer.
- An output change is put back if nobody says they can see it. `docs/ipc.md`
  has promised since it was written that a configuration reverts after twelve
  seconds unless `output.confirm` arrives, and `output.confirm` was a handler
  with an empty body and a comment saying nothing armed a revert — so anything
  that read the documentation and skipped the confirmation kept a mode that had
  blanked the screen, which is the exact failure the sentence was there to rule
  out. A mode, scale, rotation or power change now snapshots the monitors and
  starts the clock, on a timerfd because the desktop it has to fire on is one
  where nothing is happening; the restore goes through the same path
  wlr-output-management applies a configuration, so it revalidates and runs the
  same tail rather than being an undo written twice. Two changes inside the
  window are one change, and go back to the state from before the first. The
  new `output.revert` is that undo asked for early, for the screen that came
  back and can be seen to be wrong. The config file's own `outputs` block is
  exempt, since nobody is at a confirmation dialog during startup.
- `docs/ipc.md` no longer claims `output.configure` runs `wlr_output_test_state`
  before committing. It never has — that is the output-management path — and
  what it actually does (refuse a non-positive scale, refuse the last screen
  off, prefer an advertised modeline) is now what the page says.
- A Viewport session now has an accessibility bus. The desktop is a web page,
  so the engine has already built a real accessibility tree out of it, and with
  the `webkitgtk` backend the whole of that tree is one bus away from Orca —
  the view is the child of a presented `GtkApplicationWindow` inside a live GTK
  main loop, both GTK4 and WebKitGTK speak AT-SPI themselves rather than
  through a bridge, and the shell process inherits the session bus untouched.
  What was missing was the bus: `org.a11y.Bus` is D-Bus activated and a
  compositor started from a TTY has nothing behind it that would have installed
  it, so it was not stopped but unactivatable, and nothing anywhere said so.
  The NixOS module enables it by default, which costs nothing until a screen
  reader asks. `VIEWPORT_CEF_ARGS` is added alongside the `chromium` backend's
  existing pass-through, which is what makes the second Blink backend reachable
  at all. `docs/shell-backends.md` records the verdict for each of the six
  backends and what would have to change for the three that cannot: `wpe` has
  no toolkit in its path and therefore no accessible root to embed the web
  process's tree under, and both Servo backends build AccessKit trees that no
  adapter turns into AT-SPI. The last of those is the default backend, so a
  desk that needs a screen reader wants `shellBackend = "webkitgtk"` until
  Servo grows one.
- A client's buffer is judged by every graphics card on the seat rather than by
  the primary alone. Each card is told which of its screens a window is on and
  each window is told which card to allocate against, and a client that does
  what its per-surface feedback asked — allocating for the second card, because
  that is the card showing it — handed back a buffer that was then offered to
  the *first* card's renderer for approval. A modifier the discrete card
  understands and the display controller does not is the ordinary case, so the
  import failed, and `linux-dmabuf` has one answer to a failed import: a
  protocol error. The client was disconnected for having followed the
  compositor's own instruction. Every online card is asked now and one "yes" is
  enough; a buffer some cards read and others refuse is accepted, and the window
  being missing from the screens that refused it is said once per format,
  modifier and card rather than being a hole in a monitor with nothing in the
  log.
- Two graphics cards no longer give two screens the same name. Connector names
  are handed out per card, so a laptop with an integrated display controller and
  a discrete card beside it has two `DP-1`s, and everything that identifies a
  screen by name takes the name as unique: the config file's per-output rules,
  the active output, the saved layout, the `wl_output` a client binds, and the
  per-output vblank bookkeeping whose entire purpose is that one screen's flip
  must not answer for another's. The first card to claim a name keeps it, so no
  screen on a machine with one card is renamed and no config file stops
  matching, and a collision gets the card index appended and says so.
- `wp-drm-lease-v1` leases a connector from the card that has it. There was one
  lease global for the session, made on the primary card, and a lease request
  was answered out of the primary's DRM device whichever card it named — so a
  headset wired to the discrete card was advertised under the wrong card's node,
  and a client that took the lease would open the wrong card and be handed a
  CRTC number that on that card is very likely a real CRTC, possibly one
  scanning out the desktop. CRTC handles are small integers handed out per
  device, so that collision is the normal case and not the unlucky one. The
  state is per card now, both handlers look the card up by the node the request
  arrived on, and the free-CRTC search is scoped to that card the way the
  connector scan's already was.
- A window that opened before the shell did is focused. Focusing a window is
  the shell's decision, so a client that maps before the shell is running is
  left unfocused for the moment — and the moment used to be for ever. The
  shell would start, find the seat idle and take the keyboard for itself
  under the rule that an empty desktop should still be typable; then the
  window list it asked for would arrive with the window marked as a replay,
  which is a thing a shell restores into a slot and deliberately does not
  steal focus for. Three rules that are each right, and a window between them
  that nothing would ever focus. The floor under an empty desktop now asks
  whether the desktop is actually empty, and focuses the newest mapped window
  if it is not. Worst for X11, which is where it was found: an X client's
  focus is `SetInputFocus`, which is only sent when an `X11Surface` is the
  seat's focus, so an autostarted X11 application sat at `PointerRoot` with
  its keystrokes going to whatever the pointer happened to be over.
- The launcher keeps the caret in its filter field. Every surface the shell
  draws puts the keyboard on the row under the highlight, which is what a
  screen reader is read from — but the launcher is a list *and* a text field,
  and the field is where the typing goes. Its list is rebuilt on the answer to
  every keystroke, and every rebuild moved the caret onto a row, so the field
  lost it a moment after the picker opened and the characters after the first
  went nowhere. The row under the keyboard is now pointed at with
  `aria-activedescendant` rather than focused, which is how a combobox says
  which option is current without moving the caret — and is what the field's
  own `role="combobox"` already claimed. A reader gets the same row read to it
  and the field keeps the keys. The passphrase box in the Wi-Fi picker is the
  other surface with a field and is fixed with it, but only while it is
  asking: that picker's rows hold the keyboard the rest of the time.

## [0.1.8] - 2026-08-17

### Added
- A binding's output and exit status reach the log. A spawned command had its
  stderr on `/dev/null` and its status thrown away, so the log said only that
  something had been started — a screenshot script that died on a bad argument,
  a missing tool or a `set -e` two lines in looked exactly like one that
  worked, and there is no terminal watching to tell them apart. The first
  twenty lines of a child's stderr are now logged against the command that
  produced them, and a non-zero exit is logged with its status. Twenty because
  a failing script says what is wrong at the start, while a browser left
  running for a day writes tens of thousands of lines that would bury
  everything else; reading continues past the cap even though logging stops,
  since a pipe nobody drains fills up and the next write would block the child
  mid-task.

### Changed
- The shell is restarted with a backoff, and is no longer given up on. It used
  to be respawned on the next tick every time, five times a minute, and then
  left down for the rest of the session. Both halves of that were wrong on a
  real fault: an AMD GPU that had run out of memory — a game, a screen capture
  and a language model on the same card — rejected every command submission on
  it, Mesa aborts a process when that happens, and the shell, Chromium and OBS
  all died together. The shell was then respawned five times in ninety
  seconds, each one asking the same exhausted GPU for another 5120x1440
  buffer, before the desktop went blank until the session was restarted. Now
  the first restart is immediate and each one after it waits twice as long
  (1s, 2s, 4s, 8s), and a run that gets through those keeps retrying every
  thirty seconds rather than stopping — so the desktop comes back on its own
  once the cause has gone, and a page that genuinely cannot load costs one log
  line every thirty seconds instead of a session.
- A frame costs less, and the desktop stops re-answering questions it has
  already answered. The shell posts one `view.layout` per window per animation
  frame, and each one used to end by restacking the whole space and re-asking
  which output colour every feedback surface sits on — questions about the
  desktop rather than about the window the message was for, so eight windows
  got the same answer eight times, each time allocating and scanning every
  view. Both are now owed once and settled once per batch, before anything
  else in the event loop can see a stack that has not been restacked. Around
  that: `views` keeps a surface-to-position index, checked against the list
  before it is trusted and falling back to the old walk when it is stale, so
  finding the window behind a commit, a focus change or a hit test no longer
  costs a `WlSurface` clone per window passed; the bridge's writer thread
  drains whatever the producer has already queued into one `write_all`,
  bounded at 64 KiB and never waiting for a straggler, which takes an
  eight-window desk at 60fps from around 480 small syscalls a second to a
  handful; and `frame_for` stops minting border element ids for windows with
  no view, stops building a `String` key per output per frame for a debug line
  nobody is listening to, and stops looking up a lock surface in a map that is
  empty outside a locked session. No behaviour changes from any of it.

### Fixed
- A second locker taking a screen from a lock screen that is drawing, which
  could leave a session locked after a correct password. Smithay grants every
  `ext-session-lock` request and leaves the decision to the compositor, so
  nothing refused the second one; taking it also cleared `lock_surfaces`,
  dropping the surfaces of a locker that was still running and still drawing.
  Two clients then owned one screen, only the newer was rendered, and
  unlocking the one you could see left the other holding a lock nothing on
  screen could reach. It needed nothing unusual to hit: the idle deadline and
  the `lock` binding both call `lock_session` and neither asked whether the
  session was already locked, so locking by hand and then letting the idle
  timer expire was two lockers. The rule is about pixels rather than about who
  asked first — a lock screen that is drawing may not be taken over, one that
  is not may, because running another locker is the only way out of a locker
  that crashed and `check_lock_screen` says to do exactly that. A refusal
  drops the `SessionLocker`, whose `Drop` sends `finished`.
- `Mod4+Shift+b` turning the screens off and something turning them straight
  back on. `render_if_needed` was the only place that checked whether the
  session was blanked, and four paths call `render` around it: the vblank of a
  flip still in the air when the screens went off, the watchdog resuming a
  chain that has legitimately stopped, a connector rescan, and a session
  resume. Any one of them queues a frame, and a queued frame is what wakes a
  panel. The check now sits where the frame is built and committed, and again
  in `render_pass`, the last gate before KMS — so a monitor that arrives
  during a blank comes up asleep with the rest rather than lighting on its
  modeset, which a DisplayPort screen does on its own after sleeping.
- The cursor being drawn at whatever size the theme happened to ship rather
  than the size asked for: the nearest image to `XCURSOR_SIZE` * scale was
  drawn at its own resolution, so asking for 40 from a theme with 32 and 48
  gave 32. The nearest image is now picked for resolution only and drawn with
  an explicit source rectangle and logical size, with the hotspot rescaled to
  match or the pointer aims off the tip of the arrow. Two related leaks are
  closed with it: a reload rebuilt the compositor's theme without telling the
  settings portal, so every toolkit sized its own cursors from the startup
  value for the rest of the session — the portal is now updated, announced,
  and the pointer redrawn rather than waiting for the next motion — and
  neither `XCURSOR` variable reached the session environment, so a client
  started by systemd or activated over D-Bus picked its own default.
- The keymap on an empty desktop not scrolling when it does not fit. The
  tutorial block has had a max-height and `overflow-y: auto` since it was
  written and neither did anything: `.empty` is inert so a click reaches the
  desktop behind it, `pointer-events` is inherited, and the wheel went through
  the list to the page — the one box on screen meant to scroll was the one
  that could not. A `columns: 2` box with a bounded height does not scroll in
  any case, since multicol lays out another column to the right and
  `overflow-y` alone computes the other axis to `auto` as well, so the chords
  that did not fit went behind a horizontal scrollbar instead of below the
  fold. The list is now a wrapping flex row, which overflows downwards, and
  takes the pointer itself while the empty state around it stays
  click-through. Flex and not grid because Servo drops `display: grid` and the
  box falls back to `block` — a single ribbon down the middle, which is what
  two columns exist to avoid.
- The border on a zoomed-out window: one thin line hanging below it and
  nothing anywhere else. `border_sides` was given the frame the shell measured
  on screen together with the hole in the client's own pixels, which are the
  same rectangle only at scale 1. A window on a zoomed-out canvas plane — or a
  thumbnail in the overview, or a cold window in solar's outer orbit — is
  drawn small and never asked to resize itself, so the hole was far larger
  than the frame around it: the bottom and right sides started past the
  frame's far corner and clamped to nothing, and the left side kept the
  client's full height. The scale now comes with it and the hole is converted
  to what is actually drawn before the sides are cut out.

## [0.1.7] - 2026-08-15

### Added
- Notifications can make a sound. The compositor claims
  `org.freedesktop.Notifications` itself, which took playback away along with
  the window when it replaced mako and dunst — a notification has been silent
  here since. `notifications.sound_file` and `notifications.sound_name` in the
  config file say what one sounds like by default, and all three of the
  specification's sound hints are honoured: a sender's own `sound-file` or
  `sound-name` overrides the default for its notification, and
  `suppress-sound` silences it, because that hint means the sender is playing
  its own and two sounds for one event is worse than none. Playback is
  PipeWire, which this program already links for the screencast portal, with
  symphonia decoding — no libcanberra, and so no new library in the closure or
  in nine AUR packages. Each sound decodes and plays on a thread of its own, so
  no sender blocks for the length of one, and decoded files are kept because
  the same short sound plays all session. `sound_name` is resolved by the
  sound-theme search written out: data directories, `stereo/` before the flat
  layout, `.oga`/`.ogg`/`.wav`, and `Inherits` followed with `freedesktop` as
  every theme's implicit parent. A session with no sound server plays nothing,
  says so once, and drops `sound` from its reported capabilities so a sender
  knows to play its own.

## [0.1.6] - 2026-08-15

### Changed
- `Mod4` + right-drag resizes from the corner nearest where the drag started,
  rather than always pulling the bottom right one. The whole window is the
  handle — there is no border to aim at — so the quarter the press lands in
  names the corner, which is how sway reads the same gesture. Taking hold of a
  window on its left and pulling left made it *smaller* before this, because
  the only edges that ever moved were the far ones. The compositor sends the
  corner along with the delta; the shell decides what it means, which differs
  per layout: a tiled window trades with the sibling that edge faces, a
  floating one and a window on the canvas pin the opposite corner and move as
  they size. An edge with no neighbour to trade with — the leftmost window's
  left edge — still takes from the other side rather than doing nothing.

### Fixed
- The bar showing the old volume after a scroll. The widget spawned `wpctl`
  through `shell.exec` and asked for a re-sample in the next message, which
  samples the sink before the spawned process has run — so the bar redrew the
  number that was already there and the new one waited for the next two-second
  tick. `status.volume` changes and samples in that order.
- The compositor losing `org.freedesktop.Notifications` for the rest of the
  session once anything else took it. zbus asks for a name with `DoNotQueue`
  by default, which also decides what happens *after* being replaced — a
  replaced owner is dropped rather than queued — so when the program that took
  it exited, the name was owned by nobody and every notification failed with
  `ServiceUnknown` while the compositor sat there serving the interface. Both
  names it claims are queued for now, and neither is taken from whoever holds
  it: `ReplaceExisting` was in zbus's default too, and it is what let a nested
  compositor take the notification daemon and the portal backend from the
  session it was started inside — the opposite of what `appearance.rs` has
  always said it did.

## [0.1.5] - 2026-08-14

Packaging, and nothing else: the compiled compositor is what 0.1.4 shipped.
The packages are named after the compositor rather than the toolkit it was
rewritten on, every engine has a `-git` and a `-bin` form beside its source
recipe, and all nine sit in one directory each under `packaging/aur`. This is
the release whose artifacts were built from the recipes in its own tree, which
0.1.4's — cut before the rename — could not be.

### Shipping
- One directory per AUR package, all nine under `packaging/aur`, named exactly
  after the repository each one is pushed to — the three source recipes moved
  there from `packaging/arch`, which is gone. A push is a copy of a directory
  now rather than a rule about which file lives where. `build-in-container.sh`
  and `Containerfile` moved up to `packaging/`, and the build script takes a
  package name (`viewport-wpe-git`) as well as an engine (`wpe`), so a `-git`
  or `-bin` recipe can be built before it is pushed anywhere.
- Nine AUR recipes rather than five: every engine now has a `-git` form that
  follows `main` and reports `0.1.4.rN.gSHORT`, and Chromium has the `-bin`
  form the other two already had. The `-git` recipes are their source recipe
  with three differences — the name, a `pkgver()`, and a branch instead of a
  tag — so a change to a build step belongs in `packaging/arch` and then in its
  twin.
- The packages are named after the compositor rather than after the toolkit it
  was rewritten on: `viewport-webkitgtk`, `viewport-wpe`, `viewport-chromium`
  and the two `-bin` recipes beside them, each providing `viewport` and
  conflicting with the others, since a system takes one. Nothing had been
  published under the old names, so there is nothing to migrate. The recipes,
  the container image and every URL follow the repository, which is
  `codebam/viewport`.

## [0.1.4] - 2026-08-14

A desktop that can be given a picture, and a run of fixes to the things that
touch two monitors — a border drawn onto the screen next door, a capture of
both screens showing the second one empty — plus the keys and clicks that
reached nothing: the play/pause key, `Mod4+Tab` on a layout that keeps windows
out of view, and the bar's own workspace pills and window titles.

### Added
- A colour or a gradient as the wallpaper: `wallpaper` takes a CSS value —
  `#1a1b26`, `rgb(...)`, `linear-gradient(...)`, `url(...)` — as well as a
  path, so a colour scheme with no photograph in it does not need one.
- A picture for the desktop background, set three ways: `wallpaper` and
  `wallpaper_mode` in the config file, `--wallpaper` and `--wallpaper-mode` on
  the command line, and `config.wallpaper` on the control socket for changing
  it without a reload. The five fittings — `fill`, `fit`, `stretch`, `center`
  and `tile` — are stylix's `imageScalingMode` spelled the same way, so a
  themed NixOS session hands its settings straight across; see
  `docs/configuration.md`.

### Fixed
- A window dragged towards the edge of one monitor drawing a strip of the
  *next* monitor's window borders over that monitor's windows. The shell
  measures a frame rather than what it painted of one, and the compositor drew
  the shell's pixels wherever that rectangle reached — which on the screen next
  door is that screen's own desktop. The frame is now reported clipped to the
  output it was drawn on, and the compositor draws a window's frame only on the
  output the shell drew the window on.
- Clicking a workspace number or a window's title in the bar doing nothing
  under `bar: auto`. The bar is on screen only while Mod4 is held, so every
  click on it carries the gesture modifier — and with no window under the
  pointer the press started a *pan*, which swallowed it. The compositor now
  declines its Mod4 gestures over anything the shell drew in front of the
  windows, and the floating bar takes the pointer instead of waving it through.
- A capture of every monitor at once showing the second monitor as its desktop
  and window frames with no windows in them. Each monitor's element list
  carries the whole shell buffer — it spans the layout — and a monitor drawing
  itself is bounded by its own framebuffer, which a capture of the whole desk
  is not: the first monitor's copy of the shell was drawn over every monitor
  after it, with the clients behind it. Each monitor's picture is now held to
  its own rectangle.
- The play/pause media key doing nothing. It was bound as `XF86AudioPause`,
  which xkb puts on the *shifted* level of that key — chords match the
  unshifted keysym, so the binding named a level the key cannot produce, while
  skip and previous worked and made it look like playerctl failing. It is
  `XF86AudioPlay` now, running `playerctl play-pause` rather than `pause`.
- The volume, mute, mic-mute and brightness keys, documented as bound by
  default and bound only in `data/config.example.json`. They are defaults now,
  5% a press.
- The active window's border drawn across the bar. The bar sat on z-index 3
  and three window layers sat above it — floating at 5, the canvas's focused
  window and solar's sun at 4 — and the compositor's copy of the bar is a crop
  of the same page, so the border was over the clock on screen as well. The bar
  is above every window layer now, and a sweep in the shell tests holds it
  there.
- `Mod4+Tab` skipping the windows a layout keeps out of view — a column
  scrolled off the strip, a window panned off the canvas. Those are reported to
  the compositor as not on screen, and its cycle walks what is on screen, so the
  one key whose job is reaching them could not. In those two layouts the chord
  now goes to the shell, which walks the whole workspace and brings the window
  it lands on into view.

### Protocols
- `zwlr_foreign_toplevel_management_v1`: activate, close and fullscreen for
  taskbars (`crates/viewport/src/foreign_toplevel.rs` — see also
  `docs/RUST-REWRITE.md`); maximise and minimise are accepted and not acted
  on, because the shell owns the layout.
- `kde-server-decoration` via Smithay's `KdeDecorationState` — a Qt or KDE
  client that speaks only the KDE verb no longer draws doubled decorations,
  and the manager's default and the per-surface answers both derive from the
  `"decorations"` config key.
- `xdg-toplevel-drag-v1`: not advertised. The tab-tearing global is withdrawn
  rather than carried as an advertised-but-inert object that makes browsers
  take a path the compositor never delivers; see `docs/protocols.md`.
- `wlr-export-dmabuf-v1` and `ext-transient-seat-v1`: not advertised.
  Zero-copy capture has `ext-image-copy-capture` and `wlr-screencopy`, and a
  second seat has no virtual-input back end. An always-refused global leaves a
  client that probes and does not fall back worse off than absence would; see
  `docs/protocols.md`.
- Wire up the color management, HDR, output management and tearing-control
  protocol surfaces the shell and clients use — `color-management-v1`,
  `hdr-output-metadata-v1`, `wlr-output-management` and the smithay fork's
  tearing-control patch — see `docs/protocols.md`.
- Publish the workspaces to outside clients, so an external bar has something
  to draw.

### Tests
- Drive `zwlr_foreign_toplevel_management_v1`, `wlr-output-management-v1` and
  `ext-workspace-v1` over the wire, headless and on a real socket alongside
  the existing capture/paint/output-order/screencast/session-lock tests
  (`scripts/integration.sh`, new `tests/foreign-toplevel*`,
  `tests/output-management*`, `tests/workspace*`). They `wayland-scanner` the
  generated marshalling code and check behaviour, not just presence.
- Keep the Wayland integration tests (`scripts/integration.sh`) driving the
  Rust binary rather than the deleted C compositor — capture, session lock,
  output order and the shell layout variants, all headless on a real socket.
- Run the same Rust suite under AddressSanitizer (`.#asan`).

### Shipping
- Cut `0.1.4`: every place the version is written moves together, and the three
  source recipes in `packaging/arch` go back to naming the tag (`_tag=v0.1.4`)
  rather than the commit they sat on between releases. The `-bin` recipes carry
  the new `pkgver` and their `sha256sums_x86_64` stay stale until the artifacts
  are built and uploaded.
- Move the renderer out to its own repository.
- Point the AUR `-bin` package at the `0.1.3` artifact.
- Ship `viewport-smithay-wpe-bin` alongside `viewport-smithay-webkitgtk-bin`;
  keep a single `viewport-smithay` source recipe at
  `packaging/arch/webkitgtk/PKGBUILD` (see `packaging/aur/README.md`) rather
  than carrying a second copy under `packaging/aur/viewport-smithay/src/`.
  The WPE `-bin` remains not yet pushed until the artifact's real
  `sha256sums_x86_64` is filled.

### Docs
- Add this changelog, a `CONTRIBUTING.md`, and a `viewport(1)` man page
  documenting the binary's command-line flags. The man page is now installed
  as `usr/share/man/man1/viewport.1` from the Arch recipes and from the nix
  package's `postInstall`, and a flag change must be reflected there.

## [0.1.3] - 2026-08-05

The first release cut from the Rust rewrite after it reached parity with the
deleted C compositor and the tree stopped carrying two implementations.

### Added
- A `viewport` binary that nests inside the session it was started from, or
  takes the DRM session from a TTY, and a packaged compositor for Arch
  (`packaging/arch/`) and NixOS (`flake.nix`).
- A `viewport` subcommand for the control socket, so a running session is
  drivable from a terminal without anything else installed.
- The WPE, WebKitGTK and Chromium shell backends, selectable at build time
  with `--features wpe` or at runtime with `--shell-backend`.
- **`servoshell` is the default backend** — `nix build`, `nix run` and
  `programs.viewport.shellBackend` all land on it. It is the lightest desktop
  measured (8.5% of a core under load against 9.9 to 11.5, 357 MB against 449
  to 639, four processes against nine to twelve) and the slowest to paint by
  some way (14 frames a second against 43 to 48). `cef`, the previous default,
  is still the answer for a desktop that should feel quick; see
  `docs/benchmarks.md`.
- Two Servo shell backends, `servo` and `servoshell` — the engine embedded and
  the engine driven, as `cef` and `chromium` are for Blink. `servoshell` runs
  nixpkgs' prebuilt browser and compiles no engine (`nix build .#servoshell`);
  `servo` embeds the `servo` crate from a workspace of its own, so the engine
  build it costs cannot be reached by `cargo test --workspace`, by CI or by a
  compositor rebuild. Neither needs an edit to `data/shell/*.js`: the bridge is
  a user script both ends. See `docs/shell-backends.md`.

### Fixed
- A `--exit-after` deadline that silently did nothing on an idle compositor,
  by arming a timerfd the event loop actually wakes for (see `main.rs`).
- Shell loading on a plain `file://` page when the shared MIME database is
  missing — WebKit treated such pages as empty documents (see the `wpe`
  PKGBUILD's notes on `shared-mime-info`).

[Unreleased]: https://github.com/codebam/viewport/compare/v0.13.0...HEAD
[0.13.0]: https://github.com/codebam/viewport/releases/tag/v0.13.0
[0.12.0]: https://github.com/codebam/viewport/releases/tag/v0.12.0
[0.11.0]: https://github.com/codebam/viewport/releases/tag/v0.11.0
[0.10.0]: https://github.com/codebam/viewport/releases/tag/v0.10.0
[0.9.0]: https://github.com/codebam/viewport/releases/tag/v0.9.0
[0.8.0]: https://github.com/codebam/viewport/releases/tag/v0.8.0
[0.7.0]: https://github.com/codebam/viewport/releases/tag/v0.7.0
[0.6.0]: https://github.com/codebam/viewport/releases/tag/v0.6.0
[0.5.0]: https://github.com/codebam/viewport/releases/tag/v0.5.0
[0.4.0]: https://github.com/codebam/viewport/releases/tag/v0.4.0
[0.3.0]: https://github.com/codebam/viewport/releases/tag/v0.3.0
[0.2.0]: https://github.com/codebam/viewport/releases/tag/v0.2.0
[0.1.8]: https://github.com/codebam/viewport/releases/tag/v0.1.8
[0.1.7]: https://github.com/codebam/viewport/releases/tag/v0.1.7
[0.1.6]: https://github.com/codebam/viewport/releases/tag/v0.1.6
[0.1.5]: https://github.com/codebam/viewport/releases/tag/v0.1.5
[0.1.4]: https://github.com/codebam/viewport/releases/tag/v0.1.4
[0.1.3]: https://github.com/codebam/viewport/releases/tag/v0.1.3
