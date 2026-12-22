# Retired / completed roadmap entries

[← Back to the roadmap](roadmap.md)

The [roadmap](roadmap.md) lists only remaining gaps. This page preserves the
entries that have landed or been retired, including the implementation notes
that used to live there.

Six entries came off it at once, which is not the usual way and is worth
naming: the lock screen the shell draws
(`crates/viewport/src/lock.rs`, `data/shell/lock.js`, `idle.lock_command` in
`docs/configuration.md`); the settings panel and the overlay file it writes
(`crates/viewport/src/settings.rs`, `data/shell/settings.js`,
`config.save`/`config.dark_mode`/`output.revert` in `docs/ipc.md`); a keyboard
for every surface that can be opened, and a screen magnifier
(`data/shell/keys.js`, `crates/viewport/src/magnify.rs`, and
`docs/shell-backends.md` for which engine can reach an accessibility bus and
which cannot); the calendar under the clock, and a clock that reads the
locale (`data/shell/calendar.js`, `clock` in `docs/configuration.md`); and
`xwayland.scale`, with the per-toolkit limits recorded in `docs/protocols.md`
rather than promised away.

Before them, the power menu —
`crates/viewport/src/power.rs` for `Suspend`, `Reboot` and `PowerOff` over
logind, `data/shell/power.js` for the rows, `power.action` in `docs/ipc.md`, and
the battery note in `docs/configuration.md`. Before it, the launcher —
`crates/viewport/src/launcher.rs` for the scan and the parse,
`data/shell/launcher.js` for the list and the filter, `launcher.query` and
`launcher.launch` in `docs/ipc.md`, and `menu` in `docs/configuration.md`
for the external menu that keeps `Mod4+d` when one is named. Before that, the
notification centre —
`crates/viewport/src/notification.rs`'s `History` for what is kept and what
leaves it, `data/shell/notifications.js` for the list, `notification.list` and
`notification.forget` in `docs/ipc.md`, and `notifications.history` in
`docs/configuration.md`. Before that, global shortcuts —
`crates/viewport/src/shortcuts.rs`, `docs/protocols.md`'s section of that name
for what is remembered and why, and `shortcuts.pick` in `docs/ipc.md` for the
dialogue. Before that, modifier feedback to a libei client
(`sync_eis_modifiers` in `crates/viewport/src/libei.rs`); before that, the
inhibit interfaces:
`org.freedesktop.ScreenSaver` and `org.freedesktop.impl.portal.Inhibit` in
`crates/viewport/src/inhibit.rs`; and before those, the on-screen keyboard:
`data/shell/osk.js`, `docs/ipc.md`'s `osk.key`/`osk.wanted` and
`docs/configuration.md`'s default bindings.

## Remote desktop

The sender EI server and the receiver used by InputCapture are both done —
`crates/viewport/src/libei.rs`, `crates/viewport/src/input_capture.rs`, and
`docs/protocols.md` for how their opposite directions differ.

**The clipboard for a remote session is in, for both.** The
`org.freedesktop.impl.portal.Clipboard` interface is served, `RequestClipboard`
is answered through `Start`'s `clipboard_enabled` field, and text is bridged
through the compositor's clipboard history in both directions. It is still its
own consent question — reading the desk's clipboard is not the same permission
as typing into it — so a session only gets it when it asks. Both RemoteDesktop
and InputCapture sessions may ask; a plain screen share may not, since it has
no input of its own to paste into.

## A protocol found by the same sweep

This section carried one entry, and it has come off. **`wp-color-representation-v1`
is in**: `crates/viewport/src/color_representation.rs` is the server side, the
declaration lives on the surface and is checked against the committed buffer's
format, and `docs/protocols.md`'s hardware-video section says what a client can
now say and what the renderer takes from it in place of the height guess.

## What the machine underneath does not do yet

This section used to carry two entries. One of them, `xwayland.scale`, has
landed. The other said multi-GPU and whole-device hotplug were missing, and it
was wrong — it was written from `udev.rs`'s header comment, which was stale,
rather than from the code under it, which has had `devices: Vec<Device>`, a
renderer per card, per-device dmabuf feedback and `on_gpu_added`/
`on_gpu_removed` for some time. The entry is gone and the header comment is
fixed. What the audit that found this out *did* find is below: the places
where one card is still assumed, all of which now have an answer, and the one
that does not.

