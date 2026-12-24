# Artery + Vein Parity Roadmap

Tracking 100% feature parity between **`artery`** (zero-Rust Blood compositor built on **`vein`**) on branch `blood` and **`viewport`** (Rust/Smithay compositor) on `origin/main`.

---

## Status Legend
- `[x]` Shipped & verified (`blood check --all-errors`, `blood build`, `blood test`)
- `[~]` In progress (active implementation / wiring)
- `[ ]` Planned

---

## Wave 0 — Core Compositor, DRM/KMS, Nested, Shell & Protocols (Shipped)
- [x] `vein` Wayland server library (zero-Rust Blood + thin C ABI shims for libwayland-server, DRM/GBM, libinput, libseat, xkbcommon, XWayland/libxcb, GLES3, Vulkan)
- [x] Core Wayland globals (`wl_compositor` v6, `wl_subcompositor`, `wl_shm`, `wl_seat` v9, `wl_data_device_manager`, `xdg_wm_base` v6, `zwlr_layer_shell_v1` v5, `ext_session_lock_v1`, `zwlr_screencopy_v1`, `ext_image_copy_capture_v1`, `wp_fractional_scale_v1`, `wp_viewporter`, `wp_presentation`, `wp_single_pixel_buffer_v1`, `wp_color_manager_v1`, `ext_background_effect_v1`, selection/clipboard/primary, virtual input, idle, security context)
- [x] Nested Wayland backend (`--nested`) + headless backend (`--headless`)
- [x] TTY auto-detect -> DRM/KMS + `libseat` + `libinput` + `xkbcommon` + VT switching (`Ctrl+Alt+F1..F12`)
- [x] Multi-monitor DRM/KMS double-buffered dumb FB scanout (`drmModePageFlip` + `SetCrtc` fallback) at max refresh rate (`2560x1440@240Hz`)
- [x] Out-of-process Chromium desktop shell (`artery_shell_chromium`) with CDP <-> IPC bridge, live HTML/JS wallpapers (`wallpaper_extensions`), status bar (`bar: "auto"`), and app launcher (`.desktop` scanner + icon resolution)
- [x] Full US XKB keymap export (`xkb_export_keymap_memfd` + `XKB_CONFIG_ROOT`)
- [x] Hardware cursor plane (`drmModeSetCursor` / `drmModeMoveCursor` with `DRM_CAP_CURSOR_WIDTH`/`HEIGHT` 256x256 on `amdgpu`)
- [x] XWayland spawn + XCB WM (`X11Wm`) + clipboard/selection bridge
- [x] Session D-Bus + XDG Desktop Portal (`ScreenCast`, `RemoteDesktop` fail-closed, `Settings`, `NotificationService`, `TrayWatcher`)

---

## Wave 1 — Live Desktop Fixes & Core Parity (`4519fc0b`, Shipped)
- [x] Mousewheel & touchpad scroll (`IN_POINTER_AXIS_WHEEL`/`FINGER`/`CONT`, client-filtered `axis_source` + `value120`/`discrete` + `axis` + `frame`, nested v5+ `wl_pointer` listener)
- [x] Screenshot selection (`slurp` / `imv`): `wl_output` resource ID -> `Space` output ID resolution, `configure_output` dedup, `Exclusive`/`OnDemand` keyboard focus, focus restore on client disconnect
- [x] `Mod4+Shift+q` / `Mod4+Shift+e` & stuck modifiers: deferred `view.close` (`pending_close_view_ids`), modifier reset on `DisableSeat`/`EnableSeat`, XKB-authoritative modifier state, case-insensitive ASCII chord matching
- [x] Per-monitor `wl_output` & `zxdg_output_v1` globals (`vein_wl_add_output_global`, `vein_wl_obj_output_id`) + output-offset `wlr-screencopy` regions
- [x] Monotonic `xdg_surface.configure` serials + `xdg_toplevel.configure_bounds` (v4+) + empty-commit tiled-size preservation
- [x] Live status bar telemetry (`status.update` every 2s: CPU, memory, load, net RX/TX, disk mounts, `wpctl` sink/mic volume + `status.refresh` / `status.volume`)
- [x] Alpha-blended window opacity (`artery_sys_blit_surface_alpha`), `xdg_popup` compositing + Escape/outside-click grab dismiss, proper layer-shell Z-order (`.Background`/`.Bottom` under views, `.Top`/`.Overlay` above views)
- [x] Full keybind `Action` dispatch (`Volume`, `Brightness`, `Mode`, `Appearance`, `Blank`, `LockBlank`, `GameMode`, `Background`, `Focus`, `MagnifyStep`) + `XF86Audio*`/`XF86MonBrightness*` defaults
- [x] Live 30fps PipeWire ScreenCast SHM frame pump + release-build primary-output fallback + `org.freedesktop.impl.portal.Screenshot` PNG handler

