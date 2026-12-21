# cua-driver interop with headless Viewport

Date: 2026-12-21 (nixos-server, NixOS 27.05, x86_64)

## Verdict

`cua-driver` 0.52.0's native-Wayland backend works end-to-end against
`viewport --headless` for capability probing, output capture, desktop-scope
virtual-pointer input (click, scroll, drag), virtual-keyboard typing, and
AT-SPI background actions on an occluded window. One Viewport-side blocker was
in the way and is fixed in this branch (the `zwlr_virtual_pointer_manager_v1`
global); all remaining refusals are cua-driver 0.52.0-side gaps or Wayland
design boundaries, listed below with verbatim driver responses.

Base used: `eb0a2eb1` (`wt/t_81267b63`, card 1/8 — `zwlr_virtual_pointer_manager_v1`),
which branches from `ba759d1c` (`main` at cut time). Card 1 was in review and
not merged to `main`; this branch fast-forwarded onto card 1's commit so the
prerequisite is part of the tested tree. No Viewport source changes beyond
card 1's commit were needed.

## Driver provenance

- Release: `cua-driver-rs-v0.52.0` (published 2026-11-15), asset
  `cua-driver-rs-0.52.0-linux-x86_64-binary.tar.gz`.
- Tarball sha256: `55c99ec4177170b1a440a5efd41e55bacae1e9fe257c96dcd9e5b81ef9085036`
- Extracted binary sha256: `2809161490351e7ba6b870a0bc2528e713927e98ae1dd54557aa0cdf9b454193`
- `cua-driver --version`: `cua-driver 0.52.0`

The binary is installed at `~/.cache/cua-driver-0.52.0/cua-driver` by the repro
script when absent; the script verifies both checksums.

## Session, a11y, and exact launch commands

All of the following runs with a short private `XDG_RUNTIME_DIR` under `/tmp`
(UNIX socket path limit; Viewport rejects a runtime path whose control socket
would exceed 107 bytes).

```sh
RUNTIME=$(mktemp -d /tmp/vpcua.XXXXXX); chmod 700 "$RUNTIME"
unset WAYLAND_DISPLAY DISPLAY
export XDG_RUNTIME_DIR="$RUNTIME"
export XDG_DATA_DIRS="<at-spi2-core>/share:${XDG_DATA_DIRS:-}"
export ATSPI_DBUS_IMPLEMENTATION=dbus-daemon
export PATH="$(nix build --no-link --print-out-paths nixpkgs#wtype | tail -1)/bin:$PATH"
```

Session bus and AT-SPI:

```sh
mapfile -t DBUS_LINES < <(dbus-daemon --session --fork --print-address=1 --print-pid=1)
export DBUS_SESSION_BUS_ADDRESS="${DBUS_LINES[0]}"
"<at-spi2-core>/libexec/at-spi-bus-launcher" --launch-immediately &
```

`at-spi2-core` is `nixpkgs#at-spi2-core` (2.62.1 in the store) and is only
needed at runtime for its launcher/registry; it is not a Viewport build input.

### Accessibility setup (toolkit accessibility on/off)

- No `gsettings set org.gnome.desktop.interface toolkit-accessibility true`
  was run; `NO_AT_BRIDGE` was unset. The GTK4 fixture was launched with
  `GDK_BACKEND=wayland GTK_A11Y=atspi`. The explicit
  `at-spi-bus-launcher --launch-immediately` plus `GTK_A11Y=atspi` is what makes
  the GTK client register with `org.a11y.atspi.Registry` in this headless
  session. `health_report` then reports
  `Wayland session: org.a11y.Bus reachable on the session bus; AT-SPI inspection will work.`
- **`ATSPI_DBUS_IMPLEMENTATION=dbus-daemon` is required.** In this systemd user
  session the launcher otherwise picks dbus-broker, whose activation of the
  registry fails and the GTK client logs:

  ```text
  Gtk-CRITICAL **: Unable to register the application: GDBus.Error:org.freedesktop.DBus.Error.NameHasNoOwner: Could not activate remote peer 'org.a11y.atspi.Registry': unit failed
  ```

  Forcing the dbus-daemon path activates `at-spi2-registryd --use-gnome-session`
  successfully and AT-SPI trees appear.