**The built-in shell's blur is in.** The shell is rendered from an imported
DMA-BUF as `render::Shell`, not from a `WaylandSurfaceRenderElement`, so no
`wl_surface` survives for `ext-background-effect-v1` to extend. Its blur-region
metadata now rides the socket instead: `OverlayRect` grew an optional `blur`
field (`crates/viewport-ipc/src/request.rs:1720`), the shell sets it on the
pieces that are meant to be glass — `data/shell/geometry.js:1224` asks for the
floating bar — and `crates/viewport/src/render.rs:473-503` pushes the same
framebuffer-effect element a client's request would under that piece of the
shell's texture. Vulkan support is in too: `VulkanFrame` captures an active
frame into a sampleable image and runs a nine-tap blur, and the DRM backend
advertises the global whenever its renderer can draw the effect
(`crates/viewport/src/udev.rs:1496-1504`), so translucent web chrome and
ordinary Wayland clients get the same blur on real hardware.

**A buffer no scanout card can import is copied, not dropped.** Per-surface
feedback tells a client which card is displaying it, and `cross_gpu =
"portable"` narrows the default advertisement to what every card can import,
which between them cover every client that listens. A client that ignores
both hands over a buffer the scanout card cannot take: it is imported on a
card that can, drawn into a shadow buffer allocated on the scanout card, and
the shadow is shown — cached per buffer, with a CPU readback behind the GPU
blit for cards that share no renderable format (`crates/viewport/src/cross_gpu.rs`,
and the rules in `crates/viewport/src/multigpu.rs`). Only if even the copy
cannot be made is the surface dropped from that screen, with one line in the
log naming the format, the modifier and the cards.

