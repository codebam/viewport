// SPDX-License-Identifier: GPL-3.0-or-later
//
// Runtime configuration (`config.*`) and shell extension (`extensions.*`) IPC
// handlers, plus `config.save` overlay persistence.

use viewport_ipc::{Event, Request};

use crate::settings::SettingKey;
use crate::state::ViewportState;

use super::reject;

/// Write `val` into `slot` when present and record that a field changed.
fn set_opt<T>(slot: &mut Option<T>, val: Option<T>, changed: &mut bool) {
    if let Some(v) = val {
        *slot = Some(v);
        *changed = true;
    }
}

/// Validate, resolve and sort a `config.layout_extensions` list.
///
/// The same rules the config file enforces, which the socket path used to
/// skip entirely: a name that is not one, a built-in being replaced, and — the
/// one that matters — a remote URL, which the file path refuses with "only
/// local script paths are accepted". Resolved beside the config file so the
/// `file://` the shell receives is the same encoding both paths produce.
///
/// Duplicate names are refused as a whole message rather than sorted beside
/// each other: the shell was sent duplicates while `saved_layout_extensions`
/// silently collapsed them into a map, so what ran and what was saved
/// disagreed.
fn resolve_layout_extensions(
    extensions: &[viewport_ipc::event::LayoutExtension],
    config_path: &std::path::Path,
) -> Result<Vec<viewport_ipc::event::LayoutExtension>, String> {
    let mut resolved = Vec::with_capacity(extensions.len());
    let mut seen = std::collections::BTreeSet::new();
    for extension in extensions {
        if !crate::config::layout_extension_name_allowed(&extension.name) {
            return Err(format!(
                "invalid layout extension name {:?}",
                extension.name
            ));
        }
        if crate::config::BUILTIN_LAYOUTS.contains(&extension.name.as_str()) {
            return Err(format!(
                "layout extension {:?} cannot replace a built-in layout",
                extension.name
            ));
        }
        if !seen.insert(extension.name.as_str()) {
            return Err(format!(
                "duplicate layout extension name {:?}",
                extension.name
            ));
        }
        // The resolved URL is what is stored, not the value the message
        // carried: a bare relative path is not an encoding the shell can load
        // (a script.src resolves against the page, not the config directory),
        // and `config.save` would write the raw value into the overlay for
        // every restart after that to fail the same way.
        let url = crate::config::layout_extension_path(&extension.url, config_path)
            .map_err(|e| format!("layout extension {:?}: {e}", extension.name))?;
        resolved.push(viewport_ipc::event::LayoutExtension {
            name: extension.name.clone(),
            url,
        });
    }
    resolved.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(resolved)
}