### Headless Viewport and real client

```sh
VIEWPORT_LOG=debug "$VIEWPORT" --headless --width 1280 --height 720 &
# logs: viewport 0.13.0 on WAYLAND_DISPLAY=wayland-1 (smithay rewrite)
#       shell backend: webkitgtk, in a process of its own
export WAYLAND_DISPLAY=wayland-1
SOCK="$RUNTIME/viewport-wayland-1.sock"

GDK_BACKEND=wayland GTK_A11Y=atspi CUA_TEST_TITLE="Viewport CUA Test" \
  "$GTK_FIXTURE" &            # GTK4 window with button, text box, scroll area, slider

# source-shaped layout, as the shell would send it (debug build: `viewport msg`
# is trusted as the same executable; view id comes from view.query)
"$VIEWPORT" msg --socket "$SOCK" -t view.query --json
"$VIEWPORT" msg --socket "$SOCK" -t view.layout --id 1 \
  --x 40 --y 40 --width 480 --height 460
# logs: view 1: placed at 480x460+40+40; the page asked for Some(40),Some(40) from +0+0
```

### cua-driver daemon environment and calls

`CUA_DRIVER_RS_ENABLE_WAYLAND=1` must be in the daemon's environment. `DISPLAY`
is explicitly unset; `wtype` (nixpkgs#wtype 0.5) is on PATH because cua-driver
0.52.0 shells out to it for Wayland typing; libX11/libXi from nixpkgs are on
`LD_LIBRARY_PATH` for the release binary's X11 linkage (the X11 route is not
used).

```sh
env -u DISPLAY \
  WAYLAND_DISPLAY="$WAYLAND_DISPLAY" \
  XDG_RUNTIME_DIR="$RUNTIME" \
  DBUS_SESSION_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS" \
  XDG_DATA_DIRS="$XDG_DATA_DIRS" \
  ATSPI_DBUS_IMPLEMENTATION=dbus-daemon \
  CUA_DRIVER_RS_ENABLE_WAYLAND=1 CUA_TELEMETRY=0 DO_NOT_TRACK=1 \
  PATH="$WTYPE_DIR/bin:$PATH" \
  LD_LIBRARY_PATH="$LIBX11/lib:$LIBXI/lib:${LD_LIBRARY_PATH:-}" \
  "$CUA" serve --socket "$RUNTIME/cua.sock" --no-overlay &

"$CUA" call --socket "$RUNTIME/cua.sock" health_report '{}'
"$CUA" call --socket "$RUNTIME/cua.sock" get_window_state \
  '{"session":"cua-probe","pid":1730872,"window_id":4278190080,"tree_format":"elements"}'
```

Two cua-driver 0.52.0 API details that affected the harness and the matrix:

- `cua-driver call` is a one-shot transport connection. Snapshots and
  `element_token`s live in the session that published them; pass one `session`
  label consistently (`"cua-probe"` here). Without it a second `call` sees
  `stale_element_token` with `"current_snapshots": []`.
- `set_value` requires an explicit `pid` in addition to `element_token` in
  0.52.0 (the implementation calls `require_u32("pid")`, despite the schema
  note that the token carries it).

## Capability matrix