The remaining two-card hardware validation and its five-step test plan stay
under [Open items](roadmap.md#open-items) in the roadmap.

## Runtime-togglable settings

The aim is that every setting in the config file can also be changed at
runtime over the control socket — no file edit, no reload — persisting
through `config.save` when wanted and re-announced in the `config` event.
That is what a settings panel, a keybinding, a verification tool and a
wallpaper cycler all want, and it is why the runtime tier sits between the
bootstrap file and the overlay in `docs/configuration.md`.

This section was the startup-only list: what deliberately has no runtime
setter, and why. Everything else the config file can set can now also be
changed over the control socket, and this section is no longer where the
rest of those live — when a setter lands it is documented where the rest of
that subject is, in `docs/ipc.md` and `docs/configuration.md`. The remaining
startup-only entries are in the roadmap's
[Not runtime-settable](roadmap.md#not-runtime-settable) section.

Two groups have come off this list whole, and are worth one paragraph each
as the record of what they cost, because the shapes are the templates the
next group will be judged against:

* "Just another `config.*` setter, the `config.gaps` shape" — every
  shell-carried block now has one: `config.motion` and `config.group`,
  `config.clock`, `config.bar` and `config.bar_blur`, `config.bar_widgets`
  and `config.bar_items`, `config.logo` and `config.tutorial`,
  `config.tiling_mode`, `config.layout` and `config.layout_extensions`,
  `config.focus_crosses_outputs`, `config.osk`, `config.tray`,
  `config.clipboard_history`, `config.icon_theme`, `config.theme`,
  `config.rules`, `config.layer_rules`, `config.decorations`,
  `config.workspaces` and `config.opacity`, plus the cursor's remaining keys
  (`theme`, `size`, `follow_mouse`, `follow_mouse_threshold`, on the same
  `config.cursor` message the hide trio landed on). Each is a request
  variant, an apply arm, a `Config` field and an overlay field. What went in
  that shaped like its own sentence: the booleans with a natural opposite
  (`config.bar_blur`, `config.logo`, `config.tutorial`,
  `config.focus_crosses_outputs`, `config.tray`) toggle on a bare message;
  whole-list setters (`config.bar_widgets`, `config.bar_items`,
  `config.layout_extensions`, `config.rules`, `config.layer_rules`,
  `config.workspaces`, `config.theme`) take the file's own JSON and replace,
  so an empty value is a clear rather than a no-op; the validation a file
  only warns about (an unknown tiling mode, layout or osk policy) is refused
  over the socket instead. Two carry more than a value:
  `config.bar_widgets` and `config.bar_items` re-price the status sampler
  through the same `apply_bar_config` the file's reload uses, and
  `config.layer_rules` compiles before anything changes. One familiar loss
  came with the ride and is written down where it happens (`config.save` in
  `docs/ipc.md`): an `ai` bar widget's credential env names do not cross
  back into the overlay, because only the provider reaches the shell.

* "A setter plus new machinery" — `config.idle` and `config.lid`,
  `config.keyboard`, per-device `config.input`, `config.notifications` and
  `config.magnify`. Each is a request variant, an apply arm, a `Config` field
  and an overlay field. What the machinery cost: `config.idle` re-arms the
  timers (`Idle::rearm`) rather than just storing values, so a deadline
  turned on while the desk has been quiet gets a full period and nothing is
  woken; `config.keyboard` replaces the seat's keyboard through the same
  `apply_keyboard` the file's reload uses, and a keymap xkb refuses is
  rejected over the socket rather than warned about; `config.input` names its
  device the way `input_config_for` does and reconfigures the connected
  devices at once; `config.notifications` re-reads the sound player and the
  history through the same `apply_notifications_config` a reload uses;
  `config.magnify` reads its effective, clamped values back off the
  magnifier, and lowering the ceiling repaints as a reload does.

## OLED panel care and the extension ecosystem

A focused batch, agreed all at once and completed as one goal rather than
rediscovered piecemeal. All seven entries below have landed. The thread
through most of it is the OLED desk this
compositor runs on: burn-in is exposure — light × time in one place — so the
answers are dimness, motion that never settles, and spreading the load across
subpixels. That is the same reasoning as the `border.animated` drift and the
`wallpapers/oled/` art in the nixos config. The rest mature the extension hooks
(layout, widget, wallpaper) into a small ecosystem. Status is marked per entry;
an entry comes off this list and is documented where its subject lives when it
lands.

### 1. Per-output wallpaper extensions — done

Landed: the per-output `outputs` block carries `wallpaper_extension` /
`wallpaper_options`, the `config` event carries `output_wallpapers`, and the
shell applies each output's extension to its own `.desktop`. Documented in
`docs/wallpaper-extension.md` ("Per-output wallpapers").

The wallpaper hook (`docs/wallpaper-extension.md`) is page-level: one extension
draws `document.documentElement`, and every output's `.desktop` mirrors it. The
OLED desk is two monitors joined as one 5120×1440 surface, and its own notes
call the mirror out ("one screen, not a panorama"). Let each output select its
own wallpaper extension — or the same one seeded per-output — so the desk can be
one continuous scene or two independent ones.

Scope: the per-output `outputs` config block gains `wallpaper_extension` /
`wallpaper_options`; the `config` event carries them per output; the shell
applies the extension with the output's `.desktop` as `root` rather than the
document element, tracking the active extension per output and clearing it on
change. The gradient demo's class hook moves from `html.<class>` to the root
element so it paints one output. The page-level selection stays as the default
for outputs that name none.

### 2. An OLED drive-budget guard in the extension loader — done

Fold the `bake.mjs verify` methodology (mean linear drive < 8%, fraction over
half drive < 0.8%, peak 0.40–0.95, fraction over 25% grey < 62%) into the shell:
when a wallpaper extension is applied, sample its first rendered frames into a
canvas, measure the same metrics, and warn on the error stream — or refuse,
configurably — when a frame blows the budget. Turns a manual headless check into
a built-in safety net for any future extension. Shares the pixel-sampling code
with the panel-drive widget below.

Landed: `data/shell/panel.js` measures the four metrics in linear drive and
rasterises the live wallpaper through an SVG `foreignObject` (computed styles
inlined property by property — `cssText` is empty in CEF). The guard
(`wallpaper_oled_guard`: off / warn / refuse, default warn) samples once on apply
and warns or takes the extension down. Documented in
`docs/wallpaper-extension.md` ("The OLED drive-budget guard").

### 3. A live panel-drive bar widget — done

A widget extension (or built-in module) that estimates the screen's current mean
linear drive and peak, with a small sparkline, so the cost of a wallpaper or a
bright application is visible in real time. Samples the wallpaper layer — the
part the shell draws — on a slow interval; the metrics are the same as the
guard. Depends on the sampling code in #2.

Landed: a built-in `panel` bar module, opt-in by naming `"panel"` in `bar_items`.
It samples each output's wallpaper every 5s (only while a bar carries it) and
draws the mean drive as a percentage, with the peak / over-half / wash in the
tooltip. The sparkline is left as optional polish — the live number and the
full-metrics tooltip are the substance. Shares `panel.js` with the guard.

### 4. Extension options in the settings panel — done

Let a wallpaper or widget extension declare its options (the gradient's
`colors` / `angle` / `duration`) and render them as real controls in the settings
panel, writing back through the runtime `config.*` setter, so tuning an
extension does not mean editing JSON. The descriptor gains an optional `options`
schema; the panel draws it; the value rides the existing config path.

Landed for wallpaper extensions: a descriptor may carry an `options` schema
(`{key, type, label, default, min, max, step, choices}`, types number / text /
toggle / choice), validated at registration. The settings panel draws a
"Wallpaper extension" section from the selected extension's schema and writes
each change back through the new `config.wallpaper_options` runtime setter. The
gradient demo declares `angle` and `duration`. Widget extensions now declare the
same `options` schema, and the panel draws a "Widget extensions" section with a
group per custom widget on the bar — a `bar_items` override is the list it reads
when present, otherwise `bar_widgets` — writing each change back through
`config.bar_items` / `config.bar_widgets`, which remounts the widget on the new
options. A name placed twice is drawn per instance. Documented in
`docs/wallpaper-extension.md` and `docs/custom-widgets.md`.

### 5. A notification extension hook — done

Complete the extension trio (layout, widget, wallpaper) with notifications: a
`notification_extensions` manifest and a `registerNotification` API letting a
script draw or filter notification popups the same way the others draw their
piece. Mirrors the existing loader / registry / lifecycle shape.

Landed: the manifest + selection ride the config path (`notification_extensions`
/ `notification_extension`), the shell loads and registers descriptors
(`registerNotification`, validated), and the selected extension's `filter`
(return false to keep a popup off screen) and `render` (decorate the popup the
shell built) run per notification, both contained so a bad script cannot silence
the desktop. The shell keeps the popup, its actions and the history. Documented
in `docs/notification-extension.md`, demo at `examples/notifications/badges.js`.

### 6. An idle dim ramp — done

The desk blanks at `idle.blank_after`; add a configurable gradual dim before
that, so the panel spends the idle window at falling drive instead of
full-brightness-then-off. An `idle.dim_after` / `idle.dim_floor` (or similar)
ramps a brightness multiplier — compositor gamma, or a shell overlay — down from
1 toward a floor as idle progresses, reset by any input. OLED-friendly and
cheap.

Landed: `idle.dim_after` / `idle.dim_floor` ramp a brightness multiplier from 1
to the floor across the window from `dim_after` to `blank_after` (or the
following minute with no blank), applied through the compositor gamma so it
composes with the calibration and any night-light client rather than replacing
them (`gamma::scaled`). The 1s idle tick drives the ramp; any deliberate input
or bus simulate-activity brightens it again at once. Config-file and runtime
`config.idle` paths both carry it; the idle tests cover the ramp, the floor
clamping and the no-blank window.

### 7. A game mode — done

One toggle (config `game_mode`, a runtime setter, and a bind) that strips shell
animations, hides the bar, and pauses the wallpaper drift while gaming — cutting
compositing overhead and distraction. Adjacent to `streamingMode` in the nixos
config but compositor-side: it sets the motion durations to zero, hides the bar,
and tells wallpaper extensions to pause. Restores on toggle-off.

Landed: `game_mode` in the config file, the `config.game_mode` runtime setter
(absent toggles) and a `game-mode` bind action. The shell's `applyGameMode`
zeroes the motion pace (restoring the configured pace on the way out), hides the
bar through the relayout, and calls the active wallpaper extensions' optional
`pause`/`resume` hooks — with an `html.game-mode` CSS rule pausing animations as
a fallback for extensions that declare none. The gradient demo declares the
hooks. Shell tests cover the toggle, the bar, the hooks and the config path;
config, IPC and binding tests cover the key, the setter and the action.

## F7 — Servo compile policy — decided

The embedded Servo crate stays outside the root workspace and is not compiled
by CI or the pre-commit hook: its pinned `servo` source dependency is an
hours-long engine build, and `src/main.rs` uses Servo types directly, so there
is no engine-free type-check to wire into CI. The exclusion is a deliberate
policy, recorded in `crates/viewport-shell-servo/AGENTS.md`,
`docs/shell-backends.md` and the `excluded-crates` comment in
`.github/workflows/ci.yml`. Changes to the crate, or to the `viewport-ipc` /
`viewport-shell-bridge` APIs it calls, must pass the documented manual
compile-check before merge:

```sh
nix develop --command bash -euo pipefail -c 'cd crates/viewport-shell-servo && cargo check --locked --all-targets'
```

`tests/servo-compile-policy.test.sh` guards the exclusion and the documented
command; CI's `excluded-crates` job continues to check the manifest and
lockfile through `cargo deny`.

## W1C-12 — Smithay fork `DrmLeaseState::drop` — fixed

`DrmLeaseState::drop` now captures the type-erased `GlobalRemover` in
`new_with_filter` and calls `remove_global` while the global is still held, so
dropping a lease state withdraws its `wp_drm_lease_device_v1` global instead of
leaving a stale duplicate for every GPU reopen. Fixed in the Smithay fork at
`a5c36653` and landed at `dd7f7435` (merged `4fe5a61f`), with the fork patch
notes and the two `recovery.rs` comments updated; the fork's own regression
test asserts the global is gone after drop.

## F16 — hostile virtual-keyboard keymaps — landed

`tests/virtual-keyboard-client.c` gained `--hostile-keymaps`, which sends
zero-length, `u32::MAX`-declared and truncated `xkb_v1` keymap memfds over
`zwp_virtual_keyboard_v1`. `tests/virtual-keyboard-keymap.test.sh` runs it
against a headless compositor and checks that the compositor survives, a
refused replacement leaves the accepted keymap in place, and a fresh virtual
keyboard still works after refusals; the six server-side keymap refusals are
counted. Landed at `2ba5003d` (merged `de74d71c`) and registered in
`scripts/integration.sh`.

## F11 — Xwayland maximize transitions — landed

`tests/xwayland-fullscreen-client.c` gained `maximize-prop` and
`maximize-client` modes: the first writes `_NET_WM_STATE_MAXIMIZED_VERT` /
`_NET_WM_STATE_MAXIMIZED_HORZ` directly into the property and clears it, the
Wine shape; the second sends the EWMH `_NET_WM_STATE` ClientMessage with `ADD`
and then `TOGGLE`. `tests/xwayland-fullscreen.test.sh` asserts the
foreign-toplevel `maximized` field moves 0 -> 1 -> 0 for both, alongside the
existing fullscreen case. Landed at `71e4b2e2` (merged `cacb515f`).

## F11B — Xwayland drag and release — landed

`crates/viewport/tests/xwayland_drag_release.rs` and
`tests/xwayland-drag-client.c` cover `_NET_WM_MOVERESIZE`: the X11 client sends
it as an EWMH ClientMessage on left press, and the headless test injects
pointer/button input to assert `layout.move.delta`, `layout.drag.end` on
release, and that `output.query` still answers — the pointer-grab release
deadlock regression. Skipped cleanly when libX11 or Xwayland is absent.
Landed at `fa006445` (merged `3074cb93`).

## F12 — view.parent via xdg-foreign v2 — landed

`crates/viewport/tests/xdg_foreign_parent.rs` maps a parent and child
xdg_toplevel, exports the parent over `zxdg_exporter_v2`, imports the handle
and calls `zxdg_imported_v2.set_parent_of` on the mapped child, then asserts
the control socket receives `view.parent` naming the child and the parent.
Landed at `e003572d` (merged `5685306e`); the `view.parent` row in
`docs/ipc-coverage.md` is marked tested.

## F12B — private-bus service mocks — landed

`tests/dbus_service_ipc.rs` starts a private `dbus-daemon` per test with
minimal NetworkManager, BlueZ and UPower stand-ins reached through
`DBUS_SYSTEM_BUS_ADDRESS`. It drives `network.radio`, `network.disconnect`,
`bluetooth.power` (with the picker opened so snapshots are published) and a
subscribed `power.update` after a forced `config.lid` refresh, asserting both
the mock-side state and the IPC event fields. Skipped where `dbus-daemon` is
absent. Landed at `87184e06` (merged `239e11bf`); the `docs/ipc-coverage.md`
rows are updated.

## F13 — surface-tree and wl_region stress guard — landed

`crates/viewport/tests/surface_tree_stress.rs` maps an xdg toplevel with a
64-deep nested subsurface chain plus 64 star subsurfaces, each with small
ARGB8888 shm buffers, sets input and opaque regions of 2048 rectangles on the
root, and asserts the headless compositor stays alive, `view.query` replays
the mapped window, a pointer move over the input region is survived and a
screencopy frame completes within a generous 10s deadline. Liveness only; no
timing or CPU assertions. Landed at `3070d7be` (merged `0db79a81`).

## F14 — GPU slot and lease decisions — landed

`crates/viewport/src/recovery.rs` moved the GPU slot lookup, pending-add
matching/pruning and lease-state replacement rules out of the stateful hotplug
methods into free functions beside `bus_id_of`, so they can be exercised
headlessly without a DRM device. `on_gpu_added`/`on_gpu_removed` and
`install_device` call the helpers; behaviour is unchanged. `recovery::tests`
covers bus match, sole-offline fallback, new slot, already-driving,
removed-slot lookup, pending-add pruning, lease replacement policy and source
pins for `lease_state_for` wiring. Landed at `ceb04fd1` (merged `2afebbef`).

## F15 — shell.reload wire-event test — landed

`tests/shell-reload.test.sh` mirrors `shell-stop`'s python stub through
`VIEWPORT_SHELL_BIN` on private XDG dirs, waits for the watch and the stub
connection, subscribes on the control socket, atomically replaces the watched
`index.html` (tmp + mv), and asserts `"type":"shell.reload"` arrives within
five seconds. Registered beside `shell-stop` in `scripts/integration.sh`;
`tests/shell.test.js` also asserts the `--bar` 30px height. Landed at
`1f6d1cb7` (merged `5d36cf58`).

## Minor cleanups — landed

- The optional `FadeSnapshot::popups` → `Arc` allocation cleanup in
  `crates/viewport/src/fade.rs` is done: `FadeSnapshot::popups` is now an
  `Arc<HashMap<ObjectId, f32>>` shared across frames, replacing Wave 4A's
  thread-local `shared_popup_alphas` cache in `render_frame.rs` (`3dc6c2f1`,
  merged `8735c7e4`).
- The stale pre-unmap configure handling at `tests/paint-client.c:349-353` is
  fixed: the client acknowledges a configure that arrives after its null-buffer
  unmap commit has set the local `unmapped` flag, and returns without starting
  the draw loop or closing itself (`2a659f00`, merged `4d6611c8`).

## Where the retired entries landed

The six entries named at the top of this page came off the list; each is now
documented with the rest of its subject rather than here. This is an index of
those homes, using only the paths and message names the opening already gives —
no new claims about what any of them does. The rows follow the order they were
named above.

| Retired entry | Now documented in |
| --- | --- |
| Lock screen the shell draws | [`docs/configuration.md`](configuration.md) — `idle.lock_command`; `crates/viewport/src/lock.rs`, `data/shell/lock.js` |
| Settings panel and the overlay file it writes | [`docs/ipc.md`](ipc.md) — `config.save` / `config.dark_mode` / `output.revert`; `crates/viewport/src/settings.rs`, `data/shell/settings.js` |
| A keyboard for every surface that can be opened | [`docs/shell-backends.md`](shell-backends.md) — `data/shell/keys.js`, and which engine can reach an accessibility bus and which cannot |
| A screen magnifier | [`docs/shell-backends.md`](shell-backends.md) — `crates/viewport/src/magnify.rs` |
| The calendar under the clock, and a clock that reads the locale | [`docs/configuration.md`](configuration.md) — `clock`, `data/shell/calendar.js` |
| `xwayland.scale` | [`docs/protocols.md`](protocols.md) — its per-toolkit limits |