pub(super) fn apply_config(
    state: &mut ViewportState,
    request: Request,
) -> Result<(), Box<Request>> {
    match request {
        Request::ConfigGaps {
            inner,
            outer,
            smart,
        } => {
            // Only the fields given change; the others keep whatever they are.
            // This is how a keybinding on `inner` does not clobber an `outer`
            // set from the config file or an earlier IPC call.
            //
            // The whole message is validated before anything is changed, so a
            // refusal leaves every field alone — the shape ConfigWallpaper
            // already takes. Validating and applying field by field left the
            // valid half applied whenever a later field was refused, and the
            // shell and the compositor diverged from that point on.
            if let Some(v) = inner {
                // `-1` is refused; so is a gap wider than the layout bound
                // outputs and frames are held to — `1 << 20`, the same
                // ceiling `layout_coord_ok` enforces. Stored unbounded, a
                // gap near `i32::MAX` reaches every sum built on the
                // usable area.
                if !(0..=1 << 20).contains(&v) {
                    reject(state, "config.gaps", &format!("inner {v}"));
                    return Ok(());
                }
            }
            if let Some(v) = outer {
                if !(0..=1 << 20).contains(&v) {
                    reject(state, "config.gaps", &format!("outer {v}"));
                    return Ok(());
                }
            }
            let current = state
                .config
                .gaps
                .get_or_insert_with(viewport_ipc::event::Gaps::default);
            let mut changed = false;
            set_opt(&mut current.inner, inner, &mut changed);
            set_opt(&mut current.outer, outer, &mut changed);
            set_opt(&mut current.smart, smart, &mut changed);
            if changed {
                // The shell only reads the gaps through the CSS custom
                // properties a Config event carries, so changing the value is
                // a matter of updating the compositor's copy and re-announcing
                // it — the same path a config-file reload takes, without the
                // disk write.
                state.settings_touched.insert(SettingKey::Gaps);
                state.needs_render = true;
                state.notify_config();
            }
        }

        Request::ConfigBorder {
            radius,
            width,
            smart,
            animated,
        } => {
            // Validated as a whole before anything changes, like ConfigGaps
            // above: a refused message must not leave its valid half applied.
            if let Some(v) = radius {
                if !(0..=1 << 20).contains(&v) {
                    reject(state, "config.border", &format!("radius {v}"));
                    return Ok(());
                }
            }
            if let Some(v) = width {
                if !(0..=1 << 20).contains(&v) {
                    reject(state, "config.border", &format!("width {v}"));
                    return Ok(());
                }
            }
            let current = state
                .config
                .border
                .get_or_insert_with(viewport_ipc::event::Border::default);
            let mut changed = false;
            set_opt(&mut current.radius, radius, &mut changed);
            set_opt(&mut current.width, width, &mut changed);
            set_opt(&mut current.smart, smart, &mut changed);
            set_opt(&mut current.animated, animated, &mut changed);
            if changed {
                // Both sides of the desktop read this one: the shell rounds
                // the frame it draws from the Config event, and the renderer
                // crops the client to the same corner out of `state.config`.
                // So a redraw is not a courtesy here — without it the windows
                // keep the corners they were last cropped to.
                state.settings_touched.insert(SettingKey::Border);
                state.needs_render = true;
                state.notify_config();
            }
        }

        Request::ConfigWallpaper { path, mode } => {
            // Resolved before anything is changed, so a message naming a
            // picture that is not there and a mode that is leaves neither
            // half applied — a wallpaper cycler pointed at a directory that
            // has been moved should not also lose the mode it was using.
            let url = match path.as_deref() {
                // The empty string is "take it away", which is the only way
                // back to the shell's own background.
                Some(path) if path.trim().is_empty() => Some(None),
                Some(path) => match crate::config::wallpaper_value(path, "config.wallpaper") {
                    Ok(url) => Some(Some(url)),
                    Err(e) => {
                        // Detailed in the log, generic to the sender: the
                        // resolved path is an existence oracle for a page
                        // that names paths it cannot otherwise read.
                        tracing::warn!("config.wallpaper: {e:#}");
                        reject(state, "config.wallpaper", "the wallpaper could not be set");
                        return Ok(());
                    }
                },
                None => None,
            };
            let mode = match mode.as_deref() {
                Some(mode) => match crate::config::parse_wallpaper_mode(mode) {
                    Ok(mode) => Some(mode),
                    Err(e) => {
                        // The mode error names the modes the compositor
                        // knows; unlike a path it is not a filesystem
                        // oracle, so the sender keeps the useful message.
                        reject(state, "config.wallpaper", &e.to_string());
                        return Ok(());
                    }
                },
                None => None,
            };

            let mut changed = false;
            if let Some(url) = url {
                state.config.wallpaper = url;
                state.settings_touched.insert(SettingKey::Wallpaper);
                changed = true;
            }
            if let Some(mode) = mode {
                state.config.wallpaper_mode = Some(mode);
                state.settings_touched.insert(SettingKey::WallpaperMode);
                changed = true;
            }
            if changed {
                // The shell paints the desktop background, so the picture
                // arrives the same way the gaps do: the compositor's copy of
                // the config, re-announced. Nothing here draws it, which is
                // why there is no `needs_render` — the page repaints itself
                // and the frame that follows is the shell's.
                state.notify_config();
            }
        }

        Request::ConfigWallpaperOptions { options } => {
            // A passthrough: the compositor never reads the object, the
            // extension does. The settings panel draws the extension's own
            // option schema and writes the values back here, the same path the
            // picture uses; the shell re-applies the extension with them.
            state.config.wallpaper_options = options;
            state.settings_touched.insert(SettingKey::WallpaperOptions);
            state.notify_config();
        }

        Request::ConfigDarkMode { enabled } => {
            // Absent toggles, on the same terms as `output.hdr`: that is what
            // the `appearance toggle` keybinding wants, and a panel drawing a
            // switch sends the state it wants so that two clicks in a row do
            // not land on whichever value the desk happened to be on.
            //
            // Read back off `appearance` rather than off `state.dark_mode`,
            // because the portal is where the answer actually lives: a client
            // that set the scheme over the bus moved it, and toggling from a
            // stale copy would flip to the value it already has.
            let want = enabled.unwrap_or_else(|| !state.appearance.is_dark());
            state.dark_mode = want;
            state.appearance.set_dark(want);
            // The shell has to be able to draw the switch in the position it
            // is really in, which means the config event has to carry it. Sent
            // even when nothing changed: a panel that asked for the value it
            // already had is a panel waiting for an answer, and silence is
            // indistinguishable from a message that was dropped.
            state.config.dark_mode = want;
            state.settings_touched.insert(SettingKey::DarkMode);
            state.notify_config();
        }

        Request::ConfigGameMode { enabled } => {
            // Absent toggles, like config.dark_mode: the keybinding wants a
            // flip, a panel switch sends the state it wants. The shell does the
            // work (animations, bar, wallpaper); the compositor only carries the
            // flag, so there is nothing to render here.
            let want = enabled.unwrap_or(!state.config.game_mode);
            state.config.game_mode = want;
            state.settings_touched.insert(SettingKey::GameMode);
            state.notify_config();
        }

        Request::ConfigCursor {
            hide_after_ms,
            hide_on_key_press,
            hide_on_touch,
            theme,
            size,
            follow_mouse,
            follow_mouse_threshold,
            follow_mouse_shrink,
            no_warps,
            warp_on_change_workspace,
        } => {
            // Validated as a whole before anything changes, like ConfigGaps:
            // a negative deadline, a zero size or a negative threshold takes
            // the whole message with it.
            if let Some(v) = warp_on_change_workspace {
                if v > 2 {
                    reject(
                        state,
                        "config.cursor",
                        &format!("warp_on_change_workspace {v}"),
                    );
                    return Ok(());
                }
            }
            if let Some(v) = hide_after_ms {
                if v < 0 {
                    reject(state, "config.cursor", &format!("hide_after_ms {v}"));
                    return Ok(());
                }
            }
            // `size == 0` alone let `u32::MAX` through: stored, persisted by
            // `config.save`, and later cast `size as i32` at the portal,
            // wrapping negative — besides driving an unbounded icon load.
            // A cursor is never larger than a legible glyph, so the range
            // is closed at 1024.
            if let Some(v) = size {
                if v == 0 || v > 1024 {
                    reject(state, "config.cursor", &format!("size {v}"));
                    return Ok(());
                }
            }
            if let Some(v) = follow_mouse_threshold {
                if !(v.is_finite() && v >= 0.0) {
                    reject(
                        state,
                        "config.cursor",
                        &format!("follow_mouse_threshold {v}"),
                    );
                    return Ok(());
                }
            }
            // The shrink refuses a negative or non-finite value for the same
            // reason: an inset measured inwards cannot be negative, and NaN
            // would bypass `< 0.0` and poison later hover bounds checks.
            if let Some(v) = follow_mouse_shrink {
                if !(v.is_finite() && v >= 0.0) {
                    reject(state, "config.cursor", &format!("follow_mouse_shrink {v}"));
                    return Ok(());
                }
            }
            // A bare message toggles the deadline, on the same terms as
            // `config.dark_mode` — a keybinding wants to flip a switch without
            // knowing the number. On becomes never-hide (0) and off becomes
            // the shipped 2000ms. A message naming any other field leaves the
            // deadline alone, which is the panel's case.
            let hide_after_ms = match hide_after_ms {
                Some(v) => Some(v),
                None if hide_on_key_press.is_none()
                    && hide_on_touch.is_none()
                    && theme.is_none()
                    && size.is_none()
                    && follow_mouse.is_none()
                    && follow_mouse_threshold.is_none()
                    && follow_mouse_shrink.is_none()
                    && no_warps.is_none()
                    && warp_on_change_workspace.is_none() =>
                {
                    Some(if state.cursor_hide.after().is_some() {
                        0
                    } else {
                        2000
                    })
                }
                None => None,
            };
            let mut changed = false;
            let mut needs_render = false;
            // The compositor-side half first, before the Config copy is
            // borrowed below: the theme reloads its images, which is a full
            // borrow of the state. Both leave their own damage behind.
            if theme.is_some() || size.is_some() {
                let theme = theme
                    .clone()
                    .unwrap_or_else(|| state.cursor_theme.name().to_owned());
                let size = size.unwrap_or_else(|| state.cursor_theme.size());
                state.apply_cursor_theme(theme, size, state.cursor_theme.hyprcursor_enabled());
                changed = true;
            }
            if let Some(on) = follow_mouse {
                // The threshold resets when the feature is toggled, so the
                // first motion after enabling does not have to re-cross the
                // old distance — the same rule the reload path follows.
                if state.follow_mouse != on {
                    state.follow_mouse = on;
                    state.follow_mouse_pos = None;
                    changed = true;
                }
            }
            if let Some(v) = follow_mouse_threshold {
                if state.follow_mouse_threshold != v {
                    state.follow_mouse_threshold = v;
                    changed = true;
                }
            }
            // Same shape as the threshold: no reset of its own, the change
            // just takes effect on the next motion. It only ever makes the
            // hover test stricter or looser, and the pointer is where it is.
            if let Some(v) = follow_mouse_shrink {
                if state.follow_mouse_shrink != v {
                    state.follow_mouse_shrink = v;
                    changed = true;
                }
            }
            // The warp policy takes effect on the next switch, so a mid-session
            // change needs no reset of its own — there is no armed warp to
            // clear, only the policy the next `workspace.list` reads.
            if let Some(on) = no_warps {
                if state.no_warps != on {
                    state.no_warps = on;
                    changed = true;
                }
            }
            if let Some(v) = warp_on_change_workspace {
                if state.warp_on_change_workspace != v {
                    state.warp_on_change_workspace = v;
                    changed = true;
                }
            }
            let current = state
                .config
                .cursor
                .get_or_insert_with(viewport_ipc::event::Cursor::default);
            if let Some(v) = hide_after_ms {
                // `set_after_ms` returns whether a hidden cursor had to be
                // drawn again — the deadline that hid it is gone, so nothing
                // else would. That is damage the caller must paint.
                needs_render |= state.cursor_hide.set_after_ms(Some(v));
                current.hide_after_ms = Some(v);
                changed = true;
            }
            if let Some(on) = hide_on_key_press {
                needs_render |= state.cursor_hide.set_on_key_press(on);
                current.hide_on_key_press = Some(on);
                changed = true;
            }
            if let Some(on) = hide_on_touch {
                needs_render |= state.cursor_hide.set_on_touch(on);
                current.hide_on_touch = Some(on);
                changed = true;
            }
            if let Some(v) = theme {
                current.theme = Some(v);
            }
            if let Some(v) = size {
                current.size = Some(v);
            }
            if let Some(on) = follow_mouse {
                current.follow_mouse = Some(on);
            }
            if let Some(v) = follow_mouse_threshold {
                current.follow_mouse_threshold = Some(v);
            }
            if let Some(v) = follow_mouse_shrink {
                current.follow_mouse_shrink = Some(v);
            }
            if let Some(on) = no_warps {
                current.no_warps = Some(on);
            }
            if let Some(v) = warp_on_change_workspace {
                current.warp_on_change_workspace = Some(v);
            }
            if changed {
                // The shell draws nothing from this — the cursor is the
                // compositor's — but the Config event carries it so the panel
                // shows the switch where it really is and `config.save` writes
                // what is on screen. Arming starts a countdown that was off;
                // turning it off leaves an armed timer that fires once into
                // nothing, which is what the reload path already does.
                state.settings_touched.insert(SettingKey::Cursor);
                if needs_render {
                    state.needs_render = true;
                }
                state.notify_config();
                state.arm_cursor_hide();
            }
        }

        Request::ConfigMotion {
            enabled,
            duration,
            slow,
            ease,
        } => {
            // Validated as a whole before anything changes, like ConfigGaps:
            // a negative or non-finite pace takes the whole message with it.
            for (name, value) in [("duration", duration), ("slow", slow)] {
                if let Some(v) = value {
                    if !(v.is_finite() && v >= 0.0)
                        || std::time::Duration::try_from_secs_f64(v / 1000.0).is_err()
                    {
                        reject(state, "config.motion", &format!("{name} {v}"));
                        return Ok(());
                    }
                }
            }
            let current = state
                .config
                .motion
                .get_or_insert_with(viewport_ipc::event::Motion::default);
            let mut changed = false;
            set_opt(&mut current.enabled, enabled, &mut changed);
            set_opt(&mut current.duration, duration, &mut changed);
            set_opt(&mut current.slow, slow, &mut changed);
            set_opt(&mut current.ease, ease, &mut changed);
            if changed {
                // The shell owns every transition and lands the pace on
                // `--anim`, `--anim-slow` and `--ease`; the page repaints
                // itself, so there is no damage of the compositor's own to
                // paint.
                state.settings_touched.insert(SettingKey::Motion);
                state.notify_config();
            }
        }

        Request::ConfigGroup { auto_group } => {
            // One boolean and nothing to validate: the shell decides what a
            // group is, and the compositor has no groups at all.
            if auto_group.is_some() {
                let current = state
                    .config
                    .group
                    .get_or_insert_with(viewport_ipc::event::Group::default);
                current.auto_group = auto_group;
                state.settings_touched.insert(SettingKey::Group);
                state.notify_config();
            }
        }

        Request::ConfigClock {
            locale,
            hour12,
            format,
        } => {
            // Forwarded whole, and only when the message names one of them:
            // the shell's own answer to an absent block is the locale the
            // engine runs under, which is not a value this side could write
            // down. Nothing is validated beyond the type — a tag the engine
            // has no data for is the engine's business.
            if locale.is_some() || hour12.is_some() || format.is_some() {
                let current = state
                    .config
                    .clock
                    .get_or_insert_with(viewport_ipc::event::Clock::default);
                if let Some(v) = locale {
                    current.locale = Some(v);
                }
                if let Some(v) = hour12 {
                    current.hour12 = Some(v);
                }
                if let Some(v) = format {
                    current.format = Some(v);
                }
                state.settings_touched.insert(SettingKey::Clock);
                state.notify_config();
            }
        }

        Request::ConfigBar { mode } => {
            if let Some(mode) = mode {
                state.config.bar = Some(mode);
                state.settings_touched.insert(SettingKey::Bar);
                state.notify_config();
            }
        }

        Request::ConfigBarBlur { enabled } => {
            // Absent toggles, on the same terms as `config.dark_mode`.
            let want = enabled.unwrap_or(!state.config.bar_blur);
            if want != state.config.bar_blur {
                state.config.bar_blur = want;
                state.settings_touched.insert(SettingKey::BarBlur);
                // The blur is a compositor framebuffer effect under the
                // floating bar: without a new frame it keeps drawing for a
                // bar that asked to be flat.
                state.needs_render = true;
                state.notify_config();
            }
        }

        Request::ConfigBarWidgets { widgets } => {
            if let Some(widgets) = widgets {
                // Parsed into the file's own shape so the sampler prices it
                // the same way a reload does; a list that does not parse is
                // refused whole. The override keeps its precedence: what
                // is in `bar_items_config` is still on the bar, so the
                // additions wait for it to go.
                let widgets: Vec<crate::config::BarWidgetConfig> =
                    match serde_json::from_value(widgets) {
                        Ok(widgets) => widgets,
                        Err(e) => {
                            reject(state, "config.bar_widgets", &format!("{e}"));
                            return Ok(());
                        }
                    };
                let items = state.bar_items_config.clone();
                state.apply_bar_config(&widgets, items.as_deref());
                state.settings_touched.insert(SettingKey::BarWidgets);
                state.notify_config();
            }
        }

        Request::ConfigBarItems { items } => {
            if let Some(items) = items {
                let items: Vec<crate::config::BarItemConfig> = match serde_json::from_value(items) {
                    Ok(items) => items,
                    Err(e) => {
                        reject(state, "config.bar_items", &format!("{e}"));
                        return Ok(());
                    }
                };
                // The widgets are superseded — the override draws exactly
                // what it lists.
                state.apply_bar_config(&[], Some(&items));
                state.settings_touched.insert(SettingKey::BarItems);
                state.notify_config();
            }
        }

        Request::ConfigLogo { enabled } => {
            // Absent toggles, on the same terms as `config.dark_mode`.
            let want = enabled.unwrap_or(!state.config.logo);
            if want != state.config.logo {
                state.config.logo = want;
                state.settings_touched.insert(SettingKey::Logo);
                state.notify_config();
            }
        }

        Request::ConfigTutorial { enabled } => {
            // Absent toggles, on the same terms as `config.dark_mode`.
            let want = enabled.unwrap_or(!state.config.tutorial);
            if want != state.config.tutorial {
                state.config.tutorial = want;
                state.settings_touched.insert(SettingKey::Tutorial);
                state.notify_config();
            }
        }

        Request::ConfigTilingMode { mode } => {
            if let Some(mode) = mode {
                // Checked here rather than in the shell, the same place the
                // file is checked: an unknown mode would otherwise reach
                // the shell, fail to match any arrangement, and leave the
                // tree manual with nothing said.
                const MODES: [&str; 5] = ["manual", "master-stack", "spiral", "bsp", "grid"];
                if !MODES.contains(&mode.as_str()) {
                    reject(
                        state,
                        "config.tiling_mode",
                        &format!("unknown mode {mode:?}"),
                    );
                    return Ok(());
                }
                state.config.tiling_mode = Some(mode);
                state.settings_touched.insert(SettingKey::TilingMode);
                state.notify_config();
            }
        }

        Request::ConfigLayout { layout } => {
            if let Some(layout) = layout {
                // Checked the same way the file is: an unknown name would
                // otherwise leave the shell on the tiling default while the
                // keymap was built for a layout that does not exist.
                let extension = state
                    .config
                    .layout_extensions
                    .iter()
                    .any(|entry| entry.name == layout);
                if !crate::config::BUILTIN_LAYOUTS.contains(&layout.as_str()) && !extension {
                    reject(
                        state,
                        "config.layout",
                        &format!("unknown layout {layout:?}"),
                    );
                    return Ok(());
                }
                state.config.layout = layout;
                state.settings_touched.insert(SettingKey::Layout);
                state.notify_config();
            }
        }

        Request::ConfigLayoutExtensions { extensions } => {
            if let Some(extensions) = extensions {
                // The same rules the config file enforces, which the socket
                // path used to skip entirely: a name that is not one, a
                // built-in being replaced, a duplicate listed twice, and — the
                // one that matters — a remote URL, which the file path refuses
                // with "only local script paths are accepted" and this path
                // handed straight to the shell. The privileged shell would
                // then load a script from anywhere the message named,
                // `config.save` would write it into the overlay, and every
                // restart after that would load it again. Resolved beside the
                // config file so the file:// the shell receives is the same
                // encoding both paths produce.
                let config_path = state.config_file_path.clone().unwrap_or_default();
                let extensions = match resolve_layout_extensions(&extensions, &config_path) {
                    Ok(extensions) => extensions,
                    Err(message) => {
                        reject(state, "config.layout_extensions", &message);
                        return Ok(());
                    }
                };
                // If the layout in use names something no longer registered,
                // it falls back to tiling — the same answer a reload gives a
                // typo.
                let kept = crate::config::BUILTIN_LAYOUTS.contains(&state.config.layout.as_str())
                    || extensions
                        .iter()
                        .any(|entry| entry.name == state.config.layout);
                if !kept {
                    tracing::warn!(
                        "unknown layout {:?}; falling back to tiling after layout_extensions changed",
                        state.config.layout
                    );
                    state.config.layout = "tiling".to_owned();
                    state.settings_touched.insert(SettingKey::Layout);
                }
                state.config.layout_extensions = extensions;
                state.settings_touched.insert(SettingKey::LayoutExtensions);
                state.notify_config();
            }
        }

        Request::ConfigFocusCrossesOutputs { enabled } => {
            // Absent toggles, on the same terms as `config.dark_mode`.
            let want = enabled.unwrap_or(!state.config.focus_crosses_outputs);
            if want != state.config.focus_crosses_outputs {
                state.config.focus_crosses_outputs = want;
                state
                    .settings_touched
                    .insert(SettingKey::FocusCrossesOutputs);
                state.notify_config();
            }
        }

        Request::ConfigOsk { mode } => {
            if let Some(mode) = mode {
                match crate::config::parse_osk_mode(&mode) {
                    Ok(mode) => {
                        state.osk_mode = mode;
                        state.config.osk = mode.as_str().to_owned();
                        state.settings_touched.insert(SettingKey::Osk);
                        // Recomputed right away, for the reason the reload
                        // path gives: a text-input still enabled under a
                        // turned-off keyboard is exactly what this has to
                        // reach, and waiting for the next commit would leave
                        // it up.
                        state.sync_osk_wanted();
                        state.notify_config();
                    }
                    Err(e) => {
                        reject(state, "config.osk", &e.to_string());
                    }
                }
            }
        }

        Request::ConfigTray { enabled } => {
            // Absent toggles, on the same terms as `config.dark_mode`.
            let want = enabled.unwrap_or(!state.tray_enabled);
            if want != state.tray_enabled {
                state.tray_enabled = want;
                // Applied right away, for the reason the reload path gives:
                // turning it off releases the names and empties the bar, so
                // applications see the tray go away as if the compositor
                // had exited.
                state.tray.set_enabled(want);
                state.config.tray = Some(want);
                state.settings_touched.insert(SettingKey::Tray);
                state.notify_config();
            }
        }

        Request::ConfigClipboardHistory { limit } => {
            if let Some(limit) = limit {
                // `usize::MAX` disabled trimming for the session; a
                // history is a list a person scrolls, so 10 000 is already
                // far past anyone's. Refused whole, like every other
                // unbounded integer here. The same ceiling `set_limit`
                // applies, so the one in the configuration file cannot
                // disagree with this one.
                if limit > crate::clipboard::MAX_ENTRIES {
                    reject(state, "config.clipboard_history", &format!("limit {limit}"));
                    return Ok(());
                }
                // Applied right away, for the reason the reload path gives:
                // lowering it drops the oldest entries there and then, and
                // zero empties the history rather than leaving them behind
                // a setting that says it keeps nothing.
                state.set_clipboard_limit(limit);
                state.config.clipboard_history = Some(state.clipboard.limit());
                state.settings_touched.insert(SettingKey::ClipboardHistory);
                state.notify_config();
            }
        }

        Request::ConfigIconTheme { theme } => {
            if let Some(theme) = theme {
                state.tray.set_icon_theme(theme.clone());
                state.icon_theme = theme.clone();
                // Applied right away, for the reason the reload path gives:
                // the theme is what somebody reaches for when they install
                // icons and want to see them without restarting, and the
                // caches are the scanner's, so the emptying is a message.
                state.launcher_scan.clear_icons();
                state.config.icon_theme = Some(theme);
                state.settings_touched.insert(SettingKey::IconTheme);
                state.notify_config();
            }
        }

        Request::ConfigTheme { value } => {
            if let Some(value) = value {
                // Taken whole, the way the file's `theme` is.
                state.config.theme = Some(value);
                state.settings_touched.insert(SettingKey::Theme);
                state.notify_config();
            }
        }

        Request::ConfigRules { value } => {
            if let Some(value) = value {
                state.config.rules = Some(value);
                state.settings_touched.insert(SettingKey::Rules);
                // The same tightening a reload does: a window still awaiting
                // its resolved capture answer loses the capture the new
                // rules deny, and one that already carries an explicit
                // answer — the shell's, or a `view.capture`'s — keeps it.
                let rules = state.config.rules.clone();
                let mut tightened = false;
                for view in state
                    .views
                    .views_mut()
                    .filter(|view| view.mapped && !view.capture_resolved)
                {
                    if !crate::config::initially_allows_capture(
                        rules.as_ref(),
                        &view.app_id(),
                        &view.title(),
                        view.tag.as_deref(),
                    ) {
                        if view.capture_allowed {
                            tightened = true;
                        }
                        view.capture_allowed = false;
                    }
                }
                if tightened {
                    state.needs_render = true;
                }
                state.notify_config();
            }
        }

        Request::ConfigLayerRules { rules } => {
            if let Some(rules) = rules {
                // Compiled before anything changes, so a set that does not
                // compile leaves the old one standing.
                let configured: Vec<crate::layer::RuleConfig> =
                    match serde_json::from_value(rules.clone()) {
                        Ok(configured) => configured,
                        Err(e) => {
                            reject(state, "config.layer_rules", &format!("{e}"));
                            return Ok(());
                        }
                    };
                match crate::layer::Rules::compile(configured) {
                    Ok(compiled) => {
                        state.layer_rules = compiled;
                        state.config.layer_rules = Some(rules);
                        state.settings_touched.insert(SettingKey::LayerRules);
                        state.refresh_layer_policies();
                        state.needs_render = true;
                        state.notify_config();
                    }
                    Err(e) => {
                        reject(state, "config.layer_rules", &format!("{e}"));
                    }
                }
            }
        }

        Request::ConfigDecorations { mode } => {
            if let Some(mode) = mode {
                // "client" hands the frame back; anything else, including a
                // value nobody recognises, keeps it here — what the file
                // says, applied the same way. The advertised default moves
                // with it, so a client probing the manager and one asking
                // per-surface still get the same answer.
                let server = mode != "client";
                if server != state.server_decorations {
                    state.server_decorations = server;
                    use smithay::reexports::wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration_manager::Mode as KdeDefaultMode;
                    state.kde_decoration_state.set_default_mode(if server {
                        KdeDefaultMode::Server
                    } else {
                        KdeDefaultMode::Client
                    });
                    state.needs_render = true;
                }
                state.config.decorations = Some(mode);
                state.settings_touched.insert(SettingKey::Decorations);
                state.notify_config();
            }
        }

        Request::ConfigWorkspaces { rules } => {
            if let Some(rules) = rules {
                let rules: std::collections::HashMap<u32, crate::config::WorkspaceConfig> =
                    match serde_json::from_value(rules) {
                        Ok(rules) => rules,
                        Err(e) => {
                            reject(state, "config.workspaces", &format!("{e}"));
                            return Ok(());
                        }
                    };
                // Validated the same way the file is — one bad workspace
                // degrades to the global inheritance, not the whole
                // message.
                state.config.workspaces = state.convert_workspace_rules(rules);
                state.settings_touched.insert(SettingKey::Workspaces);
                state.notify_config();
            }
        }

        Request::ConfigOpacity {
            active,
            inactive,
            fullscreen,
        } => {
            // Validated as a whole before anything changes, like ConfigGaps:
            // a multiplier that is not a finite non-negative number takes
            // the whole message with it.
            for (name, value) in [
                ("active", active),
                ("inactive", inactive),
                ("fullscreen", fullscreen),
            ] {
                if let Some(v) = value {
                    if !(v.is_finite() && v >= 0.0 && (v as f32).is_finite()) {
                        reject(state, "config.opacity", &format!("{name} {v}"));
                        return Ok(());
                    }
                }
            }
            let current = state
                .config
                .opacity
                .get_or_insert_with(viewport_ipc::event::Opacity::default);
            let mut changed = false;
            if let Some(v) = active {
                current.active = v;
                changed = true;
            }
            if let Some(v) = inactive {
                current.inactive = v;
                changed = true;
            }
            if let Some(v) = fullscreen {
                current.fullscreen = v;
                changed = true;
            }
            if changed {
                // Multiplied by the shell's per-window opacity at render
                // time, so the new policy is not painted until a frame.
                state.settings_touched.insert(SettingKey::Opacity);
                state.needs_render = true;
                state.notify_config();
            }
        }

        Request::ConfigIdle {
            lock_after,
            blank_after,
            lock_delay,
            lock_command,
            dim_after,
            dim_floor,
        } => {
            // Validated as a whole before anything changes, like ConfigGaps:
            // a negative deadline takes the whole message with it.
            for (name, value) in [
                ("lock_after", lock_after),
                ("blank_after", blank_after),
                ("lock_delay", lock_delay),
                ("dim_after", dim_after),
            ] {
                if let Some(v) = value {
                    if v < 0 {
                        reject(state, "config.idle", &format!("{name} {v}"));
                        return Ok(());
                    }
                }
            }
            if let Some(v) = dim_floor {
                if !(0.0..=1.0).contains(&v) {
                    reject(state, "config.idle", &format!("dim_floor {v}"));
                    return Ok(());
                }
            }
            let mut changed = false;
            set_opt(
                &mut state.idle_settings.lock_after,
                lock_after,
                &mut changed,
            );
            set_opt(
                &mut state.idle_settings.blank_after,
                blank_after,
                &mut changed,
            );
            set_opt(
                &mut state.idle_settings.lock_delay,
                lock_delay,
                &mut changed,
            );
            set_opt(
                &mut state.idle_settings.lock_command,
                lock_command.clone(),
                &mut changed,
            );
            set_opt(&mut state.idle_settings.dim_after, dim_after, &mut changed);
            set_opt(&mut state.idle_settings.dim_floor, dim_floor, &mut changed);
            if changed {
                // The lock mode, the re-armed timers and the inhibit state
                // all move with the settings; the Config event carries them
                // so the panel shows the switch where it really is and
                // `config.save` writes what is on screen. A lock command
                // that blinks the mode must not wake a blanked desk either
                // way, which is `Idle::rearm`'s whole point.
                state.apply_idle_settings();
                let current = state
                    .config
                    .idle
                    .get_or_insert_with(viewport_ipc::event::Idle::default);
                let mut ignored = false;
                set_opt(&mut current.lock_after, lock_after, &mut ignored);
                set_opt(&mut current.blank_after, blank_after, &mut ignored);
                set_opt(&mut current.lock_delay, lock_delay, &mut ignored);
                set_opt(&mut current.lock_command, lock_command, &mut ignored);
                set_opt(&mut current.dim_after, dim_after, &mut ignored);
                set_opt(&mut current.dim_floor, dim_floor, &mut ignored);
                state.settings_touched.insert(SettingKey::Idle);
                state.notify_config();
            }
        }

        Request::ConfigLid { action } => {
            if let Some(action) = action {
                match crate::power::LidAction::parse(&action) {
                    Some(parsed) => {
                        state.apply_lid(parsed);
                        state.config.lid = Some(action);
                        state.settings_touched.insert(SettingKey::Lid);
                        state.notify_config();
                    }
                    None => {
                        reject(state, "config.lid", &format!("unknown action {action:?}"));
                    }
                }
            }
        }

        Request::ConfigKeyboard {
            layout,
            variant,
            options,
            rules,
            model,
            repeat_rate,
            repeat_delay,
        } => {
            // Validated as a whole before anything changes, like ConfigGaps:
            // a repeat rate or delay of zero or below takes the whole
            // message with it, and a keymap xkb refuses is rejected rather
            // than recorded — `apply_keyboard` only writes down what it
            // applied, so the Config copy below can only be reached on
            // success.
            for (name, value) in [("repeat_rate", repeat_rate), ("repeat_delay", repeat_delay)] {
                if let Some(v) = value {
                    if v <= 0 {
                        reject(state, "config.keyboard", &format!("{name} {v}"));
                        return Ok(());
                    }
                }
            }
            let mut keyboard = state.keyboard_config.clone();
            if let Some(v) = layout {
                keyboard.layout = Some(v);
            }
            if let Some(v) = variant {
                keyboard.variant = Some(v);
            }
            if let Some(v) = options {
                keyboard.options = Some(v);
            }
            if let Some(v) = rules {
                keyboard.rules = Some(v);
            }
            if let Some(v) = model {
                keyboard.model = Some(v);
            }
            if let Some(v) = repeat_rate {
                keyboard.repeat_rate = Some(v);
            }
            if let Some(v) = repeat_delay {
                keyboard.repeat_delay = Some(v);
            }
            match state.apply_keyboard(&keyboard) {
                Ok(_) => {
                    // The keymap was rebuilt, or was already what the desk
                    // types in: either way the Config copy is the candidate
                    // and the panel shows what it is.
                    state.config.keyboard = Some(viewport_ipc::event::Keyboard {
                        layout: keyboard.layout.clone(),
                        variant: keyboard.variant.clone(),
                        options: keyboard.options.clone(),
                        rules: keyboard.rules.clone(),
                        model: keyboard.model.clone(),
                        repeat_rate: keyboard.repeat_rate,
                        repeat_delay: keyboard.repeat_delay,
                    });
                    state.settings_touched.insert(SettingKey::Keyboard);
                    state.notify_config();
                }
                Err(e) => {
                    reject(state, "config.keyboard", &e);
                }
            }
        }

        Request::ConfigInput {
            device,
            tap,
            tap_drag,
            natural_scroll,
            left_handed,
            middle_emulation,
            disable_while_typing,
            accel_speed,
            accel_profile,
            click_method,
            scroll_method,
            scroll_factor,
            emulate_discrete_scroll,
            scroll_button,
            scroll_button_lock,
            drag_3fg,
        } => {
            // Validated as a whole before anything changes, like ConfigGaps:
            // an unnamed device, an acceleration outside libinput's range, a
            // profile or method nobody knows, or a zero scroll factor takes
            // the whole message with it.
            let Some(device) = device.filter(|name| !name.trim().is_empty()) else {
                reject(state, "config.input", "no device named");
                return Ok(());
            };
            if let Some(v) = accel_speed {
                if !(v.is_finite() && (-1.0..=1.0).contains(&v)) {
                    reject(state, "config.input", &format!("accel_speed {v}"));
                    return Ok(());
                }
            }
            if let Some(v) = accel_profile.as_deref() {
                if !["adaptive", "flat"].contains(&v) {
                    reject(state, "config.input", &format!("accel_profile {v:?}"));
                    return Ok(());
                }
            }
            if let Some(v) = click_method.as_deref() {
                if !["button_areas", "clickfinger"].contains(&v) {
                    reject(state, "config.input", &format!("click_method {v:?}"));
                    return Ok(());
                }
            }
            if let Some(v) = scroll_method.as_deref() {
                if !["none", "two_finger", "edge", "on_button_down"].contains(&v) {
                    reject(state, "config.input", &format!("scroll_method {v:?}"));
                    return Ok(());
                }
            }
            if let Some(v) = scroll_factor {
                if !(v.is_finite() && v != 0.0 && (v as f32).is_finite()) {
                    reject(state, "config.input", &format!("scroll_factor {v}"));
                    return Ok(());
                }
            }
            let entry = state.input_config.entry(device.clone()).or_default();
            if let Some(v) = tap {
                entry.tap = Some(v);
            }
            if let Some(v) = tap_drag {
                entry.tap_drag = Some(v);
            }
            if let Some(v) = natural_scroll {
                entry.natural_scroll = Some(v);
            }
            if let Some(v) = left_handed {
                entry.left_handed = Some(v);
            }
            if let Some(v) = middle_emulation {
                entry.middle_emulation = Some(v);
            }
            if let Some(v) = disable_while_typing {
                entry.disable_while_typing = Some(v);
            }
            if let Some(v) = accel_speed {
                entry.accel_speed = Some(v);
            }
            if let Some(v) = accel_profile {
                entry.accel_profile = Some(v);
            }
            if let Some(v) = click_method {
                entry.click_method = Some(v);
            }
            if let Some(v) = scroll_method {
                entry.scroll_method = Some(v);
            }
            if let Some(v) = scroll_factor {
                entry.scroll_factor = Some(v);
            }
            if let Some(v) = emulate_discrete_scroll {
                entry.emulate_discrete_scroll = Some(v);
            }
            // Any u32 is a legal evdev button code, so there is nothing to
            // reject: a code the device cannot honour is refused by libinput
            // on the device and logged, like every other refused setting.
            if let Some(v) = scroll_button {
                entry.scroll_button = Some(v);
            }
            if let Some(v) = scroll_button_lock {
                entry.scroll_button_lock = Some(v);
            }
            if let Some(v) = drag_3fg {
                entry.drag_3fg = Some(v);
            }
            // The devices already connected are reconfigured at once, as a
            // reload does; a device that arrives later reads the same map.
            state.input_settings_touched.insert(device);
            state.apply_libinput_config();
            state.config.input = Some(crate::state::input_event_map(&state.input_config));
            state.notify_config();
        }

        Request::ConfigNotifications {
            sound_file,
            sound_name,
            history,
            dnd,
        } => {
            // Nothing to validate beyond the type — sound that resolves to
            // nothing is silence, which is what absence already means —
            // except the history limit, which is a `usize` with no ceiling:
            // `set_limit(usize::MAX)` disabled trimming for the session.
            // Capped like `config.clipboard_history`.
            if let Some(v) = history {
                if v > 10_000 {
                    reject(state, "config.notifications", &format!("history {v}"));
                    return Ok(());
                }
            }
            let current = state
                .config
                .notifications
                .get_or_insert_with(viewport_ipc::event::Notifications::default);
            let mut changed = false;
            set_opt(&mut current.sound_file, sound_file, &mut changed);
            set_opt(&mut current.sound_name, sound_name, &mut changed);
            set_opt(&mut current.history, history, &mut changed);
            set_opt(&mut current.dnd, dnd, &mut changed);
            if changed {
                // The sound player and the history are re-read off the
                // merged copy, so lowering the history drops the oldest
                // entries there and then, as a reload does. `dnd` is the
                // shell's to draw — the re-sent `config` is what carries it
                // there, and `settings_touched` is what makes `config.save`
                // write it down.
                let current = state.config.notifications.clone().unwrap_or_default();
                state.apply_notifications_config(
                    current.sound_file.as_deref(),
                    current.sound_name.as_deref(),
                    current.history,
                );
                state.settings_touched.insert(SettingKey::Notifications);
                state.notify_config();
            }
        }

        Request::ConfigMagnify { step, max } => {
            // Validated as a whole before anything changes, like ConfigGaps:
            // a step or ceiling that is not a finite positive number takes
            // the whole message with it. The effective values — clamped to
            // the smallest worth having and the zoom ceiling — are what the
            // Config copy carries, read back off the magnifier rather than
            // remembered as they were asked for.
            for (name, value) in [("step", step), ("max", max)] {
                if let Some(v) = value {
                    if !(v.is_finite() && v > 0.0) {
                        reject(state, "config.magnify", &format!("{name} {v}"));
                        return Ok(());
                    }
                }
            }
            if step.is_some() || max.is_some() {
                let step = step.unwrap_or_else(|| state.magnifier.step());
                let max = max.unwrap_or_else(|| state.magnifier.max());
                if state.magnifier.configure(Some(step), Some(max)) {
                    state.needs_render = true;
                }
                state.config.magnify = Some(viewport_ipc::event::Magnify {
                    step: state.magnifier.step(),
                    max: state.magnifier.max(),
                });
                state.settings_touched.insert(SettingKey::Magnify);
                state.notify_config();
            }
        }

        Request::ConfigSave => config_save(state),

        Request::ExtensionsQuery => {
            let event = Event::ExtensionsList {
                extensions: state.shell_extensions.clone(),
            };
            if state.dispatch_client != 0 {
                state.ipc.send_to(state.dispatch_client, &event);
            } else {
                state.notify(&event);
            }
        }

        Request::ExtensionsReload { id } => {
            if let Some(ref ext_id) = id {
                if !crate::extensions::valid_id(ext_id) {
                    reject(
                        state,
                        "extensions.reload",
                        &format!("invalid extension id {ext_id:?}"),
                    );
                    return Ok(());
                }
            }
            state.extensions_reload_gen = state.extensions_reload_gen.saturating_add(1);
            state.sync_shell_extensions(id.as_deref(), true);
        }

        Request::ConfigExtensions {
            enabled,
            hot_reload,
            enable,
            disable,
        } => {
            if let Some(ref ids) = enable {
                for id in ids {
                    if !crate::extensions::valid_id(id) {
                        reject(
                            state,
                            "config.extensions",
                            &format!("invalid extension id {id:?} in enable"),
                        );
                        return Ok(());
                    }
                }
            }
            if let Some(ref ids) = disable {
                for id in ids {
                    if !crate::extensions::valid_id(id) {
                        reject(
                            state,
                            "config.extensions",
                            &format!("invalid extension id {id:?} in disable"),
                        );
                        return Ok(());
                    }
                }
            }
            let policy_before = state.extensions_policy.clone();
            let changed =
                enabled.is_some() || hot_reload.is_some() || enable.is_some() || disable.is_some();
            if let Some(enabled) = enabled {
                state.extensions_policy.enabled = enabled;
            }
            if let Some(hot_reload) = hot_reload {
                state.extensions_hot_reload = hot_reload;
            }
            if let Some(enable) = enable {
                state.extensions_policy.enable = enable;
            }
            if let Some(disable) = disable {
                state.extensions_policy.disable = disable;
            }
            // Any field present is a runtime change the panel means, so the
            // whole effective policy is what `config.save` writes — a
            // partial message (a bare `--disable`) must not leave the other
            // fields to the file, which is the silent-revert this setter
            // existed to avoid. The `config` event carries the same values
            // (`notify_config` stamps the live policy), so the panel reads
            // back what it just set.
            //
            // Only a policy that actually moved rescans the extension roots:
            // a repeated no-op setter must not walk canonical paths and
            // directories again for a list it already has.
            if state.extensions_policy != policy_before {
                state.sync_shell_extensions(None, false);
            }
            if changed {
                state.settings_touched.insert(SettingKey::Extensions);
                state.config.extensions = Some(viewport_ipc::event::Extensions {
                    enabled: Some(state.extensions_policy.enabled),
                    hot_reload: Some(state.extensions_hot_reload),
                    enable: Some(state.extensions_policy.enable.clone()),
                    disable: Some(state.extensions_policy.disable.clone()),
                });
                state.notify_config();
            }
        }

        other => return Err(Box::new(other)),
    }
    Ok(())
}