| Rung | Result | Observed driver result / code | Viewport-side fix or upstream gap |
| --- | --- | --- | --- |
| 1. Capability probe (`health_report` / `wayland_backend`) | **PASS** after fix | `wayland_backend` `pass`: `virtual-pointer=true, foreign-toplevel=true, screencopy=true, ext-image-copy=true, ext-output-source=true, wl_shm=true`; `overall: ok` | Fixed: `zwlr_virtual_pointer_manager_v1` was missing (`virtual-pointer=false`, `fail` before card 1) |
| 2. Window discovery (foreign-toplevel) | **PASS** | `list_windows` returns `window_id=4278190080`, `pid=1730872`, `480x460`; `x/y=0,0` | Viewport serves `zwlr_foreign_toplevel_manager_v1` + ext-list; cua-driver enriches pid/size from AT-SPI. Global `x/y` is not compositor-attested (AT-SPI on Wayland reports 0,0; actual layout was 40,40) |
| 3. Screenshot (screencopy tier) | **PASS** | `get_desktop_state` returns 1280x720 PNG; pixel (45,45) is window body, (0,0) is black | Viewport `zwlr_screencopy_manager_v1` v3 + `wl_shm` |
| 4. Per-toplevel capture (ext-image-copy source) | **EXPECTED GAP** | `screenshot_error.code = "surface_identity_unproven"`: `Wayland capture cannot prove pixels belong to window 4278190080: no compositor-attested window geometry is available` | Upstream cua-driver 0.52.0: per-window dispatcher only crops from Sway IPC / GNOME helper / KWin / Hyprland / niri; it never uses `ext-image-copy-capture-v1` toplevel sources even though Viewport advertises them (its `ext_screencopy.rs` notes per-window capture is a follow-up) |
| 5. Virtual-pointer click | **PASS** | `click` `{"scope":"desktop","x":123,"y":97}` → `route: global_input`, GTK logs `BUTTON_CLICKED 1` | Fixed by card 1: virtual-pointer global + handler through `process_input_event` (click-to-focus works) |
| 6. Virtual-pointer scroll | **PASS** | `scroll` `{"scope":"desktop","x":280,"y":243,"direction":"down","amount":3}` → `route: global_input`, `SCROLL_CHANGED` up to `68.9` | Same virtual-pointer path (`axis_source` + `axis_discrete`) |
| 7. Virtual-pointer drag | **PASS** | `drag` `{"scope":"desktop","from_x":80,"from_y":358,"to_x":360,"to_y":358,...}` → `route: global_input`, `SLIDER_CHANGED` up to `78.0` | Same virtual-pointer path (held motion + button) |
| 8. Virtual-keyboard type | **PASS** | `type_text` / `press_key` `scope:"desktop"` → `route: global_input`; GTK `ENTRY_CHANGED seedhello-cua`, `ENTRY_ACTIVATED seedhello-cua`; AT-SPI readback `'seedhello-cua'` | Viewport `virtual-keyboard-v1`; driver shells out to `wtype` (needed on daemon PATH). Focus came from the preceding virtual-pointer click |
| 9. AT-SPI background `do_action` on occluded window | **PASS** | `click` with `element_token` on a covered window → `route: accessibility`, `Clicked element [1]`; GTK `BUTTON_CLICKED 2` while occluder pixel is red | AT-SPI registry reachable; works while visually covered |
| 10. AT-SPI background `set_value` on occluded window | **PASS** | `set_value` → `effect: confirmed`, `read back 'occluded-value'`; fresh snapshot value `occluded-value` | Same; requires `pid` + `element_token` in 0.52.0 |
| 11. Window-scoped foreground pixel click | **EXPECTED GAP** | `{"code":"screenshot_context_missing","reason":"no_screenshot",...}` | Consequence of rung 4: window-local pixels need a window screenshot; upstream |
| 12. Window-scoped background click/type | **EXPECTED GAP** | `{"code":"background_unavailable","detail":"the requested target has no focus-free input backend; ..."}` | By design on native Wayland; no per-window raw input to an unfocused/occluded surface |
| 13. Window-scoped foreground `type_text` | **EXPECTED GAP** | `foreground_unavailable: no trusted Wayland compositor adapter can confirm exact target window 4278190080 for pid 1730872; no global keyboard input was sent` | Upstream: `with_target_foreground` only adapts niri/Sway/KWin/GNOME helper; generic wlroots (Viewport) is refused even though lower-level foreign-toplevel activate/confirm code exists |
| 14. `set_window_frame` | **EXPECTED GAP** | `set_window_frame: this Wayland compositor exposes no protocol that permits a client to set another top-level window's geometry` | Driver refuses on every Wayland session; Viewport's foreign-toplevel `set_rectangle` remains a deliberate no-op (layout belongs to the shell) |
| 15. Raw click through an occluder | **BLOCKED (as expected)** | Desktop click at covered `(123,97)` returns success but GTK `BUTTON_CLICKED` stays `[1, 2]`; occluder is on top (pixel `255,0,0,255`) | Wayland focus-bound raw input cannot target an occluded window; AT-SPI is the background route |