---

## Wave 2 — Chromium/XWayland Resize, Fast SHM, GPU/DMA-BUF Scanout, Cursor Images, Hardware Controls & Alternate Shells (Shipped)
- [x] **Zero-waste `wl_shm` copy**: query exact `height * stride` via `vein_wl_shm_buffer_size` instead of allocating 128 MiB per commit
- [x] **Chromium / Electron / Firefox resize fixes**:
  - [x] Enforce `SERVER_SIDE` decorations (`zxdg_toplevel_decoration_v1` & `org_kde_kwin_server_decoration`) to eliminate CSD shadow margins
  - [x] XWayland `X11Wm.configure_window` (`XConfigureWindow`) in `sync_view_configures` + `X11Wm.close_window` (`WM_DELETE_WINDOW`) on close
  - [x] `wp_viewport` (`set_source`/`set_destination`) + `wl_surface.set_buffer_scale` scaled C blitter (`artery_sys_blit_surface_scaled`) + `wp_single_pixel_buffer_v1` solid rect compositing
  - [x] `xdg_toplevel.move` / `xdg_toplevel.resize` interactive grab requests + immediate configure replies on fullscreen/maximize/minimize requests + `Mod4+Left/Right` interactive drag move/resize + mouse button bindings
- [x] **EGL/GBM/GLES3 GPU scanout & real `zwp_linux_dmabuf_v1`**:
  - [x] Scanout-capable `gbm_bo` + `EGLImageKHR` GLES3 FBOs + `drmModeAddFB2WithModifiers` + `drmModePageFlip` with GPU rounded corners
  - [x] `eglQueryDmaBufFormatsEXT` / `ModifiersEXT` + real `zwp_linux_dmabuf_feedback_v1` (sealed memfd 16-byte format table + `main_device` `dev_t` + tranches)
  - [x] Client DMA-BUF buffer import (`vein_gles_import_dmabuf`) for hardware-accelerated Chromium, Firefox, Ghostty, Electron, games, and XWayland (`glamor`)
  - [x] Automatic dumb-buffer fallback when GBM/EGL is unavailable
- [x] **Real hardware cursor images**: `vein_drm_set_cursor_image` (`drmModeSetCursor2`), `wl_pointer.set_cursor` surface upload, and `wp_cursor_shape_v1` reset
- [x] **Hardware output controls**: VRR (`vein_drm_set_vrr`), HDR10/BT.2020 (`vein_drm_set_hdr_metadata`), gamma LUT / night-light (`zwlr_gamma_control_v1` + `output.gamma`), output power (`zwlr_output_power_v1` / DPMS)
- [x] **Input extensions**: `zwp_relative_pointer_v1` motion, `zwp_pointer_gestures_v1` (swipe/pinch/hold), `wp_pointer_warp_v1` / `cursor.warp`, live `libinput` config push (`input.config`)
- [x] **Alternate shell backends**: wired full CLI + IPC + runtime loops for `artery_shell_gtk`, `artery_shell_cef`, and `artery_shell_servoshell`

---

## Wave 3 — Final 100% Parity Polish & Verification (In Progress)
- [~] **GPU readback for screencopy/screenshots/ScreenCast + GPU backdrop blur**: read back active GPU scanout FBO (`gles.read_pixels`) into `rt.framebuffer` when capturing (`grim`, ScreenCast, portal Screenshot) so GPU/DMA-BUF apps capture cleanly; wire `vein_gles_blur_region` + window borders/clip rects in GPU & software render paths
- [~] **Damage tracking, vblank event loop & presentation feedback**: register DRM fd in `EventLoop`, handle `DRM_MODE_PAGE_FLIP_EVENT`, emit `wp_presentation_feedback.presented` timestamps, wire `wp_fifo_v1` / `wp_tearing_control_v1`
- [~] **DRM hotplug (`udev`), output modesetting & revert timer**: wire `vein.backend.UdevMonitor` in `EventLoop` for live monitor connect/disconnect, runtime `output.mode`/`scale`/`transform`/`position` + revert timer
- [~] **DRM leasing (`wp_drm_lease_v1`), Touch, Tablet v2, Drag-and-Drop (`wl_data_device` DnD) & IME (`text-input-v3` <-> `input-method-v2`)**: complete remaining Wayland protocol forwarding & libinput touch/tablet dispatch
- [ ] **Full parity verification**: `blood check --all-errors`, `blood build`, `blood test`, `nix build --no-link` across all binaries & shells