/// Whether a head is inside the pending output-revert window.
///
/// A mode, scale, rotation or power change arms a twelve-second countdown
/// (`ViewportState::arm_output_revert`). During it the configuration on screen
/// is the one nobody has confirmed, and the compositor is going to put the head
/// back. Writing that head into the settings overlay now would persist the
/// mode or scale the person could not read the screen to reject — and because
/// the overlay is rewritten whole, a `config.save` from the shell or the CLI
/// during the countdown is the one way that still happens now that the panel
/// disables its Save button while confirming.
///
/// The mirror topology is snapshotted beside the heads, and a sink is not in
/// `heads()` — it has no rectangle and no `wl_output` global — so a head that
/// was detached while the change was unconfirmed is named only by the mirror
/// snapshot. Checking the heads alone let `config.save` write that sink's new
/// mirrored-or-independent state before the countdown put it back.
fn head_is_unconfirmed(
    revert: Option<&[crate::output_management::HeadChange]>,
    mirrors: Option<&std::collections::HashMap<String, String>>,
    name: &str,
) -> bool {
    revert.is_some_and(|changes| changes.iter().any(|change| change.name == name))
        || mirrors.is_some_and(|map| map.contains_key(name))
}

/// The `bar_widgets` half of a save.
///
/// `ConfigBarWidgets { widgets: Some([]) }` clears the list by storing `None`
/// in `state.config.bar_widgets` — the config event treats absent and empty
/// alike, as the default bar — but in the overlay `None` means "leave what
/// `config.json` said". Writing `Some(empty)` is the clear; omitted, a
/// cleared list came back from the file on the next start.
fn saved_bar_widgets(
    widgets: &Option<Vec<viewport_ipc::event::BarWidget>>,
) -> Option<Vec<viewport_ipc::event::BarWidget>> {
    Some(widgets.clone().unwrap_or_default())
}