## Verbatim driver evidence

PIDs in the responses below are from the recorded run; every repro run starts
fresh processes with new PIDs.

### 1. Capability probe

Before the virtual-pointer fix (base tree, same session/a11y setup):

```json
{
  "hint": "Ensure xdg-desktop-portal and a desktop backend such as xdg-desktop-portal-gnome or xdg-desktop-portal-kde are running on the session bus, or run under XWayland.",
  "message": "No wlroots virtual-pointer advertised (foreign-toplevel=true, screencopy=true, ext-image-copy=true, ext-output-source=true, virtual-pointer=false, wl_shm=true) and the portal/libei RemoteDesktop backend is compiled in but not reachable on this session; clicks and key presses have no native Wayland input backend.",
  "name": "wayland_backend",
  "status": "fail"
}
```

After merging card 1 (`eb0a2eb1`), `cua-driver call health_report '{}'`
(`final-out/health_report.json`; `overall: "ok"`):

```json
{
  "checks": [
    {
      "message": "Wayland session: org.a11y.Bus reachable on the session bus; AT-SPI inspection will work.",
      "name": "ax_capability",
      "status": "pass"
    },
    {
      "message": "Wayland session: zwlr_screencopy_manager_v1 + wl_shm advertised; native output capture is functional.",
      "name": "screen_capture_capability",
      "status": "pass"
    },
    {
      "message": "All wlroots manager globals advertised (foreign-toplevel=true, screencopy=true, ext-image-copy=true, ext-output-source=true, virtual-pointer=true, wl_shm=true).",
      "name": "wayland_backend",
      "status": "pass"
    }
  ],
  "driver_version": "0.52.0",
  "overall": "ok",
  "platform": "linux",
  "schema_version": "1"
}
```

### 2. Window discovery

`cua-driver call list_windows '{}'` — pid and 480x460 size come from AT-SPI
enrichment of the foreign-toplevel record; `x/y` remain 0,0 even though the
window was laid out at 40,40 (AT-SPI on Wayland has no global position):

```json
{
  "windows": [
    {
      "app_name": "org.viewport.CuaTest",
      "bounds": {
        "height": 460,
        "width": 480,
        "x": 0,
        "y": 0
      },
      "height": 460,
      "is_on_screen": true,
      "pid": 1730872,
      "title": "Viewport CUA Test [org.viewport.CuaTest]",
      "width": 480,
      "window_id": 4278190080,
      "x": 0,
      "y": 0,
      "z_index": null
    }
  ]
}
```

### 3. Output screenshot (screencopy tier)

`cua-driver call get_desktop_state '{"screenshot_out_file":".../desktop.png"}'`:

```json
{
  "agent_overlay_capture": {
    "reason": "on Wayland the agent cursor is drawn by the compositor (layer-shell surface) into the same output the desktop capture reads, and the Driver cannot leave it out",
    "status": "not_excluded"
  },
  "capture_id": "capture_4441c29ecc914a128f80c131a6661632_0000000000000000",
  "display": "primary",
  "frame_scale": 1.0,
  "platform": "linux",
  "scale_factor": 1.0,
  "screen_height": 720,
  "screen_width": 1280,
  "screenshot_file_path": "/home/codebam/.hermes/profiles/fixer/cache/scratch/cua-harness/final-out/desktop.png",
  "screenshot_height": 720,
  "screenshot_mime_type": "image/png",
  "screenshot_width": 1280,
  "windows": [
    {
      "app_name": "org.viewport.CuaTest",
      "bounds": {
        "height": 460,
        "width": 480,
        "x": 0,
        "y": 0
      },
      "height": 460,
      "is_on_screen": true,
      "pid": 1730872,
      "title": "Viewport CUA Test [org.viewport.CuaTest]",
      "width": 480,
      "window_id": 4278190080,
      "x": 0,
      "y": 0,
      "z_index": null
    }
  ]
}
```

