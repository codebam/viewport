# Rust rewrite (formerly branch `smithay`, now `main`)

## On this page

- [Decisions](#decisions)
- [What Smithay gives us and what it does not](#what-smithay-gives-us-and-what-it-does-not)
- [Scene graph](#scene-graph)
- [Web engine: Servo](#web-engine-servo)
- [Crates](#crates)
- [Protocol coverage](#protocol-coverage)
- [Why smithay is a fork](#why-smithay-is-a-fork)
- [Order of work](#order-of-work)
- [Parity, and when the C tree goes](#parity-and-when-the-c-tree-goes)
- [Notifications, and where they come from](#notifications-and-where-they-come-from)
- [The window list](#the-window-list)
- [What the config file does, and does not](#what-the-config-file-does-and-does-not)
- [Known rough edges on real hardware](#known-rough-edges-on-real-hardware)
- [Two backends, one description of a frame](#two-backends-one-description-of-a-frame)
- [Diagnostics](#diagnostics)
- [Running it now](#running-it-now)

This is a ground-up reimplementation of the Viewport compositor in Rust. The C
compositor on `wlroots` that this replaced reached parity and was deleted;
`main` is the Rust compositor and the daily driver.

What does *not* change: `data/shell/` is the product. The HTML/CSS/JS shell is
carried over untouched, and the JSON protocol it speaks is the fixed contract
the Rust compositor must satisfy.

## Decisions

| Area | Decision |
|---|---|
| Compositor framework | Smithay fork `codebam/smithay`, rev `7ef1e52958daa075c7225f3d1e4080a9cbab6a06` (see root `Cargo.toml`; the original decision was Smithay 0.7) |
| Scene graph | `smithay::desktop::Space` + a custom `RenderElement` for the shell |
| Web engine | WPE WebKit, as the C build uses (the original decision; six backends now exist — see `docs/shell-backends.md`) |
| IPC | Byte-compatible with the C protocol; `data/shell/*.js` unchanged |
| Colour | Colour-managed render path from day one, `color-management-v1` wire protocol deferred |
| Explicit sync | `linux-drm-syncobj-v1` from day one (Smithay ships it) |
| License | `viewport` GPL-3.0-or-later; `viewport-ipc` and `viewport-web` MIT |

### Licensing

The C build is MIT throughout. The rewrite splits it, which is only possible
because there is exactly one copyright holder — relicensing needs no consent
today and would need everyone's later.

`crates/viewport` is **GPL-3.0-or-later**. Compositor internals are the part
with the most existing prior art, and nearly all of it is GPL: niri,
cosmic-comp, KWin, mutter. `color-management-v1` and `wlr-output-management`
both have to be written from scratch against Smithay, and being able to adapt
niri's rather than work from the bare XML is worth real weeks.

`crates/viewport-ipc` and `crates/viewport-web` stay **MIT**. The protocol crate
should be reusable by anyone writing an alternative shell against this
compositor, and the DMA-BUF `RenderingContext` in `viewport-web` is exactly the
kind of thing Servo would want upstream — Servo is MPL-2.0, which cannot absorb
GPL-3.0 code.

The cost of the GPL half is that it is a one-way valve: code can be adapted
*from* niri and cosmic-comp, but nothing in `crates/viewport` can ever be
upstreamed into Smithay or wlroots, which are MIT. Anything generic enough to
be worth upstreaming should be written in one of the MIT crates on purpose.

### The C tree is gone

`src/` and `include/` stayed as long as they did because they were the
reference being ported against — every Rust module landed with the C file it
replaced named in its header comment. Those header comments are still there and
still worth reading; they say what the port was checked against.

They were deleted once parity landed, on the terms set out under "Parity, and
when the C tree goes" below: the whole integration suite passing against the
Rust binary, the compositor verified on real hardware, and a replacement for
what the sanitizer job covered. `data/`, `protocols/`, `docs/` and `packaging/`
are permanent.

Nineteen C files live in `tests/`, and are not leftovers: Wayland and
XWayland test clients (`paint-client.c`, `capture-client.c`, `lock-client.c`,
`frame-client.c`, and the protocol/XWayland suites added beside them).
They link `wayland-client` (or Xlib/XTest) and the generated marshalling code,
take the compositor under test as an argument, and are what
`scripts/integration.sh` drives against the Rust binary. `.clang-format` stays
for them.

## What Smithay gives us and what it does not

Verified against Smithay master `39cd5f1` (2026-07-24) — historical; the
pinned fork revision is in the decision table above and root `Cargo.toml`.

Present in `smithay::wayland`: `shell::xdg`, `shell::wlr_layer`, `session_lock`,
`text_input`, `tablet_manager`, `foreign_toplevel_list`, `drm_syncobj`, `dmabuf`,
`presentation`, `viewporter`, `fractional_scale`, `image_copy_capture`,
`idle_notify`, `security_context`, `single_pixel_buffer`, `content_type`,
`alpha_modifier`.

Absent, and therefore ours to write:

- **`color-management-v1`.** Written, in `crates/viewport/src/color_management.rs`, with
  the renderer's colour transforms behind it. The *wire bindings* existed —
  `wayland_protocols::wp::color_management`, pulled in via Smithay's `staging`
  feature — so it was a `Dispatch` impl rather than protocol codegen. The MIT
  crates cannot absorb GPL code; `crates/viewport` is GPL-3.0-or-later, so
  niri/cosmic-comp could be adapted there.
- **The wlr protocols, all written by hand.** `wlr-output-management`,
  `wlr-output-power-management`, `wlr-gamma-control`, `wlr-screencopy` and
  `wlr-foreign-toplevel-management`, with XML in `protocols/`.
- **`tearing-control-v1`.** The protocol *and* the flip: Smithay's DRM backend
  had no way to ask for an immediate page flip either, which is why the fork
  exists. See below.
- **A `wlr_scene` equivalent.** See below.

## Scene graph

The C build leans on `wlr_scene` for three things at once: hit-testing via
`wlr_scene_node_at()`, damage tracking, and the shell-buffer-under-clients
stack. Smithay has no scene graph, so:

- `desktop::Space` holds the client windows.
- The shell's DMA-BUF becomes a custom `RenderElement` rendered *below* every
  space element, spanning the whole output layout.
- Hit-testing is `Space::element_under()` with a fallback to the shell element,
  which reproduces the C property that "pointer is over a window" versus
  "pointer is over the shell" needs no geometry bookkeeping.

Subsurface and popup trees, which `wlr_scene` handled for free, come from
`smithay::desktop::{Window, PopupManager}`.

## Web engine: Servo

Two gaps between WPE WebKit and Servo have to be bridged. Neither is fatal.

**What shipped instead, and what this section is still for.** Servo is a shell
backend now, twice — `servo` embeds the engine in the shell process and
`servoshell` drives nixpkgs' browser; `docs/shell-backends.md` has both. Both
put the page in a *window*, so the second gap below is the one they close and
the first is not on their path: a Wayland client's buffer is a DMA-BUF without
anybody implementing `RenderingContext`. The analysis below records the
in-process Servo design (the experimental `dmabuf.rs` spike was retired in
commit `14180d3c` once the out-of-process `servo` and `servoshell` backends
shipped).

**1. There is no `WPEBufferDMABuf` equivalent.** Servo's built-in
`RenderingContext` implementations (`WindowRenderingContext`,
`OffscreenRenderingContext`, `SoftwareRenderingContext`) are all surfman-backed
and none exports a DMA-BUF.

**This was the one unproven assumption in the plan, and it was spiked against
Servo `954690b` (2026-07-27) and run on real hardware before the out-of-process
backends landed:**

- The trait (`components/shared/paint/rendering_context.rs`) is implementable
  from outside Servo. Its required methods are `size`, `resize`, `present`,
  `make_current`, `read_to_image`, `gleam_gl_api` and `glow_gl_api`. Nothing
  forces surfman on an implementor: `connection()` defaults to `None`, which
  costs only WebGL surface sharing.
- `prepare_for_rendering` exists precisely to let an embedder bind its own
  framebuffer. So we allocate with GBM, import as an `EGLImage`, hang it off an
  FBO, and Servo draws into the buffer the compositor will scan out.
- `refresh_driver()` returning our own `RefreshDriver` gives back the frame
  pacing WPE had. `observe_next_frame(callback)` is called when Servo wants the
  next frame; calling it from the output's frame handler pins the shell's paint
  rate to real vblank rather than a free-running timer.
- The fence is `EGL_ANDROID_native_fence_sync`: `eglCreateSyncKHR` after the
  draw calls, `eglDupNativeFenceFDANDROID` for an fd that a `drm_syncobj`
  timeline takes. The test polls it as a `sync_file` to prove it is one.

The decisive test renders on one EGL display and reads the pixels back on a
second, entirely separate one, through the exported fd alone — which is exactly
the Servo-to-compositor handoff. Note that the GPU tests *skip* on a machine
with no render node, so `VIEWPORT_REQUIRE_GPU=1` turns every skip into a
failure; without it a machine where EGL will not even load reports a pass, which
is indistinguishable from the buffer sharing working.

One correction to an earlier assumption: the export path is not
`EGL_MESA_image_dma_buf_export`. The buffer is allocated by GBM, so the fd comes
from `gbm_bo_get_fd` and EGL is only used to *import* it. That is simpler and
avoids depending on a Mesa-specific extension.

**2. There is no `window.webkit.messageHandlers`.** The shell's entire bridge
to the compositor is two call sites:

- outbound, `data/shell/state.js:13` — `const bridge = window.webkit?.messageHandlers?.viewport;`
- inbound — the compositor evaluates
  `window.dispatchEvent(new CustomEvent('viewport', {detail: ...}))`
  (`crates/viewport-ipc/src/js.rs`; in the deleted C tree this was the former
  `src/web.c`, kept here only as history)

So a preload script injected before the shell's own scripts can define
`window.webkit.messageHandlers.viewport` over whatever transport Servo gives us,
and dispatch the same `CustomEvent` inbound. The JSON on the wire stays
byte-identical and `data/shell/*.js` needs no edit. This is why
`viewport-web` exposes a transport-agnostic `WebEngine` trait rather than
binding the shell to Servo directly — if Servo does not work out, only that
crate changes.

## Crates

```
viewport-ipc          the JSON protocol, serde types, no compositor deps
viewport-web          WebEngine trait; the WPE backend behind the `wpe` feature
viewport-shell-bridge bridge between the compositor and out-of-process shells
viewport              the binary: Smithay compositor, Space, input, outputs
```

The shells that run in a process of their own are crates beside these —
`viewport-shell-gtk`, `-chromium`, `-servoshell` in the workspace, `-cef` and
`-servo` outside it, because building either of those builds an engine.

`viewport-ipc` has no dependency on Smithay or Servo on purpose: it is the
piece with an existing test oracle (`tests/shell.test.js`) and it should stay
testable without a compositor.

## Protocol coverage

The authoritative contract is `docs/ipc.md`; the serde `rename` values in
`crates/viewport-ipc/src/request.rs` (inbound, shell → compositor) and
`crates/viewport-ipc/src/event.rs` / `event/*.rs` (outbound, compositor → shell)
are the source of truth for the ~100 request types and their events (including
`view.maximized`, `session.lock`, `config.*`, `extensions.*`, `gesture.capture`,
`workspace.list` inbound and `view.anr`, `shell.reload`, `extensions.list`,
`shortcuts.pick` outbound, among many others). Earlier C-era lists sourced to
the deleted `src/ipc.c` were removed as incomplete.

### Wayland protocols

Beyond what Smithay hands over: `wlr-screencopy`, `wlr-output-management`,
`wlr-output-power-management`, `wlr-gamma-control`,
`wlr-foreign-toplevel-management`, `tearing-control-v1`, `ext-data-control`,
`ext-image-capture-source` and `ext-image-copy-capture`, `cursor-shape`,
`content-type`, `alpha-modifier`, `pointer-gestures`,
`keyboard-shortcuts-inhibit`, `text-input-v3` with `input-method-v2` and
`virtual-keyboard-v1`, `tablet-v2`, `linux-drm-syncobj-v1`, `xdg-dialog-v1`,
`color-management-v1` and `color-representation-v1`.

Also implemented, from what Smithay ships: `xdg-system-bell`,
`xdg-toplevel-tag` and `wp-pointer-warp`.

**`wp-fifo` and `wp-commit-timing` are back, and this time they work.** Both
block a client's commit until the compositor releases it, and the first attempt
advertised them and froze every client that used them. Three things were wrong,
and only the first was the one the removal commit predicted:

1. **Nothing re-examined the blocked commit.** `Barrier::signal` sets a flag; the
   commit it was holding sits in a queue that is only looked at again when the
   compositor calls `CompositorClientState::blocker_cleared`. Without that call
   the client commits for ever and the compositor applies none of them — which
   from the outside is a window frozen on its first frame while the client is
   busy and healthy. `WAYLAND_DEBUG=1` on the client is what showed it: a steady
   stream of `set_barrier`, `wait_barrier`, `commit`, and nothing coming back.
2. **The deadline was measured against the wrong clock.** A commit timer's
   timestamp is CLOCK_MONOTONIC; `release_frame_barriers` was handing it time
   since the compositor started, which is smaller by the machine's uptime, so
   every deadline was in the future and every timed commit blocked for ever.
3. **The clock stopped when the drawing did**, which is the one that was
   foreseen. `arm_barrier_tick` runs a timer at the refresh interval while any
   surface is using either protocol, so a barrier is released even on a frame
   that has nothing to draw. It stops after a second of releasing nothing, and a
   commit starts it again — an idle desktop with no such client ticks not at
   all.

Verified with `vkcube`, which uses both through Mesa's Vulkan WSI: 1170 commits
applied and 600 barriers released in ten seconds, against one commit and a
frozen cube before. `MESA_VK_WSI_PRESENT_MODE=immediate` is what proves the
protocols are the difference rather than something else about the client.

`VIEWPORT_FIFO=0` withdraws both globals without a rebuild, because these two
have frozen every client that used them once already.

Still not implemented: `wlr-export-dmabuf` and `ext-transient-seat`
(both deliberately not advertised until backend export/input support exists).
`ext-workspace`, `drm-lease`, `security-context`, `xdg-toplevel-icon`,
`xdg-foreign` and `xwayland-keyboard-grab` are all implemented.

## Why smithay is a fork

`crates/*/Cargo.toml` point at github.com/codebam/smithay rather than upstream,
for seven patches (fork `codebam/smithay`, rev
`7ef1e52958daa075c7225f3d1e4080a9cbab6a06`; see root `Cargo.toml`). The list below says what each is for; the workspace
`Cargo.toml` carries the same list beside the pin, plus the history of the
patches that dropped out of rebases when upstream absorbed them — the
virtual-keyboard hook and the drm-lease errno line — and the tags of every
revision before a rebase. That file is the authoritative account, because it
travels with the revision it describes.

- `DrmCompositor::set_allow_tearing`. Tearing is an asynchronous page flip —
  the frame lands as soon as the hardware takes it rather than at the next
  vblank — and the flag for it lives inside the atomic commit smithay builds.
  Nothing upstream reaches it: `FrameFlags` decides which planes may scan
  out, and `queue_frame` takes no commit flags. Without the patch,
  tearing-control-v1 is a protocol the compositor can advertise and never
  honour, which is worse than not advertising it. The patch gates on the
  driver capability and returns whether the request will be honoured, because
  a commit carrying a flag the driver does not know is refused outright — that
  would stop the output rather than tear it. Upstreamable, and the fork
  should go away when it lands.
- `drm/renderer`: carry a client's acquire point instead of assuming it
  waited. A blocker is a file descriptor in the event loop and a wakeup per
  commit per surface; a client painting faster than the display paid for
  thousands of those a second here. Both places that touch the buffer wait
  on the point themselves instead.
- xwayland: read `_NET_WM_STATE` back when a client writes it itself. Wine
  sets fullscreen by writing the property, not by sending the EWMH
  ClientMessage, and upstream only ever hears the message; the fork re-reads
  the property and offers the change to `property_notify`, but only when the
  value actually differs, so the compositor's own writes never arrive as if a
  client had asked.
- xwayland: set `_NET_WM_FULLSCREEN_MONITORS` back to the client's value.
  Wine sends the client message and then expects EWMH's echo; without one its
  fullscreen handshake never completed and the request reverted about two
  seconds later. The compositor echoes the value; the layout stays its own.
- drm: make the atomic exit restore a commit the kernel can accept. The old
  restore replayed the whole pre-session snapshot in one `ALLOW_MODESET`
  commit — a connector's DPMS, immutable properties, framebuffer objects —
  and was answered `EINVAL` on every exit, on every atomic driver, so the
  getty was lit again only by the console's next repaint. The fork now
  captures only what the atomic uAPI can accept back, keeps what can go
  stale (the mode, the colour LUTs, HDR metadata) as blobs of its own, and
  leaves what cannot be restored — a CRTC whose connectors went away, a
  plane whose framebuffer died with a previous compositor's fd — out of the
  commit rather than failing it for the outputs that can come back. The
  gamma residue this compositor had is covered by that: the night-light LUT
  is part of the state the restore puts back. Upstreamable.
- drm: a compositor can run the exit restore itself (`DrmDevice::restore_previous_state`).
- fix(virtual-keyboard): bound and snapshot client keymaps.

## Order of work

1. **Done.** `viewport-ipc` — the protocol, ported field by field.
2. **Done.** `viewport` — winit and headless backends, `Space`, xdg-shell, the
   control socket. Windows are placeable by a script before any web engine
   exists; see below.
3. **Done.** `viewport-web` — WPE WebKit, not Servo. The shell draws the
   desktop on both backends: WebKit paints into a DMA-BUF, the compositor
   copies it into a buffer of its own, and each backend imports that.
4. **Done.** udev/DRM backend, verified on hardware: two 2560x1440 displays
   side by side on an RX 7900 XTX, the Vulkan renderer drawing to both, VT
   switching and the quit chord working. Explicit sync and colour transforms
   are in the renderer, which is now its own repository:
   [viewport-vulkan](https://github.com/codebam/viewport-vulkan).
5. **Done.** Config file, layer-shell (bars and launchers), xdg-activation,
   linux-dmabuf, xdg-decoration, Xwayland, the cursor, and directional focus.
6. **Done.** session-lock, verified against swaylock.
7. **Done.** The layout watchdog, and system statistics for the bar.
8. **Done.** Pointer capture, the foreign toplevel list, and notifications.
9. **Done.** The small protocols a desktop assumes are there: primary
   selection, clipboard managers, idle inhibit and idle notify, viewporter,
   presentation time, single-pixel buffers, fractional scale — and the X11
   half of the clipboard.
10. **Written by hand, because Smithay implements none of them.** Done:
    `zwlr_screencopy_manager_v1`, and HDR's two connector properties —
    `Colorspace` and `HDR_OUTPUT_METADATA` — which its DRM backend does not
    expose, `zwlr_output_manager_v1`, `zwlr_gamma_control_v1`,
    `zwlr_foreign_toplevel_management_v1` and `tearing-control-v1`.
11. **Done. Ordinary ports.** text-input, tablet and gestures, and the
    appearance portal.
12. **Done. The screencast portal.** `org.freedesktop.impl.portal.ScreenCast`
    and a PipeWire stream, served from the compositor rather than left to
    xdg-desktop-portal-wlr — which can only offer monitors, because
    wlr-screencopy can only capture outputs. Offering a *window* is the whole
    reason to own the interface, and it is what niri and hyprland concluded
    too. Frames are composited straight into a DMA-BUF the consumer imports.
13. **Done. The screen-share chooser**, drawn by the shell and steered by the
    compositor. Version 4 of the interface, so a share can be restored:
    OBS and anything else that keeps a token gets the same monitor or window
    back without the chooser, by name rather than by an id that dies with the
    compositor.
14. **Done. The RemoteDesktop portal.**
    `org.freedesktop.impl.portal.RemoteDesktop`, served from the same object,
    the same bus name and the same session table as ScreenCast — the frontend
    uses one session handle across both interfaces, so answering one of them
    from another backend cannot work. CreateSession, SelectDevices and Start,
    then one D-Bus call per input event, each checked against the devices the
    person at the machine actually allowed and handed to the seat through the
    `inject_*` helpers in `crates/viewport/src/input.rs`. Consent goes through
    the screen-share chooser with the device set named in it, because agreeing
    to be watched and agreeing to be typed into are different decisions.

    Two deliberate refusals. A remote-desktop grant is never restored from a
    token: `restore_data` is the right trade for a picture and the wrong one
    for a keyboard, so `persist_mode` is answered with zero and every session
    asks. And a session is refused outright when no desktop page is drawing —
    the screen-share path falls back to sharing the focused window in that
    case, which is not a fallback to make when what is being handed over is
    control of the machine.

    Version 2 of the interface, which is the version that adds ConnectToEIS:
    a libei socket the application drives directly instead of a D-Bus call per
    event. The server behind it is `crates/viewport/src/libei.rs`, built on
    smithay's `backend_libei`, and the reason it is a small file is that
    smithay's wrapper presents a libei client as an `InputBackend` — so a
    remote keystroke goes through `process_input_event` and is filtered by the
    same shortcut table a real one is. The bus thread makes a `socketpair`,
    answers the call with one half and sends the other to the compositor,
    because an EI context is read by a calloop source and the D-Bus call has
    to be answered synchronously. Consent is spent when the client's devices
    are created: only the granted ones exist, so an ungranted capability has
    no object to bind. Revocation is the socket closing — closing the session,
    or the frontend's bus name going away, drops the source that owns it — and
    anything the client was holding down when it went is released, because a
    process killed mid-drag would otherwise leave a button or a modifier
    latched in the one real seat.

    The Notify path is unchanged and still works; an application picks. Both
    end at the same seat.

### Still open

Nothing in the compositor's own behaviour, as far as this list knows. What is
left is protocols nobody here has needed yet:

`ext-workspace` is done, and was the interesting one: the compositor did not
know what the workspaces *were*. They are the shell's, so the IPC grew a
message in each direction — `workspace.list` in, `workspace.request` out — and
`crates/viewport/src/workspace.rs` relays between that and the protocol. The
shell remains the only thing that decides what a workspace is or which one is
showing. `cargo run -p viewport --example workspaces` is what a bar sees.

`drm-lease` is done too, with the caveat that nobody here has a headset: a
connector marked `non-desktop` is not driven as a monitor but offered for
lease, and a client that takes one gets the connector, a free CRTC and that
CRTC's primary plane. `cargo run -p viewport --example leases` shows what a VR
runtime sees — on a machine with no headset, a device that hands over a DRM fd
and offers nothing, which is the right answer rather than a failure. The lease
*request* path has never run against real hardware and is the part to distrust.

Done since, all four by delegation to what Smithay ships:
`xdg-toplevel-icon` — a window says what it looks like in a list, and the icon
name reaches the shell as an optional `icon` on `view.props`, so the taskbar
and the overview can draw one; `security-context` — a client that connected
through a sandbox's socket is tagged with what the sandbox said, and a
sandboxed client cannot create sandboxes of its own; `xdg-foreign` — a surface
one client can hand to another by name, so a portal's dialog is parented to
the window that asked; and `xwayland-keyboard-grab` — an X11 client that wants
every key, which is games and virtual machines. That last global is only
advertised to Xwayland (Smithay's `can_view`), so it does not appear in
`wayland-info` and its absence there is not a fault.

Three things this list called open have been done, and are noted because the
list said otherwise for long enough to be worth contradicting on the record:
the shell **does** receive input (`shell_pointer_motion`, `shell_pointer_button`
and `shell_pointer_axis` in `input.rs`, and keys through `Action::Web`, all of
which become real `WPEEvent`s in `crates/viewport-web/shim/viewport-shim.c`); a
screencast **does** renegotiate; and Mod4 with the left button **does** move a
tiled window, by floating it where it already is, which is what sway does.

Output rotation works, on all eight transforms, verified on the panel rather
than only in a capture. It did not for a long time, and the way the tests said
otherwise is worth reading before trusting a test in this area:
`docs/ROTATION.md`.

A screencast renegotiates now — `Stream::renegotiate`, with a settle of 250ms
so that dragging a window's edge does not allocate three screens' worth of
buffers per frame of the drag.

Keys from a virtual keyboard reach the compositor. `zwp_virtual_keyboard_v1`
sends them straight to the focused client, so `wtype` could type and could not
work a binding or answer the screen-share chooser. Upstream Smithay absorbed
the fork's former `VirtualKeyboardKeyFilter` hook patches; `crates/viewport/src/input.rs`
now implements upstream `process_virtual_keyboard_event`, which activates the
virtual keyboard's own keymap on the seat and hands its keys to
`process_input_event` exactly as a physical key arrives.

## Parity, and when the C tree goes

"Every Rust module lands with the C file it replaces named in its header
comment. They get deleted once parity lands" is above, and until now *parity*
was not defined anywhere. Here is the definition, chosen because it is the one
that can be run rather than argued about.

**The C integration tests are the specification.** `tests/capture.test.sh`,
`tests/lock.test.sh` and `tests/output-order.test.sh` each take the compositor
binary as their first argument. They start it `--headless`, drive it over the
control socket with real clients, and check what came back — they do not care
which language wrote it. Point them at the Rust binary and the answer is a
number.

Making that possible needed one change: the scripts find the socket by grepping
`WAYLAND_DISPLAY=` out of the startup log, because libwayland picks the name
and there is no way to ask for a particular one. The deleted C tree's former
`src/main.c` printed it in
that shape and the Rust build printed only the bare name, so every one of these
tests failed at "the compositor did not come up" without ever reaching what it
meant to test. `crates/viewport/src/main.rs` now prints the same shape.

The three JS tests (`shell-*`, `kiosk`) are not part of this. They exercise
`data/shell/`, which is the product and outlives both compositors.

### Where it actually stands

Run against both binaries on one machine, 2026-07-30 — an AMD workstation, no
display attached to the headless runs:

| test | C | Rust |
|---|---|---|
| `output-order` | pass | pass |
| `capture-tiling` | pass | pass |
| `capture-scrolling` | pass | pass |
| `session-lock-crash` | fail | pass |

The whole suite passes against the Rust binary. `session-lock-crash` failing
against the C one is an artefact of this machine rather than a fault: it wants
`WLR_RENDERER=vulkan` on a headless run and does not get a usable device, which
is what the lavapipe ICD in the CI job exists to give it. The Rust build passes
it here because its headless backend renders through surfaceless EGL and never
asks for a device node — see below.

**`output-order` passes now.** It did not because `output.test_add` was
rejected with "headless hotplug is only available under `--headless`" by an arm
in `apply.rs` that rejected it unconditionally, *including* under `--headless`,
while `headless.rs` opened by saying that request is what the backend exists
for. The headless backend can plug and unplug virtual outputs, appended to the
right in the order they arrive, which is what `Space::outputs()` then hands back
and what the shell reads as left-to-right.

**`capture-*` needed a decision, and it went the other way.** The test client
binds `ext_foreign_toplevel_image_capture_source_manager_v1`, which this build
declined to advertise on the grounds — written at `handlers/mod.rs` — that a
window captured apart from the desktop loses the frame the shell drew around
it. That reasoning did not survive contact with the screencast portal, which
has to offer windows and does, compositing each one's own surface tree through
`read_window_pixels`. Declining only here left a client speaking the standard
protocol worse off than one going through the portal, for the same picture. The
global is advertised now and a toplevel source captures through the same path
the portal uses.

### The headless backend has a renderer

It did not, and that was the last structural gap. Every capture path composites
where the renderer is — `service_image_capture` and `service_screencopy` are
called from `winit.rs` and `udev.rs` — so a backend without one accepted
screencopy requests and never answered them: `pending_capture_frames` filled up
and nothing drained it. wlroots never had the problem, because
`WLR_BACKENDS=headless` takes `WLR_RENDERER` like any other backend.

**It is GLES, and that is a decision rather than an accident.** Vulkan is what
this compositor draws with everywhere else, and Smithay's
`VulkanAllocator::new(phd, usage)` would give offscreen targets with no GBM
device and no DRM node, so it looks like the shorter path. It is not, because
of where these tests have to run: `VulkanAllocator` allocates through
`VK_EXT_image_drm_format_modifier`, lavapipe does not implement it — the same
reason `Gpu::Gles` exists at all — and a GitHub-hosted runner has no
`/dev/dri`. A Vulkan headless backend would pass on a workstation and fail in
CI, which is the half a test exists for.

So: a surfaceless EGL display (`EGL_MESA_platform_surfaceless`), a
`GlesRenderer` on it, and `GlesRenderbuffer` offscreen targets, which involve
no DMA-BUF and so are what software Mesa serves with no device node at all.
That is already the pair the nested backend captures with, so nothing
downstream changed — the capture paths were generic over the renderer.

Two things worth knowing about it.

Captures are serviced from the frame timer rather than at the end of a render,
because there is no render: nothing scans out. Sixty times a second costs
nothing while nothing is waiting, since each call returns immediately on an
empty queue.

The renderer is optional. Smithay loads libEGL through a `LazyLock` that
`.expect()`s, so on a machine with no `libEGL.so.1` the first EGL call of any
kind panics and there is no error to return instead; `headless.rs` catches that
and carries on without a renderer. A compositor that still runs every IPC and
window-lifecycle test is worth more than one that refuses to start, and those
are most of what runs headless. The panic message reaches the log through the
default hook before it is caught, so the diagnosis is not swallowed.

That optionality is also how the first CI run failed *quietly enough to read*:
the compositor came up, `output-order` passed, and the three tests that want
pixels reported `FAIL a frame arrives`, with the reason a few lines earlier.

    Missing extensions: ["EGL_MESA_platform_surfaceless"]
    Unable to find suitable EGL platform

Not because the runner's mesa lacks the extension. libEGL.so.1 is libglvnd, a
dispatch library with no driver of its own: it loads one named by a JSON file
in `/usr/share/glvnd/egl_vendor.d` or `/run/opengl-driver/...`. NixOS has the
second and a GitHub runner has neither, so no vendor was loaded, so there were
no EGL client extensions *at all* — and "no vendor" is reported as "that
platform is unsupported". It is the kind of failure that looks like a driver
problem and is a search-path problem, which is why it worked on a workstation
and not in CI.

`devShells.rust` sets `__EGL_VENDOR_LIBRARY_DIRS` to this flake's own mesa.
That variable *replaces* the default search path rather than adding to it, so
the shell renders through the driver the flake pins and not whatever the host
happens to have — reproducible on a runner and on a workstation alike.

### The checklist

`src/` and `include/` can be deleted when, and not before:

1. ~~`capture.test.sh`, `lock.test.sh` and `output-order.test.sh` pass against
   the Rust binary.~~ Done — all four cases, on this workstation. They are not
   yet *run* against it by anything but a person, which is item 5.
2. ~~`meson.build` no longer needs to build a compositor.~~ Done — it is gone
   entirely, along with `meson.options`. The `shell-*` and `kiosk` targets it
   used to define run directly under node in CI and had not needed meson for a
   while. `unit` and `binding` went with the C sources they tested; the Rust
   IPC parser has its own tests in `crates/viewport-ipc`.
3. ~~The sanitizer job has an equivalent.~~ Done, and it took two things
   rather than one, because the question was posed wrongly. ASan over the C
   compositor was the *amplifier*; `scripts/asan-hotplug.sh` was the *test*.

   Rust removes the corruption, not the mistake. The same wrong lifetime here
   is a stale view id, a `WeakOutput` that stops upgrading mid-capture, or a
   crtc left behind in `dirty_outputs` — assertion failures and wrong
   pictures, which no sanitizer sees. So the churn is the replacement:
   `plugging_outputs_in_and_out_leaves_the_layout_consistent` in
   `crates/viewport/tests/control_socket.rs` drives 150 plug events and
   asserts the layout stays ordered, the count returns, and a name is never
   reused. It could not have been written before `output.test_add` worked.

   The sanitizer still earns its place at the FFI boundary — ~187 `unsafe`
   blocks against WebKit, EGL, libinput and Vulkan — where Rust's guarantees
   stop. The `asan` job runs the whole suite under
   `-Zsanitizer=address` with `-Zbuild-std`, so the standard library carries
   the same instrumentation; without that an overflow inside a `Vec`
   operation reads as a clean run. It covers *both* sides of the boundary,
   which the C job never did.

   Miri was considered and does not apply: it cannot execute FFI or syscalls,
   so it cannot run a compositor at all.
4. ~~`.github/workflows/ci.yml` no longer has a job gated on `COMPOSITOR_CI`.~~
   Done — both gated jobs are gone and the variable is referenced nowhere. What
   they were for is covered unassisted now: the same three test scripts run in
   the `rust` job against the Rust binary, and the `asan` job instruments it.
5. ~~Those tests run on every push against the Rust binary.~~ Done. The
   `rust` job runs `scripts/integration.sh`, which compiles the clients
   directly — they link `wayland-client` and the generated protocol sources
   and nothing else — and drives a default-features binary with no WebKit in
   it. Unassisted, because the compositor no longer needs a device node.

## Notifications, and where they come from

Nothing on a Linux desktop sends a notification to the compositor: they go over
D-Bus to whichever program has claimed `org.freedesktop.Notifications`. This
compositor claims it and forwards each one to the shell, so a notification is
part of the desktop rather than a separate client floating over it, and its
styling is the stylesheet already open in the editor.

That service runs on a thread of its own with a channel back into the event
loop. zbus wants an async runtime and this loop is GLib with calloop nested
inside it; making three schedulers agree is worse than one channel.

Failing to claim the name is not fatal. A session where mako or dunst already
holds it still has a working compositor — it just has no notifications, which
is what it had a moment earlier.

## The window list

`ext_foreign_toplevel_list_v1` is implemented: a taskbar or switcher written as
an ordinary client can see every window, its title and its app id, and hears
when one closes.

`zwlr_foreign_toplevel_management_v1` is implemented too, and that is the one
most existing taskbars use — it carries activate, close, fullscreen, maximize
and minimize requests as well as the list. Smithay has no implementation, so it
meant writing the protocol dispatch by hand rather than wiring one up; the
result is in `foreign_toplevel.rs`, where activate, close, fullscreen, maximize
and minimize each reach the matching window. The three window-state requests
take the same `apply` path as the shell's own commands and tell the shell the
new state, since it owns the layout.

## What the config file does, and does not

`~/.config/viewport/config.json`, or `--config`. Examples of applied keys (the
list is non-exhaustive; see `docs/configuration.md` and `config::File` in
`crates/viewport/src/config.rs` for the full set, including `shell_backend`,
`env`, `layout_extensions`, `tray`, `game_mode`, `gpu`, `pixel_format`, `osk`,
`layer_rules`, `gestures`, `magnify`, `lid`, `bar_items`): `url`, `terminal`,
`menu`, `layout`, `logo`, `tutorial`, `bar`, `rules`, `theme`, `binds`,
`binds_override`, `keyboard`, `cursor`, `outputs`, `startup`.

Also applied: `fallback` and `timeout_ms` (the deadline is on the first
painted frame, not on the load event — a page that loads and then stalls is
invisible to load-failed), `idle`, `adaptive_sync`, `vt_switching`,
`decorations`.

`dark_mode` too, and it is the config key with the most machinery behind it:
acting on it means running the `org.freedesktop.impl.portal.Settings` D-Bus
service, which is how a GTK or Qt application learns the colour scheme. The
value alone changes nothing — see `appearance.rs`. `Mod4+Shift+d` toggles it,
and running applications switch on the portal's `SettingChanged` signal rather
than at next start.

Absence is not a default. Every key is optional and the file is a patch over
the built-in values, so a key left out never resets something a flag set. Two
bind blocks, deliberately: `binds` is the whole keymap — presence means no
built-ins, so an empty one asks for none — while `binds_override` layers over
them, and a `null` claims a chord and does nothing with it, which is how a
default is removed rather than replaced.

## Known rough edges on real hardware

One thing the log says on every run. It does not stop it working, and it was
described here for a while in a way that made it sound like flakiness. It is
not. A second one — the exit restore — was fixed by the fork's fifth patch;
its story stays because the shape of the failure is worth knowing.

- The exit restore used to fail on every run — `Failed to restore previous
  state. Error: Invalid argument` — and that was structural, not flaky.
  `Drop for AtomicDrmDevice` replayed *every* property it captured at
  creation in one `ALLOW_MODESET` commit, and the snapshot filtered
  nothing, so the request carried a connector's DPMS, which the atomic API
  refuses by design ("legacy ... can only be set via legacy uAPI");
  immutable properties such as a connector's EDID and a plane's `type`,
  which the property validator rejects; and the framebuffer objects
  themselves, which are not atomic targets at all. `EINVAL` was that
  refusal — a lost fd or master would answer `EBADF` or `EPERM`, and
  master was in fact still held. The restore never once succeeded on this
  machine.

  The screen was nonetheless never left in our mode: each surface's
  `clear_state` on the way out is a real commit that resets the planes,
  disconnects the connectors and disables the CRTCs, and it runs before
  the device's drop. What the dead commit failed to do was the *positive*
  half — lighting the getty's framebuffer again — which the console's
  next repaint supplied, and why a session "came back regardless".

  The fork now captures only what the atomic uAPI can accept back, keeps
  what can go stale as blobs of its own (the mode, re-read through the
  legacy CRTC ioctl; the gamma LUT and HDR metadata, copied at capture —
  the pre-session ids can be freed by our own modesets), and leaves what
  cannot be restored — a CRTC whose connectors went away while we ran, a
  plane whose framebuffer died with a previous compositor's fd — out of
  the commit rather than failing it for the outputs that can come back.
  So the getty's framebuffer is lit by us at exit, and the residue this
  compositor had is gone with it: the night-light LUT a session leaves
  behind (the legacy gamma ioctl becomes the CRTC's GAMMA_LUT in the
  kernel, and `clear_state` never touched it) is part of the state the
  restore puts back.

  What it still cannot do: DPMS is set by neither half — the atomic API
  cannot set it, the restore sets `ACTIVE` instead, and the console
  asserts its own blanking state the next time it touches the connector.
  And a driver whose legacy gamma is not backed by a LUT property would
  keep its ramp; none of the drivers this builds on is in that class. The
  exit log line to watch is the absence of the EINVAL — and the getty
  being visible without waiting for a repaint, which is what the line
  never proved on its own.

- For a while after that patch the restore *ran* in the unit tests and
  never in a session. It lived only in `Drop for AtomicDrmDevice`, and a
  real exit does not reach that `Drop`: the device is behind an `Arc`, a
  detached thread or a stored handle can keep it alive past the
  compositor's teardown, and the process then leaves through `_exit` with
  the device still active and nothing restored. An instrumented run on a
  Steam Deck showed it: the state dropped, the event loop dropped, the
  device still reported `active = true`, and no restore line was logged —
  and the old build produced no `EINVAL` either, because its commit was
  never attempted. So the fifth patch had the right commit and the wrong
  trigger.

  The fork now exposes the restore as `DrmDevice::restore_previous_state`
  (same body, `&self` because everything it reads is immutable), and the
  compositor calls it from its own teardown — after the shells are
  stopped, before the state goes, while the device is still ours. The
  device's active flag is cleared by that call, so the eventual `Drop`
  does not commit it twice. Verified on the Deck with the `restore-proof`
  harness: the restore line is logged, the commit is accepted, and a
  3000 K night-light LUT held live at quit goes with it. The half a
  machine cannot say was then checked on the Deck's own panel: the console
  on the VT that came back was its normal colour, with the tint still held
  by the client when the session ended — not orange.

  Both halves were covered by the 2026-11-25 Steam Deck run (see
  `docs/stability.md`); other drivers and HDR paths remain untested.

- `Failed to destroy old mode property blob: No such file or directory`, once
  per output during a modeset. Harmless *in the shape we see it*, for a reason
  worth writing down: the device is created with its connectors disabled, so the
  reset leaves every CRTC with no mode and the snapshot honestly records blob id
  0. Ids are minted from 1, so id 0 has never named a blob, nothing was
  allocated and nothing leaked; seeing this line once per output at bring-up is
  evidence that the reset ran. It stops being harmless in a different shape: a
  `TEST_ONLY` commit that passes followed by a real commit that fails destroys
  the blob, leaves `current` behind, and the retry then destroys a *real* id and
  logs the same line beside an `Error setting crtc`.

`Unable to become drm master, assuming unprivileged mode` used to be listed
here too, with a note that master was "evidently acquired later, because the
modeset succeeds". It was not. Nothing claimed it, every page flip failed with
EPERM, and because a failed flip takes its vblank with it the output stopped
for good — which read as a dead monitor rather than a permission error. It is
claimed explicitly at startup now. A warning that is filed as harmless because
the next step appeared to work is worth more suspicion than that one got.

## Two backends, one description of a frame

`crates/viewport/src/render.rs` holds what an output draws, and both backends
use it. A `Frame` says what should appear and is worked out with no renderer at
all; `build` turns it into elements with whichever renderer the backend has —
Vulkan on DRM, GLES nested.

That split exists because the two had drifted. The element list used to be
assembled inside the DRM path against one concrete renderer, so the nested
backend drew windows on a flat colour while the real one drew the desktop, and
nested is where most development happens. Layering, clipping and the cursor
live in one place now.

## Diagnostics

Bring-up on real hardware turned on questions the log could not answer, because
the screen was the only witness and several different faults produced the same
picture. Two things exist for that:

- `VIEWPORT_DUMP_OUTPUT=/tmp/out.ppm` writes one composite per output, from the
  same element list and damage tracker the output was given, plus the shell's
  own buffer from the same moment. Comparing the two separates "the shell
  painted nothing" from "the shell never reached the screen"; measuring a pixel
  separates the clear colour from a window's background. Both distinctions
  cost a run each to learn.
- `VIEWPORT_SCANOUT=0` composites everything instead of putting elements on DRM
  planes. Slower and always correct, so it tells a plane problem from a
  renderer problem in one run.

Two references were worth more than reading this code again: the deleted C
tree (in git history) for what
the C build does about the same problem, and smithay's `anvil` for how a
smithay compositor is normally shaped. The rendering loop drew several times
per refresh until it was compared against the latter.

## Running it now

```
./scripts/run-drm.sh                    # real hardware, from a TTY
./scripts/run-drm.sh --exit-after 120   # ... stopping by itself
./scripts/quit.sh                       # stop one from another TTY
cargo run -p viewport -- --headless --socket /tmp/vp.sock   # no GPU, no display
cargo run -p viewport                                       # nested, in a window
node scripts/place.js /tmp/vp.sock                          # a stand-in shell
```

`run-drm.sh` re-enters the dev shell itself: the binary dlopens libvulkan,
libgbm, libEGL and libwayland rather than linking them, so it needs that
library path at run time and not only at build time. Ctrl+Alt+F1 through F12
switch VT and Ctrl+Alt+Backspace quits.

`scripts/place.js` speaks the same protocol `data/shell/*.js` speaks and does
the one thing the compositor cannot do for itself: decide where windows go. It
tiles them left to right. Point a client at the compositor's Wayland socket
(`WAYLAND_DISPLAY=wayland-N foot`) and it gets placed.

The headless backend is a virtual output and a timer standing in for vblank,
plus an optional surfaceless GLES renderer for captures (absent when libEGL
cannot load). It is what makes the whole window lifecycle and the entire IPC
protocol testable in CI, and what `output.test_add` is gated on.

### What step 2 deliberately does not do

- **No layout policy, at all.** A window is created but not mapped into the
  `Space` until a `view.layout` arrives for it. There is nowhere a window could
  legitimately be drawn before the shell has said where.
- **No client-driven move or resize grabs in step 2.** These are implemented
  now without adding compositor layout policy: after validating the request's
  seat and press serial, the compositor follows the pointer and sends the shell
  deltas, which the shell resolves against the window's layout.
- **Per-window opacity is stored but not applied.** Applied since step 3.
- Notifications, keybindings, config parsing and HDR answer with an `error`
  naming what is missing rather than failing silently. All four are implemented
  now; the last two points are kept for the record of what step 2 was.