/// The `layout_extensions` half of a save.
///
/// An empty registry is written down as an empty map rather than left out.
/// Absent in the overlay means "leave what the file said" — the same rule
/// `wallpaper` states in the struct literal below — so a registry the panel
/// cleared and then saved came back from the file on the next start, silently.
/// The runtime setter spells a clear as an empty list
/// (`config.layout_extensions`) and `settings::apply` lays an empty map over
/// the file, so the empty map is the value this has to carry, not the absence
/// of one.
fn saved_layout_extensions(
    extensions: &[viewport_ipc::event::LayoutExtension],
) -> Option<std::collections::BTreeMap<String, String>> {
    Some(
        extensions
            .iter()
            .map(|entry| (entry.name.clone(), entry.url.clone()))
            .collect(),
    )
}

/// The `workspaces` half of a save, on the same rule: an emptied rule set is
/// written as `{}` rather than omitted, so a `config.workspaces` with an empty
/// object cannot come back from the file on the next start.
fn saved_workspaces(rules: &[viewport_ipc::event::WorkspaceRule]) -> Option<serde_json::Value> {
    // The shell's list back in the file's map form, so the overlay parses as
    // the file's own keys.
    let workspaces: std::collections::HashMap<u32, crate::config::WorkspaceConfig> = rules
        .iter()
        .map(|rule| {
            (
                rule.workspace,
                crate::config::WorkspaceConfig {
                    output: rule.output.clone(),
                    layout: rule.layout.clone(),
                    tiling_mode: rule.tiling_mode.clone(),
                    gaps: crate::config::GapsConfig {
                        inner: rule.gaps.as_ref().and_then(|gaps| gaps.inner),
                        outer: rule.gaps.as_ref().and_then(|gaps| gaps.outer),
                        smart: rule.gaps.as_ref().and_then(|gaps| gaps.smart),
                    },
                    persistent: rule.persistent,
                    default_name: rule.default_name.clone(),
                    on_created_empty: rule.on_created_empty.clone(),
                    no_border: rule.no_border,
                    no_rounding: rule.no_rounding,
                    decorate: rule.decorate,
                    float_gaps: rule.float_gaps,
                    animation: rule.animation.clone(),
                    layout_opts: rule.layout_opts.clone(),
                },
            )
        })
        .collect();
    serde_json::to_value(&workspaces).ok()
}