PNG decoded by the harness: 1280x720; `(0,0)=(0,0,0,255)` (black root),
`(45,45)=(246,245,244,255)` (window body placed at 40,40).

### 4. Per-toplevel capture (expected gap)

`cua-driver call get_window_state '{"session":"cua-probe","pid":1730872,"window_id":4278190080,"tree_format":"elements"}'`
returns the AT-SPI tree but no image:

```json
{
  "snapshot_id": "s00000001",
  "window_bounds": {
    "height": 460,
    "width": 480,
    "x": 0,
    "y": 0
  },
  "screenshot_error": {
    "code": "surface_identity_unproven",
    "reason": "surface_identity_unproven: Wayland capture cannot prove pixels belong to window 4278190080: no compositor-attested window geometry is available",
    "suggestion": "capture the full output explicitly, or retry on a compositor backend that supports identified per-window capture",
    "window_id": 4278190080
  },
  "window_title": "Viewport CUA Test [org.viewport.CuaTest]",
  "pid": 1730872,
  "window_id": 4278190080,
  "element_count": 6,
  "returned_element_count": 6
}
```

Elements were returned with usable tokens, but every `frame.x/y` is `0` under
GTK4 Wayland (e.g. `button` `{"h":34,"w":135,"x":0,"y":0}`). The harness knows
the fixture's real widget bounds because the fixture prints
`gtk_widget_compute_bounds()`; generic callers cannot get them from AT-SPI on
Wayland. This is the direct input to card 6's design: a Viewport-aware bridge
(trusted `view.query` rects from card 3, or a Viewport adapter) is what supplies
authoritative geometry.

### 5. Virtual-pointer click / scroll / drag

Desktop-scope calls go straight to `wayland::click_desktop` /
`scroll_desktop` / `drag_desktop`, which open a `zwlr_virtual_pointer_v1` on the
seat and send absolute motion + button/axis/frames.

```json
{
  "delivery": {
    "mode": "not_applicable"
  },
  "effect": "unverifiable",
  "hint": "The click was sent but nothing confirmed it. Read what changed before clicking again; a repeat can toggle or double-fire.",
  "route": "global_input",
  "summary": "Sent, effect not verified: Sent screen-absolute click at (123,97) (desktop scope)."
}
```

```json
{
  "delivery": {
    "mode": "not_applicable"
  },
  "effect": "unverifiable",
  "hint": "The scroll was sent but not confirmed. Check that the content moved before scrolling more. Send known next actions in one run_steps call with observe:{} (no separate read): it runs them in order, stops at the first failure and returns what changed.",
  "route": "global_input",
  "summary": "Scrolled desktop down × 3."
}
```

```json
{
  "delivery": {
    "mode": "not_applicable"
  },
  "effect": "unverifiable",
  "hint": "The drag was posted but no drop was confirmed. Read what changed before repeating. If nothing moved, start the press inside the item (pixels of the latest screenshot) or use a Move control or menu instead.",
  "route": "global_input",
  "summary": "Dragged on the desktop."
}
```

Observed client-side proof on the GTK fixture: `BUTTON_CLICKED 1`;
`SCROLL_CHANGED 23.0`, `45.9`, `68.9`; `SLIDER_CHANGED` values through `78.0`.
The pointer press also focused the window, which is why the following
desktop-scope keyboard input landed.

### 6. Virtual-keyboard typing

`type_text {"scope":"desktop","text":"hello-cua"}` and
`press_key {"scope":"desktop","key":"return"}` (0.52.0 routes both through
`wtype` in `wayland::type_into` / `press_into`):

