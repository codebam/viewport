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

## Wave 3 — Final 100% Parity Polish & Verification (Shipped)
- [x] **GPU readback for screencopy/screenshots/ScreenCast + borders**: read back active GPU scanout FBO (`readback_gpu_outputs_to_fb` via `gles.read_pixels` + `artery_sys_rgba_to_bgra_region`) into `rt.framebuffer` for `grim`, PipeWire ScreenCast, and portal Screenshot with private-window redaction and automatic software fallback; added `artery_sys_draw_border_alpha`
- [x] **Vblank event loop & presentation feedback**: registered DRM fd in `EventLoop`, wired `poll_drm_flips`, and flushed `wp_presentation_feedback.presented` timestamps on DRM scanout (`PresentationState.present_all_for_output`)
- [x] **DRM hotplug (`udev`) & live output management**: registered `UdevMonitor.open("drm")` in `EventLoop`, wired `poll_drm_hotplug` + `zwlr_output_configuration_v1` (`wlr-randr`/`kanshi`) `apply_wlr_output_configs`
- [x] **DRM leasing (`wp_drm_lease_v1`), Touch, Tablet v2, Drag-and-Drop & IME**: wired `create_vr_lease_for_non_desktop`, `wl_touch` (`DOWN`/`UP`/`MOTION`/`FRAME`/`CANCEL`), `zwp_tablet_tool_v2` (`motion`/`tip`/`button`), `wl_data_device` DnD (`dnd_motion`/`dnd_drop`/`dnd_cancel`), and `text-input-v3` <-> `input-method-v2` bridging
- [x] **Full parity verification**: `blood check --all-errors`, `blood build`, `blood test` (`211/211`), and `nix build --no-link` passing cleanly
- [x] **AMD/DRM GPU scanout & DMA-BUF feedback hotfix**: linear single-plane scanout BOs (`DRM_FORMAT_MOD_LINEAR` / `GBM_BO_USE_LINEAR`, fixes horizontal scanout lines on `amdgpu`), populated `compositor.dmabuf.feedback` (`DmabufFeedback.build_default` + `encode_format_table` + v1-v3 format/modifier bind events, fixes client launch), opaque DMA-BUF alpha override, and inactive-CRTC cursor guard

---

## Wave 4 — Primary Vulkan DRM Scanout & Shell/Presentation Polish (Shipped)
- [x] **Primary Vulkan 1.3 DRM/KMS scanout (`vein.render.VulkanRenderer`)**:
  - [x] GBM linear scanout BO allocation + `VK_EXT_external_memory_dma_buf` / `VK_EXT_image_drm_format_modifier` image import (`vein_vk_create_scanout_target`) + `drmModeAddFB2WithModifiers` + `drmModePageFlip` with per-CRTC `flip_pending` guard
  - [x] Native BGRA (`VK_FORMAT_B8G8R8A8_UNORM`) render passes & pipelines for zero-copy `XRGB8888`/`ARGB8888` scanout without channel swizzle
  - [x] Vulkan DMA-BUF format/modifier enumeration (`vein_vk_query_dmabuf_formats` -> `zwp_linux_dmabuf_v1` v5 feedback) + client DMA-BUF & SHM texture upload (`vein_vk_import_dmabuf` / `vein_vk_upload_shm` with forced opaque alpha on `XRGB8888`/`XBGR8888`)
  - [x] Vulkan scanout readback (`readback_gpu_outputs_to_fb` via `vk.read_pixels` with BGRA->RGBA swizzle) for `grim`, PipeWire ScreenCast, and portal Screenshot
  - [x] Seamless fallback chain: **Vulkan 1.3 -> EGL/GBM/GLES3 -> dumb-buffer software scanout**