/// Write the runtime settings out so they survive the next start.
///
/// The reasoning for the overlay file — and for why this is one explicit
/// request rather than something each setter does — is in `crate::settings`.
/// What is decided here is only *what* goes into it: the settings a panel can
/// reach, read back off the compositor's own copy rather than remembered as
/// they were set, so that a value the compositor adjusted or refused is saved
/// as what is actually on screen.
fn config_save(state: &mut ViewportState) {
    let Some(config_path) = state.config_file_path.clone() else {
        // No config file path means no home directory to hang one off, which
        // is a session started by a test harness or an init script with the
        // environment stripped. Refusing is honest; inventing a path under
        // `/` and failing to write it would be the same refusal with a worse
        // message.
        reject(
            state,
            "config.save",
            "there is no configuration file path to save beside",
        );
        return;
    };
    let path = crate::settings::path(&config_path);

    let has = |key| state.settings_touched.contains(&key);
    // Only the input devices somebody actually configured (or loaded from an
    // existing overlay), matching `settings::apply`'s per-device merge.
    let saved_input = state.config.input.as_ref().and_then(|devices| {
        let filtered: std::collections::BTreeMap<_, _> = devices
            .iter()
            .filter(|(device, _)| state.input_settings_touched.contains(device.as_str()))
            .map(|(device, settings)| (device.clone(), settings.clone()))
            .collect();
        (!filtered.is_empty()).then_some(filtered)
    });

    // Only the settings somebody actually changed at runtime (or loaded from
    // an existing `settings.json`). Untouched keys stay `None` so a hand-edited
    // or Nix/Home-Manager-managed `config.json` stays in charge of them and
    // resolved `/nix/store/...` paths are never frozen into the overlay.
    let mut overlay = crate::settings::Overlay {
        dark_mode: has(SettingKey::DarkMode).then_some(state.dark_mode),
        // Some("") rather than None when touched: absent means "leave what the
        // file said", so a picture the panel cleared would come back on the
        // next start. The empty string is the config file's "no wallpaper".
        wallpaper: has(SettingKey::Wallpaper)
            .then(|| state.config.wallpaper.clone().unwrap_or_default()),
        wallpaper_mode: has(SettingKey::WallpaperMode)
            .then(|| state.config.wallpaper_mode.clone())
            .flatten(),
        // Some({}) when touched and cleared so a cleared extension-options
        // object still overrides `config.json` on the next start.
        wallpaper_options: has(SettingKey::WallpaperOptions).then(|| {
            state
                .config
                .wallpaper_options
                .clone()
                .unwrap_or_else(|| serde_json::json!({}))
        }),
        game_mode: has(SettingKey::GameMode).then_some(state.config.game_mode),
        gaps: has(SettingKey::Gaps)
            .then(|| state.config.gaps.clone())
            .flatten(),
        border: has(SettingKey::Border)
            .then(|| state.config.border.clone())
            .flatten(),
        cursor: has(SettingKey::Cursor)
            .then(|| state.config.cursor.clone())
            .flatten(),
        motion: has(SettingKey::Motion)
            .then(|| state.config.motion.clone())
            .flatten(),
        group: has(SettingKey::Group)
            .then(|| state.config.group.clone())
            .flatten(),
        clock: has(SettingKey::Clock)
            .then(|| state.config.clock.clone())
            .flatten(),
        bar: has(SettingKey::Bar)
            .then(|| state.config.bar.clone())
            .flatten(),
        bar_blur: has(SettingKey::BarBlur).then_some(state.config.bar_blur),
        bar_widgets: has(SettingKey::BarWidgets)
            .then(|| saved_bar_widgets(&state.config.bar_widgets))
            .flatten(),
        bar_items: has(SettingKey::BarItems)
            .then(|| state.config.bar_items.clone())
            .flatten(),
        logo: has(SettingKey::Logo).then_some(state.config.logo),
        tutorial: has(SettingKey::Tutorial).then_some(state.config.tutorial),
        tiling_mode: has(SettingKey::TilingMode)
            .then(|| state.config.tiling_mode.clone())
            .flatten(),
        layout: has(SettingKey::Layout).then(|| state.config.layout.clone()),
        layout_extensions: has(SettingKey::LayoutExtensions)
            .then(|| saved_layout_extensions(&state.config.layout_extensions))
            .flatten(),
        focus_crosses_outputs: has(SettingKey::FocusCrossesOutputs)
            .then_some(state.config.focus_crosses_outputs),
        osk: has(SettingKey::Osk).then(|| state.config.osk.clone()),
        tray: has(SettingKey::Tray).then_some(state.config.tray).flatten(),
        clipboard_history: has(SettingKey::ClipboardHistory)
            .then_some(state.config.clipboard_history)
            .flatten(),
        icon_theme: has(SettingKey::IconTheme)
            .then(|| state.config.icon_theme.clone())
            .flatten(),
        theme: has(SettingKey::Theme)
            .then(|| state.config.theme.clone())
            .flatten(),
        rules: has(SettingKey::Rules)
            .then(|| state.config.rules.clone())
            .flatten(),
        layer_rules: has(SettingKey::LayerRules)
            .then(|| state.config.layer_rules.clone())
            .flatten(),
        decorations: has(SettingKey::Decorations)
            .then(|| state.config.decorations.clone())
            .flatten(),
        workspaces: has(SettingKey::Workspaces)
            .then(|| saved_workspaces(&state.config.workspaces))
            .flatten(),
        opacity: has(SettingKey::Opacity)
            .then(|| state.config.opacity.clone())
            .flatten(),
        idle: has(SettingKey::Idle)
            .then(|| state.config.idle.clone())
            .flatten(),
        lid: has(SettingKey::Lid)
            .then(|| state.config.lid.clone())
            .flatten(),
        keyboard: has(SettingKey::Keyboard)
            .then(|| state.config.keyboard.clone())
            .flatten(),
        input: saved_input,
        notifications: has(SettingKey::Notifications)
            .then(|| state.config.notifications.clone())
            .flatten(),
        magnify: has(SettingKey::Magnify)
            .then(|| state.config.magnify.clone())
            .flatten(),
        extensions: has(SettingKey::Extensions)
            .then(|| state.config.extensions.clone())
            .flatten(),
        outputs: Default::default(),
    };

    // Only the monitors somebody actually configured this session.
    //
    // Writing every head would be the easy version and the wrong one: it would
    // freeze whatever mode the backend happened to pick for a screen nobody
    // has an opinion about, and it would put a hand-written `outputs` block in
    // the config file permanently behind an overlay that merely restates it.
    // A monitor arrives here because a message named it — see
    // `ViewportState::output_settings_touched`.
    let touched = state.output_settings_touched.clone();
    // Seed from the last confirmed snapshots so disconnected monitors and heads
    // currently inside an unconfirmed revert window keep their prior saved
    // entry rather than being wiped from settings.json.
    for (name, saved) in &state.saved_output_overlays {
        if touched.contains(name) {
            overlay.outputs.insert(name.clone(), saved.clone());
        }
    }
    for output in state.physical_outputs() {
        let name = output.name();
        if !touched.contains(&name) {
            continue;
        }
        if head_is_unconfirmed(
            state.output_revert.as_deref(),
            state.output_revert_mirrors.as_ref(),
            &name,
        ) {
            // Its current mode and scale belong to a configuration that is
            // about to be reverted; saving them would outlive the countdown
            // and the confirmation it was waiting for.
            tracing::info!("{name}: not saving an unconfirmed output configuration");
            continue;
        }
        overlay
            .outputs
            .insert(name, state.output_overlay_for(&output));
    }

    match crate::settings::save_async(&path, &overlay) {
        Ok(()) => {
            state.saved_output_overlays = overlay.outputs;
            tracing::info!("queued the runtime settings save to {}", path.display());
            let event = Event::ConfigSaved {
                path: path.to_string_lossy().into_owned(),
            };
            let client = state.dispatch_client;
            if client == 0 {
                state.notify(&event);
            } else {
                state.ipc.send_to(client, &event);
            }
        }
        Err(e) => reject(state, "config.save", &format!("{e:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A save during the revert countdown must not write the mode or scale the
    /// revert is about to take back. The panel disables Save while it is
    /// confirming, but `config.save` is a plain IPC message and can arrive from
    /// the shell or the CLI at any point in the twelve seconds. A detached
    /// mirror sink is named only by the mirror-topology snapshot — `heads()`
    /// omits sinks — so it must still count as unconfirmed.
    #[test]
    fn saving_omits_heads_waiting_on_confirmation() {
        use crate::output_management::HeadChange;

        let reverting = [HeadChange {
            name: "DP-1".to_owned(),
            enabled: true,
            ..Default::default()
        }];
        assert!(head_is_unconfirmed(Some(&reverting), None, "DP-1"));
        // A head the pending revert does not cover is still saved; the
        // countdown is about one configuration, not a freeze on saving.
        assert!(!head_is_unconfirmed(Some(&reverting), None, "HDMI-A-1"));
        // No countdown, nothing withheld.
        assert!(!head_is_unconfirmed(None, None, "DP-1"));

        let mirrors = std::collections::HashMap::from([("DP-1".to_owned(), "DP-2".to_owned())]);
        assert!(
            head_is_unconfirmed(None, Some(&mirrors), "DP-1"),
            "a sink detached while the revert was armed is named only by the \
             mirror snapshot and must not be saved before the countdown puts \
             it back"
        );
        assert!(
            !head_is_unconfirmed(None, Some(&mirrors), "HDMI-A-1"),
            "an unrelated head is not withheld by another head's mirror snapshot"
        );
    }

    /// The full save path for an unconfirmed mirror detach: the sink is named
    /// only by the mirror snapshot, so `config.save` has to keep its last
    /// confirmed mirrored overlay rather than persisting the detached state
    /// the countdown is about to undo.
    #[test]
    fn config_save_does_not_persist_an_unconfirmed_detached_mirror_sink() {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        crate::headless::ensure_subsystem(&mut state).expect("headless subsystem");
        let source = crate::headless::add(&mut state).expect("a virtual source");
        let sink = crate::headless::add(&mut state).expect("a virtual sink");

        let dir = std::env::temp_dir().join(format!(
            "viewport-mirror-save-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        let config_path = dir.join("config.json");
        state.config_file_path = Some(config_path.clone());

        let mirror = |name: &str, source: Option<&str>| {
            Request::OutputConfigure(viewport_ipc::request::OutputConfigure {
                name: name.to_owned(),
                enabled: None,
                mode: None,
                scale: None,
                transform: None,
                adaptive_sync: None,
                vrr: None,
                mirror: source.map(str::to_owned),
                x: None,
                y: None,
            })
        };
        crate::apply::apply(&mut state, mirror(&sink, Some(&source)));
        state.confirm_output_revert();

        // Detach without confirming: the revert window is open.
        crate::apply::apply(&mut state, mirror(&sink, Some("")));
        assert!(state.output_revert.is_some());
        crate::apply::apply(&mut state, Request::ConfigSave);
        let failures = crate::settings::flush();
        assert!(
            failures.is_empty(),
            "unexpected save failures: {failures:?}"
        );

        let saved = std::fs::read_to_string(crate::settings::path(&config_path))
            .expect("settings.json was written");
        let value: serde_json::Value = serde_json::from_str(&saved).expect("valid JSON");
        assert_eq!(
            value["outputs"][&sink]["mirror"],
            serde_json::json!(source),
            "an unconfirmed detached sink must keep its last confirmed mirror entry: {saved}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A clear made in the panel is a value the overlay has to write down.
    ///
    /// `None` means "leave what the file said", so an emptied extension
    /// registry or workspace rule set saved as `None` came back from the file
    /// on the next start — the same failure the `wallpaper` field above
    /// documents. Both are `Some(empty)` now, and `settings::apply` lays that
    /// empty collection back over the file.
    #[test]
    fn a_cleared_registry_and_rule_set_are_saved_as_empty_not_absent() {
        let extensions = saved_layout_extensions(&[]);
        assert_eq!(
            serde_json::to_value(&extensions).expect("serialise"),
            serde_json::json!({}),
            "an empty extension registry must be written as an empty map, not omitted"
        );
        let workspaces = saved_workspaces(&[]);
        assert_eq!(
            workspaces,
            Some(serde_json::json!({})),
            "an empty workspace rule set must be written as an empty object, not omitted"
        );

        // The round trip the save exists for: the empty collection laid over a
        // file that has one clears it.
        let mut file: crate::config::File = serde_json::from_value(serde_json::json!({
            "layout_extensions": {"mine": "file:///mine.js"},
            "workspaces": {"2": {"persistent": true}},
        }))
        .expect("a file with both");
        let overlay = crate::settings::Overlay {
            layout_extensions: extensions,
            workspaces,
            ..Default::default()
        };
        crate::settings::apply(&mut file, &overlay);
        assert!(
            file.layout_extensions
                .as_ref()
                .is_some_and(|set| set.is_empty()),
            "the cleared registry did not survive apply"
        );
        assert!(
            file.workspaces.as_ref().is_some_and(|set| set.is_empty()),
            "the cleared rule set did not survive apply"
        );
    }

    #[test]
    fn non_finite_and_f32_overflow_float_configs_are_rejected() {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");

        // ConfigOpacity: 1e40 overflows f32 to INFINITY -> must be rejected without mutating state.
        let _ = apply_config(
            &mut state,
            viewport_ipc::Request::ConfigOpacity {
                active: Some(1e40),
                inactive: Some(0.8),
                fullscreen: None,
            },
        );
        assert!(state.config.opacity.is_none());

        // ConfigCursor: NaN and +Infinity must be rejected (NaN < 0.0 is false!).
        state.follow_mouse_threshold = 2.0;
        state.follow_mouse_shrink = 3.0;
        for bad in [f64::NAN, f64::INFINITY, -0.1] {
            let _ = apply_config(
                &mut state,
                viewport_ipc::Request::ConfigCursor {
                    hide_after_ms: None,
                    hide_on_key_press: None,
                    hide_on_touch: None,
                    theme: None,
                    size: None,
                    follow_mouse: None,
                    follow_mouse_threshold: Some(bad),
                    follow_mouse_shrink: Some(bad),
                    no_warps: None,
                    warp_on_change_workspace: None,
                },
            );
        }
        assert_eq!(state.follow_mouse_threshold, 2.0);
        assert_eq!(state.follow_mouse_shrink, 3.0);

        // ConfigMotion: duration/slow overflowing std::time::Duration must be rejected.
        for bad in [1e30, f64::NAN, -1.0] {
            let _ = apply_config(
                &mut state,
                viewport_ipc::Request::ConfigMotion {
                    enabled: None,
                    duration: Some(bad),
                    slow: Some(250.0),
                    ease: None,
                },
            );
        }
        assert!(state.config.motion.is_none());

        // ConfigInput: overflowing or non-finite scroll_factor must be rejected.
        for bad in [1e308, f64::INFINITY, f64::NAN, 0.0] {
            let _ = apply_config(
                &mut state,
                viewport_ipc::Request::ConfigInput {
                    device: Some("*".to_string()),
                    tap: None,
                    tap_drag: None,
                    natural_scroll: None,
                    left_handed: None,
                    middle_emulation: None,
                    disable_while_typing: None,
                    accel_speed: None,
                    accel_profile: None,
                    click_method: None,
                    scroll_method: None,
                    scroll_factor: Some(bad),
                    emulate_discrete_scroll: None,
                    scroll_button: None,
                    scroll_button_lock: None,
                    drag_3fg: None,
                },
            );
        }
        assert!(state
            .input_config
            .get("*")
            .and_then(|c| c.scroll_factor)
            .is_none());
    }

    /// Clearing `bar_widgets` through the runtime setter stores `None` in
    /// `state.config` (absent and empty mean the default bar to the shell),
    /// but the overlay must write an empty list: omitted means leave what
    /// `config.json` said, so the file's widgets came back on the next start.
    #[test]
    fn a_cleared_bar_widget_list_is_saved_as_empty_not_absent() {
        let cleared = saved_bar_widgets(&None);
        assert_eq!(
            serde_json::to_value(&cleared).expect("serialise"),
            serde_json::json!([]),
            "a cleared bar_widgets list must be written as [], not omitted"
        );

        // The round trip the save exists for: the empty list laid over a file
        // that has widgets clears them.
        let mut file: crate::config::File = serde_json::from_value(serde_json::json!({
            "bar_widgets": [{"type": "volume"}],
        }))
        .expect("a file with widgets");
        let overlay = crate::settings::Overlay {
            bar_widgets: cleared,
            ..Default::default()
        };
        crate::settings::apply(&mut file, &overlay);
        assert!(
            file.bar_widgets.is_empty(),
            "the cleared bar_widgets list did not survive apply"
        );
    }

    /// The full path a cleared list takes: `config.bar_widgets` with an
    /// empty list, then `config.save`, must leave `"bar_widgets": []` in
    /// `settings.json` so a restart's overlay clears the config file's list.
    #[test]
    fn config_save_writes_a_cleared_bar_widget_list() {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        let dir = std::env::temp_dir().join(format!(
            "viewport-bar-widgets-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        let config_path = dir.join("config.json");
        state.config_file_path = Some(config_path.clone());

        apply_config(
            &mut state,
            viewport_ipc::Request::ConfigBarWidgets {
                widgets: Some(serde_json::json!([])),
            },
        )
        .expect("config.bar_widgets is handled");
        assert!(
            state.config.bar_widgets.is_none(),
            "an empty list is stored as absent for the shell's default bar"
        );
        apply_config(&mut state, viewport_ipc::Request::ConfigSave)
            .expect("config.save is handled");
        let failures = crate::settings::flush();
        assert!(
            failures.is_empty(),
            "unexpected save failures: {failures:?}"
        );

        let saved = std::fs::read_to_string(crate::settings::path(&config_path))
            .expect("settings.json was written");
        let value: serde_json::Value = serde_json::from_str(&saved).expect("valid JSON");
        assert_eq!(
            value["bar_widgets"],
            serde_json::json!([]),
            "a cleared bar_widgets list must be in the overlay: {saved}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `config.layout_extensions` takes a list off the wire; a repeated name
    /// used to be sorted and sent to the shell twice while
    /// `saved_layout_extensions` silently collapsed the pair into a map.
    /// Reject the whole message instead, before any state changes.
    #[test]
    fn duplicate_layout_extension_names_are_refused() {
        let entries = vec![
            viewport_ipc::event::LayoutExtension {
                name: "mine".to_owned(),
                url: "/tmp/mine.js".to_owned(),
            },
            viewport_ipc::event::LayoutExtension {
                name: "mine".to_owned(),
                url: "/tmp/other.js".to_owned(),
            },
        ];
        let error = resolve_layout_extensions(&entries, std::path::Path::new("/tmp/config.json"))
            .expect_err("a duplicate layout extension name must be refused");
        assert!(
            error.contains("duplicate") && error.contains("mine"),
            "unexpected duplicate error: {error}"
        );

        let distinct = vec![
            viewport_ipc::event::LayoutExtension {
                name: "zeta".to_owned(),
                url: "/tmp/zeta.js".to_owned(),
            },
            viewport_ipc::event::LayoutExtension {
                name: "alpha".to_owned(),
                url: "/tmp/alpha.js".to_owned(),
            },
        ];
        let resolved =
            resolve_layout_extensions(&distinct, std::path::Path::new("/tmp/config.json"))
                .expect("distinct names resolve");
        assert_eq!(
            resolved
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha", "zeta"],
            "resolved entries stay sorted by name"
        );
    }
}