```json
{
  "delivery": {
    "mode": "not_applicable"
  },
  "effect": "unverifiable",
  "hint": "The text was delivered but not read back. Read the field before typing again, or it may be duplicated.",
  "route": "global_input",
  "summary": "Typed text into the focused desktop application."
}
```

```json
{
  "delivery": {
    "mode": "not_applicable"
  },
  "effect": "unverifiable",
  "hint": "The key was sent but its effect is not confirmed. Read what changed before sending it again. Send known next actions in one run_steps call with observe:{} (no separate read): it runs them in order, stops at the first failure and returns what changed.",
  "route": "global_input",
  "summary": "Pressed desktop key 'return'."
}
```

Observed: `ENTRY_CHANGED seedh` … `ENTRY_CHANGED seedhello-cua`;
`ENTRY_ACTIVATED seedhello-cua`; fresh AT-SPI snapshot
(`window_state_after_type.json`, `s00000002`) has
`"value": "seedhello-cua"`.

### 7. AT-SPI background actions on an occluded window

The occluder is a second GTK window laid out at 1280x720 and raised with a
desktop click; screenshot pixel `(123,97)` becomes `(255,0,0,255)` (solid red
drawing area), proving the target is visually covered.

`click` with the covered window's element token:

```json
{
  "delivery": {
    "mode": "background"
  },
  "effect": "unverifiable",
  "hint": "The click was sent but nothing confirmed it. Read what changed before clicking again; a repeat can toggle or double-fire. Send known next actions in one run_steps call with observe:{} (no separate read): it runs them in order, stops at the first failure and returns what changed. Ready: run_steps({pid:1730872,window_id:4278190080,steps:[{click:{role,name}},{type_text:{text}}],observe:{}})",
  "next_call": {
    "arguments": {
      "pid": 1730872,
      "session": "cua-probe",
      "since": "latest",
      "window_id": 4278190080
    },
    "tool": "get_window_state"
  },
  "route": "accessibility",
  "summary": "Clicked element [1] (pid 1730872)."
}
```

Observer: `BUTTON_CLICKED 2` while the target stayed covered.

`set_value` on the covered window's text box:

```json
{
  "delivery": {
    "mode": "background"
  },
  "effect": "confirmed",
  "evidence": [
    {
      "kind": "value_readback"
    }
  ],
  "route": "accessibility",
  "summary": "Set value of element [2] to 'occluded-value' (path=ax); read back 'occluded-value'."
}
```

Observer: `ENTRY_CHANGED occluded-value`; a fresh snapshot
(`window_state_readback.json`, `s00000004`) reads
`"value": "occluded-value"`. A desktop-scope click at the same covered point
afterwards left `BUTTON_CLICKED` at `[1, 2]` — raw pointer input cannot reach a
covered window.

### 8. Refusals and upstream gaps (verbatim)

Window-scoped foreground pixel click (blocked by missing per-window
screenshot frame before the foreground adapter is even consulted):

```json
{
  "code": "screenshot_context_missing",
  "pid": 1730872,
  "reason": "no_screenshot",
  "window_id": 4278190080
}
```

Window-scoped background pixel click and background `type_text`:

```json
{
  "code": "background_unavailable",
  "detail": "the requested target has no focus-free input backend; the remaining input route can only deliver to the globally focused widget",
  "escalation": {
    "reason": "background input is unavailable on this surface; retry this action with delivery_mode:\"foreground\".",
    "recommended": "foreground"
  },
  "hint": "No background route for this action. Try an element action, invoke_menu, a shortcut or the browser tools first. Retry with delivery_mode:\"foreground\" only if the user allows the window to come forward. Otherwise report the step as blocked.",
  "next_call": {
    "arguments": {
      "pid": 1730872,
      "session": "cua-probe",
      "window_id": 4278190080
    },
    "tool": "get_window_state"
  },
  "suggestion": "Retry this action with delivery_mode:\"foreground\"."
}
```