- [x] **Shell & `wp_presentation` polish**:
  - [x] Kept `rt.evdev_mods` authoritative for `Mod4` bar & `Mod4+d` overlay (`poll_drm` + seat-switch reset), fixed post-`vp_dst` `max_w`/`max_h` cropping on GPU, zero-swizzle `GL_BGRA_EXT` SHM upload fast path
  - [x] Emitted `wp_presentation.clock_id(CLOCK_MONOTONIC)` on bind + unified per-client `sync_output` + monotonic sequence completion across `present_drm` and `poll_drm_flips`
- [x] **Multi-monitor workspace, scrolling clip, XWayland input, lockscreen & screenshot fixes**:
  - [x] `view.layout` restores `visible = true` when switching back to a workspace (matching `origin/main`)
  - [x] Enforced `v.clip` rect cropping across Vulkan, GLES3, software compositing, and pointer hit-testing (hides scrolled windows crossing monitor boundaries)
  - [x] Fixed `send_wl_output_info_scaled` & `send_xdg_output_info_scaled` to resolve real per-output geometry by `wl_obj_output_id` so XWayland windows on secondary monitors (`DP-3` / `+2560+0`) receive clicks, plus X11 `set_focus` on click
  - [x] Wired built-in shell lockscreen rendering (`rt.shell_surface_id` in Vulkan/GLES3/software once `session.lock.drawn` lands), `session.lock` broadcast on keybind/idle lock, exclusive keyboard/pointer routing to the shell while locked, and unblanking on real hardware input
  - [x] Fixed `slurp` / screenshot, Ghostty scrolling crop, Discord clipboard storm & `shell.overlay` rects: gated `vein_wl_post_event` on protocol `since` version, tracked per-`wl_pointer` `entered_pointers` (guarantees `ENTER` before `MOTION`/`BUTTON` after buffer commit), deduplicated XWayland/Wayland clipboard fanout (eliminates `wl_data_offer` socket overflow `EPIPE` in Discord), single-pass `wp_viewport` + crop UV math (eliminates terminal stretching), and parsed exact `shell.overlay` `rects` (eliminates hardcoded 640x640 launcher wallpaper cutout)
  - [x] Fixed Firefox pointer offset (`xdg_surface.geometry` origin + cursor hotspot offset), recursive `wl_subsurface` monitor clip propagation, `imv -f` fullscreen broadcast, and `SelectionState` self-echo clipboard loop
  - [x] Real kernel `wp_linux_drm_syncobj_v1` (`drmSyncobjFDToHandle` / `drmSyncobjTimelineWait` / `drmSyncobjTimelineSignal` / `drmSyncobjDestroy`), synchronous `zwp_linux_dmabuf_feedback_v1` in C (`vein_wl_set_dmabuf_feedback`), Vulkan DMA-BUF `VK_QUEUE_FAMILY_EXTERNAL` acquire/layout transition barrier, and DMA-BUF/syncobj FD leak cleanup (fixes Discord redraw stall & Obsidian blank/frozen startup)
  - [x] Fixed Chrome/Wayland/XWayland popups (parent-relative output unconstrain, `xdg_popup.reposition` geometry + `xdg_surface.configure`, nested popup chain + `xdg_surface.geometry` offset, XWayland `override_redirect` `XCB_MAP_NOTIFY`/`XCB_CONFIGURE_NOTIFY` rendering & hit-testing, popup pointer routing + outside-click dismissal) and floating window interactive move/resize (`layout.move.delta` / `layout.resize.delta` / `canvas.pan.delta` / `layout.drag.end` shell IPC, `evdev_mods` `Mod4` drag detection, and preserved XWayland floating state)
  - [x] Fixed high-load compositor freeze & `wl_abort` crash: destroyed `wl_callback` after `done` (`flush_frame_callbacks`) and `wp_image_description_info_v1` after `done` (eliminates 32k `g_objs` slot exhaustion), made `alloc_obj_slot` O(1) cursor-ring with 65536 slots, and guarded `vein_wl_dispatcher` / `on_global_bind` so slot exhaustion never triggers `wl_abort`
  - [x] Fixed Firefox `Broken pipe` crash (`org_kde_kwin_server_decoration.request_mode` now honors requested `CLIENT`/`SERVER` mode instead of triggering GTK3's 100k/sec `mode(2)` <-> `request_mode(1)` loop) and application menu icons (`artery_sys_scan_desktop_apps` base64-encodes PNG/SVG icons as `data:` URLs accepted by `safeImageUrl`, with 512 KB `launcher.list` buffer)
  - [x] Fixed null-object event marshalling crash (`vein_wl_post_event` parses event signatures and skips events whose non-nullable `o` target is destroyed or belongs to another client, plus cleared `pointer_wl_surface`/`focused_wl_surface`/`entered_pointers` on `wl_surface` destroy — eliminates `error marshalling arguments for leave (signature uo): null value passed for arg 1` disconnecting Firefox)
  - [x] Fixed secondary-monitor (`DP-3` / `+2560+0`) XWayland input (`zxdg_output_v1` v3 now emits `wl_output.done` so XWayland extends `Screen 0` to `5120x1440`)
  - [x] Fixed game cursor grab (`zwp_pointer_constraints_v1` lock & confinement + `zwp_relative_pointer_v1` relative-only motion while locked + locked button routing + focus-loss unlock / persistent re-lock + `wp_pointer_warp_v1` cursor warp + `InputExtState` destroy/disconnect cleanup) and game fullscreen requests (Wayland `xdg_toplevel.set_fullscreen` + XWayland `_NET_WM_STATE_FULLSCREEN` via shell IPC `shell.command` `window.fullscreen.set`, `FULLSCREEN`/`MAXIMIZED` `xdg_toplevel.configure` states with full output size, and bidirectional `Mod4+f` sync back to Wayland/X11 clients)
  - [x] Fixed Wayland clipboard copy/paste (Firefox & Ghostty: `answer_offer_receive` no longer intercepts/closes `SelectionState` `wl_data_offer.receive` FDs, `focus_wl_surface` sends current clipboard/primary offers on `wl_keyboard.enter`, removed cross-client `set_selection` serial drops and Wayland self-offer skips), `Mod4` / `Mod4+d` focus (`shell.overlay` no longer steals focus on `Mod4` auto-bar or breaks pointer lock; `"shell.focus"` explicitly focuses `rt.shell_surface_id` and clears X11 focus), and exit crashes (ignored `SIGPIPE`, restored DRM CRTC state before `rm_fb`/`vk.destroy()`, suppressed teardown events in `vein_wl_display_destroy`, fixed `wm_fd` double-close & blocking `waitpid` in `XwaylandProcess.terminate`)
  - [x] Fixed XDG Desktop Portal ScreenCast & WebRTC screen sharing (`GetAll` now advertises `AvailableCursorModes=3` so `xdg-desktop-portal` stops aborting sessions, implemented `Session.Close`, `Request.Close`, and `Inhibit` with `(u)` `CreateMonitor` reply, set `XDG_SESSION_TYPE=wayland` + exported `WAYLAND_DISPLAY DISPLAY XDG_CURRENT_DESKTOP XDG_SESSION_TYPE` after XWayland startup so WebRTC uses PipeWire/Portal instead of black X11 capture, fixed Firefox `xdg_popup` dropdown keyboard-focus stealing, wired interactive `screencast.pick` / `screencast.pick.done` monitor & window chooser steered via `↑↓`/`Enter`/`Esc`, upgraded PipeWire `SPA_PARAM_Buffers` to cross-process `SPA_DATA_MemFd` with explicit buffer size/stride + variable framerate, and added per-monitor/per-window row-cropped frame capture in `push_screencast_frames` & `artery_pw_video_push_shm`)
  - [x] Eliminated ScreenCast cursor lag: persistent `VK_MEMORY_PROPERTY_HOST_CACHED_BIT` readback staging buffer in `vein_vulkan.c` (replaces per-frame uncached WC BAR VRAM reads on RADV) + zero-swizzle `vein_vk_read_pixels_bgra` single-monitor/window sub-rect fast path into reusable `cast_buf` in `push_screencast_frames`