Window-scoped foreground `type_text` (no adapter for generic wlroots):

```text
foreground_unavailable: no trusted Wayland compositor adapter can confirm exact target window 4278190080 for pid 1730872; no global keyboard input was sent
```

`set_window_frame` (driver refuses on any Wayland session):

```text
set_window_frame: this Wayland compositor exposes no protocol that permits a client to set another top-level window's geometry
```

## Viewport-side fixes and upstream work items

Viewport-side (done in this branch):

- `zwlr_virtual_pointer_manager_v1` v2, advertised to native clients only
  (`trusted_native`), events routed through the ordinary
  `process_input_event` seat path, synthetic events refused while locked —
  card 1 commit `eb0a2eb1`, included as this branch's base. Before it,
  `health_report.wayland_backend` failed with `virtual-pointer=false` and the
  pointer rungs could not be attempted. After it, all wlroots manager globals
  are advertised and click/scroll/drag work.
- No other Viewport change was needed: `zwlr_foreign_toplevel_manager_v1` v3,
  `zwlr_screencopy_manager_v1` v3, `ext-image-copy-capture-v1` (including
  toplevel sources), `wl_shm`, `virtual-keyboard-v1`, and the AT-SPI/D-Bus
  session path all behaved as required. `foreign_toplevel.rs`'s
  `set_rectangle` was not touched — layout stays the shell's decision.

cua-driver 0.52.0 upstream gaps (not forked here):

1. Per-toplevel capture never uses `ext-image-copy-capture-v1` with a
   foreign-toplevel source. The per-window dispatcher only knows Sway IPC, the
   GNOME Shell helper, KWin, Hyprland and niri; `wayland_window_crop()` falls
   through to `surface_identity_unproven: ... no compositor-attested window
   geometry is available`. A patch would pair
   `ext_foreign_toplevel_list_v1` handles with
   `ext_foreign_toplevel_image_capture_source_manager_v1` — Viewport already
   advertises both (`ToplevelCaptureSourceHandler` in
   `crates/viewport/src/handlers/capture.rs`, and `ext-image-capture-source-v1`
   with foreign-toplevel sources in `docs/protocols.md`). cua-driver's own
   module comment notes that its per-window source capture is a follow-up gated
   on `list_windows` migrating from `zwlr_foreign_toplevel_manager_v1` to the
   ext list so the handles line up.
2. Foreground window targeting is gated by `interaction::with_target_foreground`,
   which only adapts niri/Sway/KWin/GNOME. Its lower-level
   `wayland::activate_window_for_input_target` already knows how to activate a
   generic `zwlr_foreign_toplevel_handle_v1` and confirm `activated`, but the
   tool-layer foreground route never reaches it for generic wlroots
   compositors, so window-scoped foreground click/type refuses with
   `foreground_unavailable`. Desktop-scope actions (documented above) work.
3. Window-local pixel actions require a successful window screenshot frame;
   with rung 4 refused they fail earlier with `screenshot_context_missing`.
4. `set_value` requires `pid` even with `element_token`; `cua-driver call`
   snapshots are session-scoped (use a consistent `session` label).
5. AT-SPI on Wayland exposes widget frames with `x/y = 0` (GTK4 cannot know its
   global position), so even a captured window would need compositor-supplied
   geometry for window-local coordinates. Viewport's trusted `view.query` rect
   (card 3) plus `view.layout` is the natural source for a Viewport bridge.

## One-command repro

```sh
scripts/cua-driver-interop.sh
# optional: CUA_INTEROP_OUT=/tmp/cua-out scripts/cua-driver-interop.sh
```

The script re-execs itself inside `nix develop .#rust`, fetches/verifies
cua-driver 0.52.0, builds this checkout's `viewport` if needed, compiles the
GTK4 fixture, starts the private D-Bus + AT-SPI + headless Viewport session,
walks every rung above, writes the raw JSON/screenshots/logs to the output
directory, and prints the matrix summary. Exit status is 0 only when every
working rung succeeds and every expected gap returns its exact code.
