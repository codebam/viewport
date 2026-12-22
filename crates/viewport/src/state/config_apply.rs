// SPDX-License-Identifier: GPL-3.0-or-later
//
// Applying a reloaded configuration to live compositor state.

use super::*;

/// What a config load does to the lid policy, and to the name the `config`
/// event carries.
///
/// `file_lid` is the file's own value — absent included — `current` is the
/// policy in force and `announced` is the name the panel was last told. A file
/// that names a valid action replaces both; anything else, whether no key at
/// all or a name `LidAction::parse` refuses, leaves both exactly where they
/// were.
///
/// The absent case is the whole point. The file is a patch: absence must not
/// overwrite what a runtime setter put in place, or a laptop used with the lid
/// shut (`config.lid --action ignore`) would lock, blank or suspend again on
/// the next hinge close after somebody edited any other line — while the panel
/// still showed "ignore". What an absent key means at *startup* (lock with a
/// locker, blank without) is worked out once in `main`, before the file is
/// applied.
///
/// A free function because `ViewportState` cannot be built in a unit test.
fn lid_after_file(
    file_lid: Option<&str>,
    current: crate::power::LidAction,
    announced: Option<String>,
) -> (crate::power::LidAction, Option<String>) {
    match file_lid {
        Some(name) => match crate::power::LidAction::parse(name) {
            Some(action) => (action, Some(name.to_owned())),
            None => (current, announced),
        },
        None => (current, announced),
    }
}

/// The `hide_after_ms` a reload applies to the live cursor-hide deadline, or
/// `None` when the reload leaves that deadline alone.
///
/// Absent is the whole point, for the same patch reason as the lid above: a
/// deadline set by a runtime `config.cursor` message must survive a reload
/// that names some neighbouring cursor field — or no cursor field at all —
/// instead of being reset to the file default (`None`, off) on every reload,
/// while the carried `config.cursor` block above went on advertising the
/// runtime value. A negative value is a refusal, not a duration: it also
/// leaves the live deadline alone, matching the warning and the prior value
/// the carried block keeps. Zero is a deliberate off and passes through —
/// `Hide::set_after_ms` is what maps it to no deadline.
///
/// A free function because `ViewportState` cannot be built in a unit test.
fn hide_after_reload_ms(file_ms: Option<i64>) -> Option<i64> {
    file_ms.filter(|&v| v >= 0)
}

/// The `(theme, size, hyprcursor)` triple a reload applies to the cursor.
///
/// `theme`/`size` keep the live values when the file omits them, exactly as
/// before. A size the socket would refuse (`0` or above `1024`) is refused
/// here too and keeps the live size rather than rebuilding the theme at a
/// value the runtime would reject — the same range the carried `config.cursor`
/// block enforces. `enable_hyprcursor` follows the same patch rule instead of
/// falling back to the file's startup default (`true`): a session that switched
/// the format off and then reloaded a file without the key was rebuilding the
/// whole cursor theme on every reload, because `true` no longer matched the
/// live `false` and `apply_cursor_theme` rightly saw a moved triple.
fn cursor_reload_target(
    file_theme: Option<&str>,
    file_size: Option<u32>,
    file_hyprcursor: Option<bool>,
    live_theme: &str,
    live_size: u32,
    live_hyprcursor: bool,
) -> (String, u32, bool) {
    (
        file_theme
            .map(str::to_owned)
            .unwrap_or_else(|| live_theme.to_owned()),
        file_size
            .filter(|&v| (1..=1024).contains(&v))
            .unwrap_or(live_size),
        file_hyprcursor.unwrap_or(live_hyprcursor),
    )
}

/// The heads a reload has to reap a per-head policy for: named by the
/// previous block, and either still named without that policy or not named
/// by the new block at all.
///
/// The absent case is not the present-but-unnamed one shortened. The reload
/// replaces the whole map (`self.output_config = file.outputs`) before it
/// applies the new block, so a head the new block omits is forgotten there —
/// no later reload can see its previous entry again to reap the mirror or
/// the VRR policy it left live, which is how a dropped head stayed mirrored
/// or VRR-pinned for the rest of the session. Counting absence as stopped
/// naming it reaps the head on the reload that drops it, the same way the
/// dropped-head ICC reap below unloads a profile the new block no longer
/// names a head for. The caller only invokes this for a non-empty new
/// block: an absent or empty `outputs` block is a patch that names nothing,
/// and leaves the previous entries — and their live policies — alone.
///
/// Sorted, so the reap order (and its log lines) does not depend on hash
/// iteration order. A free function because `ViewportState` cannot be built
/// in a unit test.
fn stale_output_names(
    previous: &std::collections::HashMap<String, crate::config::OutputConfig>,
    next: &std::collections::HashMap<String, crate::config::OutputConfig>,
    named: impl Fn(&crate::config::OutputConfig) -> bool,
) -> Vec<String> {
    let mut names: Vec<String> = previous
        .iter()
        .filter(|(name, prior)| {
            named(prior) && next.get(*name).is_none_or(|following| !named(following))
        })
        .map(|(name, _)| name.clone())
        .collect();
    names.sort();
    names
}

impl ViewportState {
    /// Apply a config file over the built-in defaults.
    ///
    /// Only what the file contains: a key left out never resets something a
    /// flag or an earlier load set, which is what makes a reload safe
    /// (`src/config.c:400`).
    pub fn apply_config(&mut self, file: crate::config::File) {
        // render:cm_enabled decides whether a Wayland global is advertised at
        // startup, and a global cannot be taken back from clients that already
        // bound it — so a reload that changes it says so rather than pretending.
        if let Some(enabled) = file.render.cm_enabled {
            if enabled != self.cm_enabled {
                tracing::warn!(
                    "render.cm_enabled changed to {enabled}; it takes effect at the next start"
                );
            }
        }

        // render:cm_auto_hdr, clamped the way `RenderConfig::auto_hdr` reads
        // it. A reload can change the answer either way — switched off, or a
        // mode that now matches — so the screens in HDR are reconsidered on
        // the next loop turn.
        if let Some(mode) = file.render.cm_auto_hdr {
            let clamped = mode.clamp(0, 2);
            if clamped != mode {
                tracing::warn!(
                    "render.cm_auto_hdr {mode} is outside Hyprland's 0-2; using {clamped}"
                );
            }
            self.cm_auto_hdr = clamped as u8;
        }
        if let Some(eotf) = file.render.sdr_eotf() {
            self.cm_sdr_eotf = eotf;
        }
        self.auto_hdr_pending = true;

        if let Some(extensions) = file.layout_extensions {
            let mut extensions: Vec<_> = extensions
                .into_iter()
                .map(|(name, url)| viewport_ipc::event::LayoutExtension { name, url })
                .collect();
            extensions.sort_by(|a, b| a.name.cmp(&b.name));
            self.config.layout_extensions = extensions;
        }
        if let Some(extensions) = file.widget_extensions {
            let mut extensions: Vec<_> = extensions
                .into_iter()
                .map(|(name, url)| viewport_ipc::event::WidgetExtension { name, url })
                .collect();
            extensions.sort_by(|a, b| a.name.cmp(&b.name));
            self.config.widget_extensions = extensions;
        }
        if let Some(extensions) = file.wallpaper_extensions {
            let mut extensions: Vec<_> = extensions
                .into_iter()
                .map(|(name, url)| viewport_ipc::event::WallpaperExtension { name, url })
                .collect();
            extensions.sort_by(|a, b| a.name.cmp(&b.name));
            self.config.wallpaper_extensions = extensions;
        }
        if let Some(name) = file.wallpaper_extension {
            // An empty string takes the extension away again, the same bargain
            // the wallpaper itself strikes, without the key having to be a
            // nullable string that also means absent.
            self.config.wallpaper_extension = if name.trim().is_empty() {
                None
            } else {
                Some(name)
            };
        }
        if let Some(options) = file.wallpaper_options {
            self.config.wallpaper_options = Some(options);
        }
        {
            // Per-output wallpaper overrides: one entry per output that names
            // its own extension. An output absent here follows the page-level
            // selection in the shell.
            let mut overrides: Vec<_> = file
                .outputs
                .iter()
                .filter(|(_, o)| o.wallpaper_extension.is_some())
                .map(|(name, o)| viewport_ipc::event::OutputWallpaper {
                    name: name.clone(),
                    extension: o.wallpaper_extension.clone(),
                    options: o.wallpaper_options.clone(),
                })
                .collect();
            overrides.sort_by(|a, b| a.name.cmp(&b.name));
            self.config.output_wallpapers = overrides;
        }
        if let Some(mode) = file.wallpaper_oled_guard {
            self.config.wallpaper_oled_guard = Some(mode);
        }
        if let Some(extensions) = file.notification_extensions {
            let mut extensions: Vec<_> = extensions
                .into_iter()
                .map(|(name, url)| viewport_ipc::event::NotificationExtension { name, url })
                .collect();
            extensions.sort_by(|a, b| a.name.cmp(&b.name));
            self.config.notification_extensions = extensions;
        }
        if let Some(name) = file.notification_extension {
            self.config.notification_extension = if name.trim().is_empty() {
                None
            } else {
                Some(name)
            };
        }
        {
            let mut ext_changed = false;
            let mut dirs_changed = false;
            if let Some(enabled) = file.extensions.enabled {
                if self.extensions_policy.enabled != enabled {
                    self.extensions_policy.enabled = enabled;
                    ext_changed = true;
                }
            }
            if let Some(hot_reload) = file.extensions.hot_reload {
                self.extensions_hot_reload = hot_reload;
            }
            if let Some(enable) = file.extensions.enable {
                if self.extensions_policy.enable != enable {
                    self.extensions_policy.enable = enable;
                    ext_changed = true;
                }
            }
            if let Some(disable) = file.extensions.disable {
                if self.extensions_policy.disable != disable {
                    self.extensions_policy.disable = disable;
                    ext_changed = true;
                }
            }
            if let Some(dirs) = file.extensions.dirs {
                let next_dirs: Vec<std::path::PathBuf> =
                    dirs.into_iter().map(std::path::PathBuf::from).collect();
                if self.extensions_dirs != next_dirs {
                    self.extensions_dirs = next_dirs;
                    ext_changed = true;
                    dirs_changed = true;
                }
            }
            // The effective policy, as the magnifier's clamped values are
            // carried above: the panel shows what is actually in force, and
            // `config.save` writes the same shape the file reads. A policy
            // the file never named stays at its live values — only what the
            // file contains replaces them, like every other block.
            self.config.extensions = Some(viewport_ipc::event::Extensions {
                enabled: Some(self.extensions_policy.enabled),
                hot_reload: Some(self.extensions_hot_reload),
                enable: Some(self.extensions_policy.enable.clone()),
                disable: Some(self.extensions_policy.disable.clone()),
            });
            if ext_changed {
                self.sync_shell_extensions(None, false);
            }
            if dirs_changed && self.extensions_watch_token.is_some() {
                self.watch_shell_extensions();
            }
        }
        if let Some(layout) = file.layout {
            // Checked here for the same reason tiling_mode is, below: this is
            // where the name can be rejected while the file it came from is
            // still in hand. Unchecked, a typo reached the shell, matched none
            // of the models, and left it on the tiling default — while the
            // keymap was built for a layout that does not exist, so the chords
            // belonging to whichever one was meant were simply absent. What
            // that looks like is a config key that was ignored in silence.
            let extension = self
                .config
                .layout_extensions
                .iter()
                .any(|entry| entry.name == layout);
            if crate::config::BUILTIN_LAYOUTS.contains(&layout.as_str()) || extension {
                self.config.layout = layout;
            } else {
                tracing::warn!(
                    "unknown layout {layout:?}; expected a built-in ({}) or layout_extensions entry",
                    crate::config::BUILTIN_LAYOUTS.join(", ")
                );
                self.config.layout = "tiling".to_owned();
            }
        }
        if let Some(logo) = file.logo {
            self.config.logo = logo;
        }
        if let Some(crosses) = file.focus_crosses_outputs {
            self.config.focus_crosses_outputs = crosses;
        }
        if let Some(mode) = file.tiling_mode {
            // Checked here rather than in the shell, because this is where the
            // name can be rejected with the file it came from. An unknown one
            // would otherwise reach the shell, fail to match any arrangement,
            // and leave the tree manual with nothing said.
            const MODES: [&str; 5] = ["manual", "master-stack", "spiral", "bsp", "grid"];
            if MODES.contains(&mode.as_str()) {
                self.config.tiling_mode = Some(mode);
            } else {
                tracing::warn!(
                    "unknown tiling_mode {mode:?}; expected one of {}",
                    MODES.join(", ")
                );
            }
        }
        if let Some(workspaces) = file.workspaces {
            self.config.workspaces = self.convert_workspace_rules(workspaces);
        }
        if let Some(tutorial) = file.tutorial {
            self.config.tutorial = tutorial;
        }
        if let Some(bar) = file.bar {
            self.config.bar = Some(bar);
        }
        if let Some(bar_blur) = file.bar_blur {
            self.config.bar_blur = bar_blur;
        }
        if let Some(configured) = file.layer_rules {
            // Compiled before anything changes, so a set that does not
            // compile leaves both the live rules and the advertised ones
            // standing — writing `config.layer_rules` first would make the
            // panel (and `config.save`) carry rules the compositor refused
            // while the live set kept the old ones. The advertised value is
            // serialised into a local first only because compiling consumes
            // `configured`; it reaches `self.config` on the Ok arm alone,
            // the same order the runtime `config.layer_rules` message uses.
            // Carried whole on success, so the panel reads what is in force
            // and `config.save` writes it back.
            let advertised = serde_json::to_value(&configured).ok();
            match crate::layer::Rules::compile(configured) {
                Ok(rules) => {
                    self.config.layer_rules = advertised;
                    self.layer_rules = rules;
                    self.refresh_layer_policies();
                }
                // `config::load` validates this before `File` reaches here.
                // Keep the current set if an internal caller bypasses it.
                Err(error) => tracing::warn!("invalid layer_rules: {error}; keeping current rules"),
            }
        }
        if file.rules.is_some() {
            self.config.rules = file.rules;
            // A reload may introduce a denial for an already mapped window.
            // Tighten immediately, but only for a window whose policy the
            // shell has not resolved yet: one that already carries an explicit
            // answer is the shell's — or a `viewport msg -t view.capture`'s —
            // to change, and a reload re-resolves through the shell anyway.
            // See `capture_resolved`.
            let rules = self.config.rules.clone();
            let mut tightened = false;
            for view in self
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
                self.needs_render = true;
            }
        }
        if file.theme.is_some() {
            self.config.theme = file.theme;
        }
        // The wallpaper, resolved here and not in the shell: the page is handed
        // a URL it can put straight in a `url()`, and a path that is not there
        // is said out loud at load rather than becoming a background-image that
        // quietly fails to fetch inside a web view nobody can open a console
        // on.
        //
        // A bad path is a warning and not a refusal to start. Every other key
        // in this file is a preference and this one is decoration; a session
        // that will not come up because a picture was moved is worse than a
        // session that comes up with the gradient it always had.
        if let Some(wallpaper) = file.wallpaper.as_deref() {
            // The empty string is how a file takes one away again, rather than
            // a null that a reload could not tell from an absent key.
            if wallpaper.trim().is_empty() {
                self.config.wallpaper = None;
            } else {
                match crate::config::wallpaper_value(wallpaper, "wallpaper") {
                    Ok(url) => self.config.wallpaper = Some(url),
                    Err(e) => tracing::warn!("{e}; keeping the current wallpaper"),
                }
            }
        }
        if let Some(mode) = file.wallpaper_mode.as_deref() {
            match crate::config::parse_wallpaper_mode(mode) {
                Ok(mode) => self.config.wallpaper_mode = Some(mode),
                Err(e) => tracing::warn!("{e}"),
            }
        }
        if file.gaps != crate::config::GapsConfig::default() {
            // Only fields the file actually names are forwarded; an absent one
            // leaves the shell's own default. A gap of zero is a deliberate
            // request (no spacing at all), so values are forwarded as-is
            // rather than skipped for being small.
            //
            // Negative is not a size, and neither is a gap wider than the
            // layout bound outputs and frames are held to — `1 << 20`, the
            // same ceiling the runtime message carries (`config.gaps` in
            // apply.rs) enforces as `0..=1 << 20`. A reload that slipped one
            // past here would forward it unchecked to the shell, and a file
            // value past the ceiling would otherwise go live, be drawn, and
            // then be refused the moment the settings panel commits it back,
            // turning Save off panel-wide — so the same refusal happens at
            // the door, naming the key, with that field keeping whatever it
            // had. Stored unbounded, a gap from the file reached every sum
            // built on the usable area in the shell exactly as the runtime
            // one would have, with no refusal at all.
            let prior = self.config.gaps.clone().unwrap_or_default();
            let mut gaps = viewport_ipc::event::Gaps {
                inner: file.gaps.inner,
                outer: file.gaps.outer,
                smart: file.gaps.smart,
            };
            if let Some(v) = gaps.inner.filter(|&v| !(0..=1 << 20).contains(&v)) {
                tracing::warn!(
                    "config.gaps.inner {v} is outside 0..=1048576; keeping the current value"
                );
                gaps.inner = prior.inner;
            }
            if let Some(v) = gaps.outer.filter(|&v| !(0..=1 << 20).contains(&v)) {
                tracing::warn!(
                    "config.gaps.outer {v} is outside 0..=1048576; keeping the current value"
                );
                gaps.outer = prior.outer;
            }
            self.config.gaps = Some(gaps);
        }
        if file.border != crate::config::BorderConfig::default() {
            // Checked for the same reason the gaps are: a radius or width
            // outside `0..=1 << 20` is refused by the runtime message, so it
            // is refused here too, and the field it named keeps what it had.
            let prior = self.config.border.clone().unwrap_or_default();
            let mut border = viewport_ipc::event::Border {
                radius: file.border.radius,
                width: file.border.width,
                smart: file.border.smart,
                animated: file.border.animated,
            };
            if let Some(v) = border.radius.filter(|&v| !(0..=1 << 20).contains(&v)) {
                tracing::warn!(
                    "config.border.radius {v} is outside 0..=1048576; keeping the current value"
                );
                border.radius = prior.radius;
            }
            if let Some(v) = border.width.filter(|&v| !(0..=1 << 20).contains(&v)) {
                tracing::warn!(
                    "config.border.width {v} is outside 0..=1048576; keeping the current value"
                );
                border.width = prior.width;
            }
            self.config.border = Some(border);
        }
        if file.cursor != crate::config::CursorConfig::default() {
            // Carried for the same reason the border is: the panel shows the
            // switch where it really is, and `config.save` writes what the
            // file said. The whole block travels — the `config.cursor`
            // message owns all of it at runtime, and theme, size and
            // follow_mouse are applied to live state below as well. A
            // negative deadline is a timer that fires at once, so it keeps
            // what the compositor had, as the runtime message does.
            //
            // Absent fields carry the prior value too, for the same patch
            // reason the live state below keeps it: a runtime message that
            // set a field must survive a reload that names a neighbouring
            // one, in the announced block as in the live state — otherwise
            // `notify_config` broadcasts the cleared value and the panel
            // diverges from what the compositor is doing.
            let prior = self.config.cursor.clone().unwrap_or_default();
            let mut cursor = viewport_ipc::event::Cursor {
                hide_after_ms: file.cursor.hide_after_ms.or(prior.hide_after_ms),
                hide_on_key_press: file.cursor.hide_on_key_press.or(prior.hide_on_key_press),
                hide_on_touch: file.cursor.hide_on_touch.or(prior.hide_on_touch),
                theme: file.cursor.theme.clone().or_else(|| prior.theme.clone()),
                size: file.cursor.size.or(prior.size),
                follow_mouse: file.cursor.follow_mouse.or(prior.follow_mouse),
                follow_mouse_threshold: file
                    .cursor
                    .follow_mouse_threshold
                    .or(prior.follow_mouse_threshold),
                follow_mouse_shrink: file
                    .cursor
                    .follow_mouse_shrink
                    .or(prior.follow_mouse_shrink),
                no_warps: file.cursor.no_warps.or(prior.no_warps),
                warp_on_change_workspace: file
                    .cursor
                    .warp_on_change_workspace
                    .or(prior.warp_on_change_workspace),
            };
            if let Some(v) = cursor.hide_after_ms.filter(|&v| v < 0) {
                tracing::warn!(
                    "config.cursor.hide_after_ms {v} is negative; keeping the current value"
                );
                cursor.hide_after_ms = prior.hide_after_ms;
            }
            // The socket refuses these three, so a file naming one keeps the
            // value the compositor had rather than advertising a value the
            // runtime refuses and `config.save` would write down.
            if let Some(v) = cursor.size.filter(|&v| !(1..=1024).contains(&v)) {
                tracing::warn!(
                    "config.cursor.size {v} is outside 1..=1024; keeping the current value"
                );
                cursor.size = prior.size;
            }
            if let Some(v) = cursor
                .follow_mouse_threshold
                .filter(|&v| !(v.is_finite() && v >= 0.0))
            {
                tracing::warn!(
                    "config.cursor.follow_mouse_threshold {v} is not a finite non-negative number; keeping the current value"
                );
                cursor.follow_mouse_threshold = prior.follow_mouse_threshold;
            }
            if let Some(v) = cursor
                .follow_mouse_shrink
                .filter(|&v| !(v.is_finite() && v >= 0.0))
            {
                tracing::warn!(
                    "config.cursor.follow_mouse_shrink {v} is not a finite non-negative number; keeping the current value"
                );
                cursor.follow_mouse_shrink = prior.follow_mouse_shrink;
            }
            // There is no warp behaviour above 2, so a file that names one
            // keeps what the compositor had rather than inventing a third.
            if let Some(v) = cursor.warp_on_change_workspace.filter(|&v| v > 2) {
                tracing::warn!(
                    "config.cursor.warp_on_change_workspace {v} is not 0, 1 or 2; keeping the current value"
                );
                cursor.warp_on_change_workspace = prior.warp_on_change_workspace;
            }
            self.config.cursor = Some(cursor);
        }
        if file.motion != crate::config::MotionConfig::default() {
            // Validated for the same reason the gaps and the border are: a
            // negative or non-finite duration is a transition that never
            // finishes, or finishes before it is drawn, and the field keeps
            // what it had rather than taking it. The tree's leaves are
            // validated one by one — one bad category drops that field, not
            // the whole motion block.
            let prior = self.config.motion.clone().unwrap_or_default();
            let mut motion = motion_event("config.motion", &file.motion);
            for (name, value, fallback) in [
                ("duration", &mut motion.duration, prior.duration),
                ("slow", &mut motion.slow, prior.slow),
            ] {
                if value.is_some_and(|v| {
                    !(v.is_finite() && v >= 0.0)
                        || std::time::Duration::try_from_secs_f64(v / 1000.0).is_err()
                }) {
                    tracing::warn!(
                        "config.motion.{name} is not a finite non-negative number; \
                         keeping the current value"
                    );
                    *value = fallback;
                }
            }
            self.config.motion = Some(motion);
        }
        if file.group != crate::config::GroupConfig::default() {
            // Nothing to validate: one boolean, and the shell decides what a
            // group is. Carried whole, so an absent key leaves whatever the
            // shell had rather than resetting it.
            self.config.group = Some(viewport_ipc::event::Group {
                auto_group: file.group.auto_group,
                drag_into_group: file.group.drag_into_group,
                merge_groups_on_drag: file.group.merge_groups_on_drag,
                group_on_movetoworkspace: file.group.group_on_movetoworkspace,
            });
        }
        if file.opacity != crate::config::OpacityConfig::default() {
            let mut opacity = self.config.opacity.clone().unwrap_or_default();
            for (name, value, target) in [
                ("active", file.opacity.active, &mut opacity.active),
                ("inactive", file.opacity.inactive, &mut opacity.inactive),
                (
                    "fullscreen",
                    file.opacity.fullscreen,
                    &mut opacity.fullscreen,
                ),
            ] {
                if let Some(value) = value {
                    if value.is_finite() && value >= 0.0 && (value as f32).is_finite() {
                        *target = value;
                    } else {
                        tracing::warn!(
                            "config.opacity.{name} {value} is not a finite non-negative f32-representable number; keeping the current value"
                        );
                    }
                }
            }
            self.config.opacity = Some(opacity);
            self.needs_render = true;
        }
        // The clock's locale and format. Forwarded whole rather than field by
        // field, and only when the file names one of them: the shell's own
        // answer to an absent block is not a constant this side could write
        // down — it is whatever locale the engine is running under — so
        // sending a `clock` with three nulls in it would be the compositor
        // overruling that with nothing.
        if file.clock != crate::config::ClockConfig::default() {
            self.config.clock = Some(viewport_ipc::event::Clock {
                locale: file.clock.locale.clone(),
                hour12: file.clock.hour12,
                format: file.clock.format.clone(),
            });
        }
        // The bar. See `apply_bar_config`, which `config.bar_widgets` and
        // `config.bar_items` reach over the socket too.
        self.apply_bar_config(&file.bar_widgets, file.bar_items.as_deref());
        if let Some(url) = file.url {
            self.shell_url = Some(url);
        }
        if let Some(span) = file.url_span {
            self.shell_url_spans = span;
        }
        // Only where the command line said nothing: a flag is a decision made
        // for this run, and a config file that could override it would make
        // `--shell-backend` untestable on a machine that has one.
        if let Some(name) = file.shell_backend.as_deref() {
            if !self.shell_backend_from_flag {
                self.shell_backend = crate::shell_backend::choose(None, Some(name));
            }
        }
        if !file.outputs.is_empty() {
            // A head whose previous entry named a mirror (or a VRR policy)
            // and whose new entry does not — or which the new block does not
            // name at all — has lost that policy on this reload. The dropped
            // head counts here rather than being left alone: the assignment
            // below replaces the whole map, so its previous entry is gone
            // for good and no later reload could ever reap what it left
            // live. See `stale_output_names`.
            let stale_mirrors = stale_output_names(&self.output_config, &file.outputs, |config| {
                config.mirror.is_some()
            });
            let stale_vrr = stale_output_names(&self.output_config, &file.outputs, |config| {
                config.vrr.is_some()
            });
            // The stale-ICC reap beside the mirror/VRR ones: an output whose
            // profile was named before and is not named by the new file —
            // the key removed, or emptied (which the loader normalizes to
            // absent) — must lose the calibration and cube the old profile
            // stored. Without this nothing on a later reload notices: the
            // per-output pass below only loads profiles the file still
            // names, so the old calibration would stay in force forever.
            // A head still named by the new file is this pass's. A head the
            // new file does not mention at all is not: the dropped-head reap
            // below unloads those, as `stale_output_names` above reaps a
            // dropped head's mirror and VRR policy.
            let stale_icc: Vec<String> = self
                .output_config
                .iter()
                .filter(|(name, previous)| {
                    previous.icc.is_some()
                        && file
                            .outputs
                            .get(*name)
                            .is_some_and(|next| next.icc.is_none())
                })
                .map(|(name, _)| name.clone())
                .collect();
            for name in stale_icc {
                self.clear_output_icc(&name);
            }
            for name in stale_mirrors {
                if let Some(output) = self.any_output_by_name(&name) {
                    // Only clear the first-application flag once the detach
                    // actually happened: `configure_mirror` can refuse a
                    // topology change, and clearing ahead of a failed detach
                    // forces the next per-output request to re-introduce a
                    // head that is still a mirror sink. Log and keep the
                    // stale mirror visible instead of hiding the failure.
                    match self.configure_mirror(&output, None) {
                        Ok(()) => {
                            // The sink is back in the layout and out of the
                            // mirror group, but nothing has introduced it in
                            // that role. The per-output request that used to —
                            // skipped as a no-op now that the mapping is behind
                            // it — is what told the shell and remembered the
                            // sink's new position, so make the next one take
                            // the first-application path.
                            self.output_configure_applied.remove(&name);
                        }
                        Err(e) => {
                            tracing::warn!(
                                "{name}: mirror detach on reload failed: {e}; \
                                 keeping the mirror and its first-application state"
                            );
                        }
                    }
                }
            }
            for name in stale_vrr {
                self.output_vrr.remove(&name);
                self.output_vrr_wanted.remove(&name);
                self.output_vrr_effective.remove(&name);
                // The backoff clock on the surface was measured under the
                // policy this head just lost. Clearing the wanted record
                // without it would leave the frame path skipping the new
                // (global-default) request until that clock runs out, so
                // the retry stamp goes with the maps — the same pairing the
                // mode, enable and unplug paths keep.
                if let Some(udev) = self.udev.as_mut() {
                    for surface in udev.surfaces_mut() {
                        if surface.output.name() == name {
                            surface.vrr_retry_at = None;
                        }
                    }
                }
                // The head now follows the global default rather than the
                // policy it had, and the request that used to carry that news
                // to the shell is skipped as a no-op now that the map is
                // already cleared. Let it take the first-application path so
                // the layout still hears about the change.
                self.output_configure_applied.remove(&name);
            }
            // A head the new block does not name at all has lost its ICC
            // profile the same way a head that stops naming the `icc` key has
            // (`apply_output_config` unloads those): the profile was loaded
            // on the file's word, and a block that no longer names the head
            // must not leave its calibration — ramp and cube — installed and
            // re-applied on every VT restore. Only a head that was named
            // before and is named no longer; a head never in the block never
            // had a profile to unload.
            let dropped_icc: Vec<String> = self
                .output_config
                .iter()
                .filter(|(name, previous)| {
                    previous.icc.is_some() && !file.outputs.contains_key(*name)
                })
                .map(|(name, _)| name.clone())
                .collect();
            for name in dropped_icc {
                self.unload_output_icc(&name);
            }
            self.output_config = file.outputs;
            // Carried out here too, and not left for the next hotplug: the
            // block is otherwise applied only where an output arrives, and a
            // reload has no arrival to borrow. On the first load the outputs
            // do not exist yet, so this walks the block and keeps it — which
            // is what the comment on `apply_output_config` describes — and on
            // a reload it is what makes the file the last word again.
            self.apply_output_config();
        }
        if let Some(input) = file.input {
            // Validated per field, like the runtime `config.input` message,
            // but without taking the whole block with it: a bad field keeps
            // what the compositor had (or stays absent on a first load) and
            // the rest of the entry still applies. Passing the raw block
            // through used to advertise and persist values the socket refuses.
            let input = validated_input_block(input, &self.input_config);
            self.input_config = input;
            self.apply_libinput_config();
            // Carried for the same reason the cursor block is: the panel
            // shows what it is, and `config.save` writes it back.
            self.config.input = Some(input_event_map(&self.input_config));
        }
        if let Some(gestures) = file.gestures {
            let mut specs: Vec<_> = gestures.into_iter().collect();
            specs.sort_by(|a, b| a.0.cmp(&b.0));
            self.gestures = specs
                .into_iter()
                .filter_map(|(gesture, action)| {
                    match crate::input::parse_gesture(&gesture, &action) {
                        Some(binding) => Some(binding),
                        None => {
                            tracing::warn!("invalid gesture {gesture:?}");
                            None
                        }
                    }
                })
                .collect();
            // Keep any captured sequence captured. Forwarding its update or
            // end after consuming its begin would give a client half a gesture.
        }
        // Run after the compositor is up, so it reaches whatever it names.
        if let Some(command) = file.startup.as_deref() {
            self.startup = Some(command.to_owned());
        }
        // Kept rather than applied: the process environment was written once
        // at startup and must not be written again now that threads exist.
        // `child_display_env` hands these to the next program started, so a
        // reload still reaches it. Sorted so the order is reproducible.
        if let Some(env) = file.env {
            let mut env: Vec<_> = env.into_iter().collect();
            env.sort();
            self.session_env = env;
        }
        if let Some(url) = file.fallback {
            self.fallback_url = Some(url);
        }
        if let Some(ms) = file.timeout_ms {
            self.load_timeout_ms = ms.max(0) as u64;
        }
        if let Some(allowed) = file.vt_switching {
            self.vt_switching = allowed;
        }
        if let Some(mode) = file.osk.as_deref() {
            match crate::config::parse_osk_mode(mode) {
                Ok(mode) => {
                    self.osk_mode = mode;
                    self.config.osk = mode.as_str().to_owned();
                    // A reload can turn the keyboard off, or take a touch
                    // desk from manual back to auto, while a client's
                    // text-input is still enabled — recomputing right away is
                    // what makes that take effect immediately rather than at
                    // the next commit or focus change. Only half the story:
                    // this can lower a keyboard `osk.wanted` raised, but not
                    // one somebody pinned open by hand with the chord, which
                    // is not this function's to know about. That half is the
                    // shell's, driven by the `osk` field notify_config sends
                    // right after this — see `applyOskMode` in `osk.js`.
                    self.sync_osk_wanted();
                }
                Err(e) => tracing::warn!("{e}; leaving osk as {:?}", self.osk_mode.as_str()),
            }
        }
        if let Some(setting) = file.xwayland.scale.as_ref() {
            match crate::config::parse_xwayland_scale(setting) {
                Ok(scale) => {
                    // Recorded, and acted on only by `start_xwayland`. A
                    // reload that changes this says nothing here on purpose:
                    // the log line belongs where the number is used, and
                    // there is nothing this function could do with a new one
                    // — the X screen's size is fixed when the server starts.
                    self.xwayland_scale = scale;
                }
                Err(e) => tracing::warn!(
                    "{e}; leaving the xwayland scale at {}",
                    self.xwayland_scale.as_str()
                ),
            }
        }
        if let Some(dark) = file.dark_mode {
            self.dark_mode = dark;
            // Running applications change on the portal's signal; without this
            // a reload would move the setting and nothing on screen with it.
            self.appearance.set_dark(dark);
            // And the shell, which draws the switch: the config event carries
            // the scheme so a settings panel can show what it is rather than
            // guess. Set here as well as at startup because a reload is the
            // other way the value moves without anybody pressing the chord.
            self.config.dark_mode = dark;
        }
        if let Some(game) = file.game_mode {
            // The shell strips animations, hides the bar and pauses the
            // wallpaper; the compositor only carries the flag.
            self.config.game_mode = game;
        }
        if let Some(transparent) = file.lock_transparent {
            // The shell draws the lock screen as a scrim over the wallpaper;
            // the compositor only carries the flag.
            self.config.lock_transparent = transparent;
        }
        if let Some(vrr) = file.adaptive_sync {
            self.adaptive_sync = vrr;
            self.output_vrr_wanted.clear();
            // Clearing every head's wanted record is a change to the state
            // every refusal was measured under, so the backoff stamps go
            // with it — otherwise the frame path would keep skipping the
            // re-asked global policy until each surface's clock ran out.
            if let Some(udev) = self.udev.as_mut() {
                for surface in udev.surfaces_mut() {
                    surface.vrr_retry_at = None;
                }
            }
            self.needs_render = true;
        }
        if let Some(mode) = file.decorations.as_deref() {
            // "client" hands the frame back; anything else, including a value
            // nobody recognises, keeps it here (`src/config.c:315`).
            self.server_decorations = mode != "client";
            self.config.decorations = Some(mode.to_owned());
            // Keep the KDE manager's advertised default in step with the
            // per-surface answer in handlers/xdg_shell.rs::decoration_mode:
            // a client that probes the manager to decide whether to draw a
            // frame and a client that asks per-surface must get the same
            // answer, or one draws nothing while the other also draws nothing.
            use smithay::reexports::wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration_manager::Mode as KdeDefaultMode;
            self.kde_decoration_state
                .set_default_mode(if self.server_decorations {
                    KdeDefaultMode::Server
                } else {
                    KdeDefaultMode::Client
                });
        }
        // What a notification with no sound hints of its own plays, and how
        // much of a record to keep: applied on every load rather than only
        // when it changed, and unconditionally rather than behind a
        // `!= default()` guard — absence here means silence, so a reload
        // that removed the key has to reach the server thread as `None` or
        // the old sound outlives the configuration that asked for it, and a
        // history lowered or set to zero drops entries there and then.
        if let Some(v) = file.notifications.history {
            if v > crate::notification::MAX_HISTORY_LIMIT {
                tracing::warn!(
                    "config.notifications.history {v} is above {}; clamping",
                    crate::notification::MAX_HISTORY_LIMIT
                );
            }
        }
        self.apply_notifications_config(
            file.notifications.sound_file.as_deref(),
            file.notifications.sound_name.as_deref(),
            file.notifications.history,
        );
        // Carried for the same reason the cursor block is: the panel shows
        // what it is, and `config.save` writes it back. The history is the
        // effective limit rather than the file's ask: `set_limit` clamps it
        // to the same ceiling the socket enforces, so a file saying
        // `usize::MAX` advertises and saves the cap, never the refused value.
        self.config.notifications = Some(viewport_ipc::event::Notifications {
            sound_file: file.notifications.sound_file.clone(),
            sound_name: file.notifications.sound_name.clone(),
            history: Some(self.notification_history.limit()),
            dnd: file.notifications.dnd,
        });

        // The tray, on unless the file turns it off. Applied on every load, so
        // a reload that flips it claims or releases the bus names then and
        // there rather than at the next restart — the same property the
        // stylesheet and the keybindings have.
        self.tray_enabled = file.tray.unwrap_or(true);
        self.tray.set_enabled(self.tray_enabled);
        // How much the clipboard remembers, or nothing at all. Applied on
        // every load, so a reload that turns it off empties it there and then
        // rather than at the next restart — and takes the offer back with the
        // text, so nothing pastes against an offer that has nothing behind it.
        // The file reaches a limit the control socket would have refused, so
        // `set_limit` clamps it, and the value carried to the shell below is
        // the one in force rather than the one written down.
        self.set_clipboard_limit(file.clipboard_history.unwrap_or(25));

        self.tray.set_icon_theme(
            file.icon_theme
                .clone()
                .unwrap_or_else(|| "hicolor".to_owned()),
        );
        // The same key, for the icons the launcher resolves. The tray keeps
        // its own copy for its worker; this one travels with every query sent
        // to the launcher's scanner.
        self.icon_theme = file
            .icon_theme
            .clone()
            .unwrap_or_else(|| "hicolor".to_owned());
        // The same three answers ride with the config event, on every load
        // and not only when the file names them — there is always an
        // effective value, and the panel shows the switch where it really
        // is rather than guessing.
        self.config.tray = Some(self.tray_enabled);
        self.config.clipboard_history = Some(self.clipboard.limit());
        self.config.icon_theme = Some(self.icon_theme.clone());
        // Applied on every load, so a reload that changes the theme empties
        // the cache then and there rather than at the next restart — the same
        // property the tray cache has, and the thing the user reaches for when
        // they install icons and want to see them. The cache is the scanner's
        // now, so the emptying is a message rather than a method.
        self.launcher_scan.clear_icons();

        if file.idle != crate::config::IdleConfig::default() {
            // Checked the same way the socket message is: a negative deadline
            // is no deadline and a dim floor outside 0..=1 is no brightness,
            // so a file naming one keeps what the compositor had (per field,
            // as the carried gaps and border blocks do) and logs why. The live
            // settings and the carried block are built from the same accepted
            // values, so the `config` event and `config.save` can never carry a
            // value the runtime refused.
            let prior = self.idle_settings.clone();
            let mut idle = file.idle.clone();
            for (name, value, fallback) in [
                ("lock_after", &mut idle.lock_after, prior.lock_after),
                ("blank_after", &mut idle.blank_after, prior.blank_after),
                ("lock_delay", &mut idle.lock_delay, prior.lock_delay),
                ("dim_after", &mut idle.dim_after, prior.dim_after),
            ] {
                if let Some(v) = *value {
                    if v < 0 {
                        tracing::warn!(
                            "config.idle.{name} {v} is negative; keeping the current value"
                        );
                        *value = fallback;
                    }
                }
            }
            if let Some(v) = idle.dim_floor {
                if !(0.0..=1.0).contains(&v) {
                    tracing::warn!(
                        "config.idle.dim_floor {v} is outside 0..=1; keeping the current value"
                    );
                    idle.dim_floor = prior.dim_floor;
                }
            }
            self.idle_settings = crate::idle::Settings {
                lock_after: idle.lock_after,
                blank_after: idle.blank_after,
                lock_delay: idle.lock_delay,
                lock_command: idle.lock_command.clone(),
                dim_after: idle.dim_after,
                dim_floor: idle.dim_floor,
            };
            // Carried for the same reason the cursor block is: the panel
            // shows what it is, and `config.save` writes it back.
            self.config.idle = Some(viewport_ipc::event::Idle {
                lock_after: idle.lock_after,
                blank_after: idle.blank_after,
                lock_delay: idle.lock_delay,
                lock_command: idle.lock_command.clone(),
                dim_after: idle.dim_after,
                dim_floor: idle.dim_floor,
            });
        }

        // The one answer to what locking means, worked out once per config
        // load rather than at each lock. Every path that locks — the idle
        // deadline, the `lock` binding, the lid, the power menu's Lock row —
        // goes through `lock_session`, which reads this and nothing else.
        // A reload can turn the idle policy on or off under a compositor that
        // is not blanking on any deadline, so this also re-arms the timers
        // and refreshes the inhibit state now rather than relying on the
        // tick, which only does it while one of its triggers holds.
        self.apply_idle_settings();

        // The lid policy is a patch like every other key: the file's `lid`
        // applies when it names one, and a load that names none leaves the
        // live policy and the announced name exactly where they were. The
        // absent-key default is not re-derived here — see `lid_after_file`
        // and the one place it belongs, the startup in `main`.
        if let Some(name) = file.lid.as_deref() {
            if crate::power::LidAction::parse(name).is_none() {
                tracing::warn!(
                    "lid: {name:?} is not ignore, lock, blank or suspend; leaving as {:?}",
                    self.lid
                );
            }
        }
        let (lid, announced) =
            lid_after_file(file.lid.as_deref(), self.lid, self.config.lid.clone());
        self.config.lid = announced;
        self.apply_lid(lid);

        // The cursor theme, resolved against what is already loaded rather
        // than round-tripped through the process environment. Writing environ
        // on a process whose tray, status and notification threads are live
        // and reading it is undefined — glibc may free or rehash it under a
        // concurrent getenv — and every reload used to do exactly that,
        // twice, whether anything had changed or not.
        //
        // Absent cursor fields keep the live values (the same patch rule as
        // the deadline below), so an unchanged reload resolves to the current
        // triple and `apply_cursor_theme` skips rebuilding and preloading the
        // theme entirely.
        let (theme, size, hyprcursor) = cursor_reload_target(
            file.cursor.theme.as_deref(),
            file.cursor.size,
            file.cursor.enable_hyprcursor,
            self.cursor_theme.name(),
            self.cursor_theme.size(),
            self.cursor_theme.hyprcursor_enabled(),
        );
        // Only when one of those moved, and only then: rebuilding on
        // any change to the block would throw the loaded images away
        // because a reload touched the hide deadline, which has nothing to
        // do with what they look like.
        self.apply_cursor_theme(theme, size, hyprcursor);
        // The magnifier's step and its ceiling. A reload that lowers the
        // ceiling below where the screen is brings the picture back down to
        // meet it, which is a repaint nothing else here would ask for.
        if self
            .magnifier
            .configure(file.magnify.step, file.magnify.max)
        {
            self.needs_render = true;
        }
        // The effective values, clamped as `configure` clamps them: the
        // panel shows what the magnifier will actually do, and
        // `config.save` writes the same shape the config file reads.
        self.config.magnify = Some(viewport_ipc::event::Magnify {
            step: self.magnifier.step(),
            max: self.magnifier.max(),
        });
        // The cursor block is a patch like every other key above: a field the
        // file leaves out keeps the live value a runtime message set, rather
        // than resetting it to the file default on every reload. The carried
        // `config.cursor` block above already preserves the prior value for
        // absent and invalid fields; here the live state is the source of
        // truth for absent ones, and invalid present values keep the live
        // value too, the same refusal the carried block made.
        // `hide_after_reload_ms` is that guard for the deadline: absent (or
        // negative) leaves the live deadline alone instead of clearing it to
        // off while the carried block went on advertising an earlier value.
        // A named zero still reaches `set_after_ms`, which maps it to off.
        if let Some(v) = hide_after_reload_ms(file.cursor.hide_after_ms) {
            if self.cursor_hide.set_after_ms(Some(v)) {
                // The deadline that hid it has just been taken away, so nothing
                // else would ever bring it back.
                self.needs_render = true;
            }
        }
        if let Some(on) = file.cursor.hide_on_key_press {
            if self.cursor_hide.set_on_key_press(on) {
                // Same again: turning the key-press rule off while the image is
                // hidden leaves nothing else willing to bring it back.
                self.needs_render = true;
            }
        }
        if let Some(on) = file.cursor.hide_on_touch {
            if self.cursor_hide.set_on_touch(on) {
                self.needs_render = true;
            }
        }
        // Focus follows the pointer: applied from `cursor.follow_mouse` and
        // `cursor.follow_mouse_threshold`. The threshold resets when the
        // feature is toggled off and on, so the first motion after enabling
        // does not have to re-cross the old distance.
        if let Some(on) = file.cursor.follow_mouse {
            if self.follow_mouse != on {
                self.follow_mouse = on;
                self.follow_mouse_pos = None;
            }
        }
        if let Some(v) = file
            .cursor
            .follow_mouse_threshold
            .filter(|v| v.is_finite() && *v >= 0.0)
        {
            self.follow_mouse_threshold = v;
        }
        // The shrink rides the threshold's treatment: read straight, with no
        // reset of its own. It only makes the hover test stricter, so the
        // worst a mid-session change does is move the boundary of where the
        // next hover lands — `follow_mouse_pos` already records wherever the
        // pointer was the last time the test accepted it.
        if let Some(v) = file
            .cursor
            .follow_mouse_shrink
            .filter(|v| v.is_finite() && *v >= 0.0)
        {
            self.follow_mouse_shrink = v;
        }
        // The warp policy reads straight like the shrink, with the one guard
        // the carry above also keeps: a value outside 0..=2 names no
        // behaviour, so it leaves the live policy where it was rather than
        // wrapping into one. Absent leaves the live policy where it was too:
        // the startup default (0) is installed once in state construction,
        // not re-derived on every reload.
        if let Some(on) = file.cursor.no_warps {
            self.no_warps = on;
        }
        self.warp_on_change_workspace = match file.cursor.warp_on_change_workspace {
            Some(v) if v <= 2 => v,
            Some(_) => self.warp_on_change_workspace,
            None => self.warp_on_change_workspace,
        };
        // A file that turned it on gets a countdown without waiting for the
        // pointer to move first, which for a desk nobody is at is never.
        self.arm_cursor_hide();

        // Whether a quiet window is asked about. The ping timer runs either
        // way and reads this each tick, so a reload takes effect at once.
        self.anr_enabled = file.misc.enable_anr_dialog.unwrap_or(true);

        // The keymap, if the file names one. Replacing the keyboard is how
        // this is set — there is no way to change the layout of one that
        // already exists — so it happens before any client has seen a seat.
        //
        // A reload that leaves the block alone must leave the seat alone too:
        // `add_keyboard` recompiles the XKB keymap and replaces the keyboard
        // even when only repeat_delay or repeat_rate changed, because Smithay
        // has no setter that would change those on the existing one. The block
        // recorded as last successfully applied is what tells those apart, and
        // the default is still skipped as it always was.
        let keyboard = &file.keyboard;
        if keyboard != &crate::config::KeyboardConfig::default() {
            match self.apply_keyboard(keyboard) {
                Ok(_) => {
                    // Carried for the same reason the cursor block is: the
                    // panel shows what it is, and `config.save` writes it
                    // back. Read off the applied block rather than the file's
                    // candidate: a non-positive repeat was substituted with
                    // the default, so what is announced and saved is the
                    // effective value the seat is using.
                    self.config.keyboard = Some(keyboard_event(&self.keyboard_config));
                }
                // Naming it matters: an unknown layout otherwise leaves the
                // built-in one in place and looks like the config was ignored.
                Err(e) => tracing::error!("{e}; keeping the current one"),
            }
        }

        // Bindings last, because whether the defaults are there at all depends
        // on the file. Presence of "binds" means "this is the whole keymap",
        // so an empty one asks for none.
        let terminal = file
            .terminal
            .or_else(|| std::env::var("VIEWPORT_TERMINAL").ok())
            .unwrap_or_else(|| "foot".to_owned());
        // The external menu command, when one is named. Absent — the key left
        // out and the variable unset — is the built-in launcher, which is
        // what `Mod4+d` opens by default now that the shell draws one.
        let menu = file.menu.or_else(|| std::env::var("VIEWPORT_MENU").ok());
        let layout = self.config.layout.clone();

        // Which terminal the wallpaper is, resolved against the same
        // `terminal` the keymap uses so `true` means the one Mod4+Return
        // already opens.
        //
        // Only when the file says something: a reload that leaves the key out
        // must not take down a wallpaper a flag asked for, which is the rule
        // every other key here follows. Nothing is started or stopped from
        // here either — `start_background_process` does that once the outputs
        // exist, and a config reload cannot spawn a process behind the
        // desktop.
        self.terminal = terminal.clone();
        if file.background_terminal.is_some() {
            self.background_command =
                crate::background::resolve(file.background_terminal.as_ref(), &terminal);
            self.config.background_terminal = self.background_command.is_some();
        }

        let mut bindings = Vec::new();
        // Overrides go in front: bindings are matched first-wins, so a chord
        // the file claims shadows the default without the default needing to
        // be removed.
        // The description travels beside the `chord=action` string rather than
        // inside it, so it is attached after the parse — the parser has no
        // room for it and `bind.add` has none to give.
        fn parse_specs(
            specs: Vec<crate::config::BindSpec>,
        ) -> impl Iterator<Item = crate::binding::Binding> {
            specs.into_iter().filter_map(|spec| {
                let mut binding = crate::binding::parse(&spec.spec)?;
                binding.description = spec.description;
                Some(binding)
            })
        }
        if let Some(over) = file.binds_override.as_ref() {
            bindings.extend(parse_specs(crate::config::bind_specs(over)));
        }
        match file.binds.as_ref() {
            Some(binds) => bindings.extend(parse_specs(crate::config::bind_specs(binds))),
            None => bindings.extend(crate::binding::defaults(
                &terminal,
                menu.as_deref(),
                &layout,
            )),
        }
        crate::binding::guarantee_an_exit(&mut bindings);
        self.bindings = bindings;
        if let Some(threshold) = file.drag_threshold {
            if threshold.is_finite() && threshold >= 0.0 {
                self.drag_threshold = threshold;
            } else {
                tracing::warn!(
                    "drag_threshold {threshold} is not a finite non-negative number; \
                     keeping {}",
                    self.drag_threshold
                );
            }
        }
        if let Some(hold) = file.hold_drag_ms {
            // A cap rather than a range: five seconds is well past any hand
            // that meant to hold, so a larger number is a typo and not a
            // preference. Zero is legal and means off.
            const MAX_HOLD_MS: u32 = 5_000;
            if hold <= MAX_HOLD_MS {
                self.hold_drag_ms = hold;
            } else {
                tracing::warn!(
                    "hold_drag_ms {hold} is beyond {MAX_HOLD_MS} ms; keeping {}",
                    self.hold_drag_ms
                );
            }
        }
    }

    /// How long the barrier clock may run without releasing anything before
    /// it stops. A second of wall time, however fast or slow the outputs
    /// are: the tick is armed at the fastest output's period
    /// (`frame_interval`), so counting ticks instead would stop the clock
    /// after a quarter of a second on a 240 Hz desk. A commit starts it
    /// again.
    pub(super) const QUIET: std::time::Duration = std::time::Duration::from_secs(1);
}

/// The keyboard description and repeat settings a config asks for, ready for
/// `Seat::add_keyboard`.
///
/// C's defaults, which are sway's (`src/main.c`): 25 a second after 200ms.
/// Zero and below are refused rather than handed over — a rate of zero is a
/// key that repeats never and a delay of zero is one that never stops, and
/// the runtime message that sets these is checked the same way — so a refused
/// value keeps the default it would have displaced.
fn keyboard_settings(
    keyboard: &crate::config::KeyboardConfig,
) -> (smithay::input::keyboard::XkbConfig<'_>, i32, i32) {
    let xkb = smithay::input::keyboard::XkbConfig {
        rules: keyboard.rules.as_deref().unwrap_or(""),
        model: keyboard.model.as_deref().unwrap_or(""),
        layout: keyboard.layout.as_deref().unwrap_or(""),
        variant: keyboard.variant.as_deref().unwrap_or(""),
        options: keyboard.options.clone(),
    };
    let delay = match keyboard.repeat_delay {
        Some(delay) if delay <= 0 => {
            tracing::warn!(
                "keyboard.repeat_delay {delay} is not positive; keeping the default 200"
            );
            200
        }
        Some(delay) => delay,
        None => 200,
    };
    let rate = match keyboard.repeat_rate {
        Some(rate) if rate <= 0 => {
            tracing::warn!("keyboard.repeat_rate {rate} is not positive; keeping the default 25");
            25
        }
        Some(rate) => rate,
        None => 25,
    };
    (xkb, delay, rate)
}

impl ViewportState {
    /// Put the configured keymap back on the seat's keyboard.
    ///
    /// A keymap cannot be read back out of a seat in a form `add_keyboard`
    /// takes — see `keyboard_config` — so a virtual keyboard that borrowed the
    /// seat's keymap (upstream hands its keys through the regular input path,
    /// under the keymap its client uploaded) owes the seat this when its
    /// device goes.
    ///
    /// It is applied **in place** on the keyboard that is already there, not
    /// by calling `Seat::add_keyboard` again: adding a keyboard replaces the
    /// seat's keyboard with a new one whose focus starts empty, and dropping
    /// the focused client on the floor after Voxtype's `wtype` finishes typing
    /// is what made the next shell commit see an idle seat and
    /// `focus_shell_if_idle` hand the keyboard to another window. Recompiling
    /// the keymap on the existing keyboard keeps its focus, pressed keys and
    /// repeat settings, and sends the restored keymap to the clients that
    /// already hold a `wl_keyboard`.
    pub(crate) fn restore_keyboard_keymap(&mut self) {
        // Own the description first so the XkbConfig's borrows of it do not
        // overlap the mutable borrow `set_xkb_config` takes of the state.
        let config = self.keyboard_config.clone();
        let (xkb, ..) = keyboard_settings(&config);
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        if let Err(err) = keyboard.set_xkb_config(self, xkb) {
            tracing::warn!("the seat's keyboard keymap could not be put back: {err}");
        }
    }

    /// Replace the seat's keyboard with what `keyboard` describes.
    ///
    /// Shared by the file's reload and by `config.keyboard`, which is why it
    /// takes the candidate rather than reading `keyboard_config` and why it
    /// answers instead of logging: a reload that names a keymap xkb refuses
    /// warns and keeps the old one, where the same refusal over the socket
    /// is an `error` against the message that asked for it.
    ///
    /// Answers whether the keymap was rebuilt. On success `keyboard_config`
    /// is what was applied — a refused layout must not be recorded, or a
    /// libei client would be sent a keymap the seat is not using.
    pub fn apply_keyboard(
        &mut self,
        keyboard: &crate::config::KeyboardConfig,
    ) -> Result<bool, String> {
        // What the seat will actually be given: `keyboard_settings` replaces
        // a non-positive repeat with the defaults, so record, compare and
        // announce that effective block rather than the raw candidate. A file
        // saying `repeat_rate: 0` used to run at 25/s while the `config`
        // event and `config.save` carried zero — a value the socket refuses.
        let mut keyboard = keyboard.clone();
        if let Some(delay) = keyboard.repeat_delay {
            if delay <= 0 {
                tracing::warn!(
                    "keyboard.repeat_delay {delay} is not positive; keeping the default 200"
                );
                keyboard.repeat_delay = Some(200);
            }
        }
        if let Some(rate) = keyboard.repeat_rate {
            if rate <= 0 {
                tracing::warn!(
                    "keyboard.repeat_rate {rate} is not positive; keeping the default 25"
                );
                keyboard.repeat_rate = Some(25);
            }
        }
        if keyboard == self.keyboard_config {
            return Ok(false);
        }
        let (xkb, delay, rate) = keyboard_settings(&keyboard);
        match self.seat.add_keyboard(xkb, delay, rate) {
            Ok(_) => {
                self.keyboard_config = keyboard.clone();
                tracing::info!(
                    "keymap {:?}{}, repeat {rate}/s after {delay}ms",
                    keyboard.layout.as_deref().unwrap_or("(default)"),
                    keyboard
                        .variant
                        .as_deref()
                        .map(|v| format!(" {v}"))
                        .unwrap_or_default(),
                );
                Ok(true)
            }
            Err(e) => Err(format!(
                "keymap {:?} was refused: {e}",
                keyboard.layout.as_deref().unwrap_or("(default)")
            )),
        }
    }

    /// Latch Num Lock on at startup if `keyboard.numlock_by_default` asks.
    ///
    /// Called once, after the first `apply_config` has put the configured
    /// keymap on the seat — never on a reload, so it cannot turn Num Lock back
    /// on over somebody who has since switched it off by hand. The modifier is
    /// set in the xkb state's locked mask, which is what `wl_keyboard.modifiers`
    /// and the LED both read, so a client sees Num Lock on from its first key
    /// event. A keymap with no Mod2 is left alone rather than latching a mask
    /// that means nothing.
    pub fn apply_numlock_default(&mut self) {
        use smithay::input::keyboard::xkb;
        if !self.keyboard_config.numlock_by_default.unwrap_or(false) {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let mods = keyboard.modifier_state();
        if mods.num_lock {
            return;
        }
        let serialized = mods.serialized;
        keyboard.with_xkb_state(self, |mut ctx| {
            let num_mask = {
                let guard = crate::dbus_util::lock_unpoisoned(ctx.xkb());
                // SAFETY: the keymap reference lives only for this closure,
                // which runs inside `with_xkb_state` while the `Xkb` that owns
                // it is borrowed — the ref-count cannot outlive it.
                let keymap = unsafe { guard.keymap() };
                let index = keymap.mod_get_index(xkb::MOD_NAME_NUM);
                if index == xkb::MOD_INVALID {
                    0
                } else {
                    1u32 << index
                }
            };
            if num_mask != 0 {
                ctx.set_modifier_mask(
                    serialized.depressed,
                    serialized.latched,
                    serialized.locked | num_mask,
                    serialized.layout_effective,
                );
                tracing::info!("numlock: latched on at startup (keyboard.numlock_by_default)");
            }
        });
    }

    /// What the notification sound and history are, from one pair of answers.
    ///
    /// Shared by the file's reload and by `config.notifications`: set the
    /// server's default sound unconditionally (absence here means silence,
    /// so a reload that removed the key has to reach the server thread as
    /// `None` or the old sound outlives the configuration that asked for
    /// it), and set the history limit, publishing if it dropped entries.
    pub fn apply_notifications_config(
        &mut self,
        sound_file: Option<&str>,
        sound_name: Option<&str>,
        history: Option<usize>,
    ) {
        self.notifications
            .set_default_sound(crate::sound::Sound::from_config(sound_file, sound_name));
        let limit = history.unwrap_or(crate::notification::DEFAULT_HISTORY);
        // `History::set_limit` clamps to the socket's ceiling, so the value
        // read back is the one actually in force: the bus-side claim and the
        // carried `notifications.history` follow the clamped limit.
        self.notification_history.set_limit(limit);
        let limit = self.notification_history.limit();
        // The bus-side claim follows the history: a limit of zero keeps
        // nothing, so `persistence` goes with it rather than outliving the
        // setting that turned retention off.
        self.notifications.set_history_limit(limit);
        let before = self.notification_history.entries().len();
        if self.notification_history.entries().len() != before {
            self.publish_notification_history();
        }
    }

    /// The one answer to what locking means, re-read off the idle settings,
    /// and the deadlines re-armed against them.
    ///
    /// Shared by the file's reload and by `config.idle`: the lock mode is
    /// worked out once per change rather than at each lock, and the timers
    /// start again from now — a deadline turned on or shortened while the
    /// desk has been quiet would otherwise fire on the next tick off a
    /// `since` nobody chose. Nothing is woken: a blanked desk stays blanked.
    pub fn apply_idle_settings(&mut self) {
        self.lock_mode =
            crate::lock::Mode::from_command(self.idle_settings.lock_command.as_deref());
        self.idle.rearm();
        self.refresh_idle_inhibit();
    }

    /// What closing the lid does, and whether the power worker stays alive.
    ///
    /// Shared by the file's reload and by `config.lid`: a lid policy can
    /// keep the worker alive with no battery widget on the bar, so turning
    /// the policy off has to stop it and turning it on has to start it,
    /// there and then.
    pub fn apply_lid(&mut self, action: crate::power::LidAction) {
        self.lid = action;
        self.power
            .set_enabled(self.power.widget() || action != crate::power::LidAction::Ignore);
    }

    /// Validate the numbered-workspace rules and put them in the form the
    /// shell reads.
    ///
    /// Shared by the file's reload and by `config.workspaces`, which is why
    /// it takes the file's own map rather than the shell's list: a typo on
    /// one workspace — an unknown layout or tiling mode, a negative gap —
    /// degrades to the global inheritance and a warning, and the rest of
    /// the set still applies, on both paths.
    pub fn convert_workspace_rules(
        &mut self,
        workspaces: std::collections::HashMap<u32, crate::config::WorkspaceConfig>,
    ) -> Vec<viewport_ipc::event::WorkspaceRule> {
        const MODES: [&str; 5] = ["manual", "master-stack", "spiral", "bsp", "grid"];
        let mut rules = Vec::with_capacity(workspaces.len());
        for (workspace, rule) in workspaces {
            if workspace == 0 {
                tracing::warn!("workspace numbers must be positive; ignoring workspace 0");
                continue;
            }
            let extension = |layout: &str| {
                self.config
                    .layout_extensions
                    .iter()
                    .any(|entry| entry.name == layout)
            };
            let layout = rule.layout.filter(|layout| {
                let valid = crate::config::BUILTIN_LAYOUTS.contains(&layout.as_str())
                    || extension(layout);
                if !valid {
                    tracing::warn!(
                        "workspace {workspace}: unknown layout {layout:?}; inheriting the global layout"
                    );
                }
                valid
            });
            let tiling_mode = rule.tiling_mode.filter(|mode| {
                let valid = MODES.contains(&mode.as_str());
                if !valid {
                    tracing::warn!(
                        "workspace {workspace}: unknown tiling_mode {mode:?}; inheriting the global mode"
                    );
                }
                valid
            });
            let mut gaps = viewport_ipc::event::Gaps {
                inner: rule.gaps.inner,
                outer: rule.gaps.outer,
                smart: rule.gaps.smart,
            };
            // A workspace gap is held to the same bounds as the global one:
            // outside `0..=1 << 20` is not a size the runtime carries either
            // — negative is no size, and above `1 << 20` is past the layout
            // bound the runtime `config.gaps` refuses on. Either way the
            // field is dropped and the workspace inherits the global gap,
            // rather than carrying a value the shell would clamp per output.
            // `convert_workspace_rules` is shared with `config.workspaces`,
            // which is validated the same way the file is, so one bad gap
            // degrades to the global inheritance.
            if gaps
                .inner
                .is_some_and(|value| !(0..=1 << 20).contains(&value))
            {
                tracing::warn!(
                    "workspace {workspace}: gaps.inner is outside 0..=1048576; ignoring it"
                );
                gaps.inner = None;
            }
            if gaps
                .outer
                .is_some_and(|value| !(0..=1 << 20).contains(&value))
            {
                tracing::warn!(
                    "workspace {workspace}: gaps.outer is outside 0..=1048576; ignoring it"
                );
                gaps.outer = None;
            }
            let gaps = (gaps != viewport_ipc::event::Gaps::default()).then_some(gaps);
            rules.push(viewport_ipc::event::WorkspaceRule {
                workspace,
                output: rule.output.filter(|name| !name.trim().is_empty()),
                layout,
                tiling_mode,
                gaps,
                persistent: rule.persistent,
                default_name: rule.default_name.filter(|name| !name.trim().is_empty()),
                on_created_empty: rule
                    .on_created_empty
                    .filter(|command| !command.trim().is_empty()),
                no_border: rule.no_border,
                no_rounding: rule.no_rounding,
                decorate: rule.decorate,
                float_gaps: rule.float_gaps,
                animation: rule.animation.filter(|style| {
                    let valid = MOTION_WORKSPACE_STYLES.contains(&style.as_str());
                    if !valid {
                        tracing::warn!(
                            "workspace {workspace}: unknown animation {style:?}; \
                             inheriting the motion block's workspaces style"
                        );
                    }
                    valid
                }),
                layout_opts: rule.layout_opts.and_then(|mut opts| {
                    opts.retain(|key, value| !key.trim().is_empty() && !value.is_empty());
                    if opts.is_empty() {
                        tracing::warn!(
                            "workspace {workspace}: layout_opts has no usable entries; ignoring it"
                        );
                        return None;
                    }
                    Some(opts)
                }),
            });
        }
        rules.sort_by_key(|rule| rule.workspace);
        rules
    }

    /// Apply the bar's widget and item lists: store the shell's copy and
    /// point the samplers at what the new bar draws.
    ///
    /// Shared by the file's reload and by `config.bar_widgets` and
    /// `config.bar_items`, which is why it takes the file's own shapes
    /// rather than the shell's. Two ways to ask for the bar: `widgets` adds
    /// to the default module set, `items` overrides the entire right side
    /// with an explicit ordered list. When `items` is present, even empty,
    /// it wins outright — the shell draws exactly what it lists and
    /// nothing else.
    pub fn apply_bar_config(
        &mut self,
        widgets: &[crate::config::BarWidgetConfig],
        items: Option<&[crate::config::BarItemConfig]>,
    ) {
        // The status sampler is told the same what-to-read as the shell
        // lists: which mounts to stat and whether to ask wpctl for the
        // sink, so a bar that draws neither spawns nothing.
        let bar_widgets: Vec<viewport_ipc::event::BarWidget> =
            widgets.iter().map(bar_widget_ipc).collect();

        // The bar_items list, mapped to the IPC form. Bare strings are
        // modules; objects are widgets.
        let bar_items = items.map(|items| {
            items
                .iter()
                .map(|item| match item {
                    crate::config::BarItemConfig::Module(name) => {
                        viewport_ipc::event::BarItem::Module(name.clone())
                    }
                    crate::config::BarItemConfig::Widget(w) => {
                        viewport_ipc::event::BarItem::Widget(bar_widget_ipc(w))
                    }
                })
                .collect()
        });

        // Which of those actually get drawn: the override's own widgets
        // when present, else the bar_widgets additions. The sampler only
        // pays for what will be on screen.
        let drawn_widgets: Vec<&crate::config::BarWidgetConfig> = if let Some(items) = items {
            items
                .iter()
                .filter_map(|item| match item {
                    crate::config::BarItemConfig::Widget(w) => Some(w),
                    crate::config::BarItemConfig::Module(_) => None,
                })
                .collect()
        } else {
            widgets.iter().collect()
        };

        // A `custom` widget names a script the shell loads from
        // `widget_extensions`; one that names nothing known draws nothing,
        // and the config that asked for it should say so rather than leave
        // a gap.
        for widget in &drawn_widgets {
            if let crate::config::BarWidgetConfig::Custom { name, .. } = widget {
                if !self
                    .config
                    .widget_extensions
                    .iter()
                    .any(|e| &e.name == name)
                {
                    tracing::warn!("bar widget references unknown widget extension {name:?}");
                }
            }
        }

        self.config.bar_widgets = if items.is_some() {
            // Superseded: the whole right side comes from bar_items, so the
            // shell is told the override and not the additions it replaces.
            None
        } else if bar_widgets.is_empty() {
            None
        } else {
            Some(bar_widgets)
        };
        self.config.bar_items = bar_items;
        // The same override in the shape the sampler prices from, so a
        // runtime `config.bar_widgets` leaves it standing. `None` is a
        // reload with no override, and it clears the mirror the same way.
        self.bar_items_config = items.map(<[crate::config::BarItemConfig]>::to_vec);
        // One fold over what is drawn, and every sampler knows its job.
        //
        // With no `bar_items` the shipped cpu/memory/load/disk/net modules
        // are always there; an override has to name one — or a
        // status-reading widget — to keep the status sampler running at
        // all.
        let mut sampled = Sampling {
            status: items.is_none_or(bar_items_need_status),
            ..Sampling::default()
        };
        for widget in &drawn_widgets {
            let costs = widget.sampling();
            sampled.mounts.extend(costs.mounts);
            sampled.volume |= costs.volume;
            sampled.mic |= costs.mic;
            sampled.players |= costs.players;
            sampled.battery |= costs.battery;
        }
        self.status
            .configure(sampled.mounts, sampled.volume, sampled.mic, sampled.status);
        // Following every media player on the session is worth doing only
        // for a bar that draws one, which is the same rule the audio
        // sampling above follows. The battery likewise, on the power
        // worker's own switch.
        self.mpris.set_enabled(sampled.players);
        self.power.set_widget(sampled.battery);
        self.ai_usage.configure(
            drawn_widgets
                .iter()
                .filter_map(|widget| crate::ai_usage::account(widget))
                .collect(),
        );
    }

    /// Load a cursor theme and size, if either differs from what is
    /// already up.
    ///
    /// Shared by the file's reload and by `config.cursor`, which is why
    /// it takes resolved values rather than the block: only a moved theme
    /// or size rebuilds, because the images are the cost. The portal is
    /// told too, for toolkits that size their own cursors from what they
    /// were told at startup — a pointer that changes size as it crosses
    /// into a window is a setting that appears not to have been respected
    /// at all.
    pub fn apply_cursor_theme(&mut self, theme: String, size: u32, hyprcursor: bool) {
        if theme != self.cursor_theme.name()
            || size != self.cursor_theme.size()
            || hyprcursor != self.cursor_theme.hyprcursor_enabled()
        {
            // Built straight from the pair above: `Theme::named` takes the
            // values itself, so the loader never needs environ as a
            // go-between. There was a time this wrote `XCURSOR_THEME` and
            // `XCURSOR_SIZE` into the process environment for the old
            // constructor to read straight back — a setenv on a live
            // process, undefined against every thread that might be
            // mid-getenv, run on every change to the block whether it moved
            // the cursor or only its hide deadline.
            self.cursor_theme = crate::cursor::Theme::named(theme, size, hyprcursor);
            // Every shape the pointer can be given, at the scales on screen,
            // loaded here rather than by the first frame that asks for one.
            // The old theme's cache went with it, so this is the only chance
            // to keep the loading out of the render path.
            self.preload_cursors();
            self.appearance
                .set_cursor(self.cursor_theme.name(), self.cursor_theme.size() as i32);
            // The pointer on screen is still the old image, and the compositor
            // draws on damage: nothing else here is damage.
            self.needs_render = true;
        }
    }
}

/// The `keyboard` block in the shape the `config` event carries it.
fn keyboard_event(keyboard: &crate::config::KeyboardConfig) -> viewport_ipc::event::Keyboard {
    viewport_ipc::event::Keyboard {
        layout: keyboard.layout.clone(),
        variant: keyboard.variant.clone(),
        options: keyboard.options.clone(),
        rules: keyboard.rules.clone(),
        model: keyboard.model.clone(),
        repeat_rate: keyboard.repeat_rate,
        repeat_delay: keyboard.repeat_delay,
    }
}

/// The per-device `input` entries in the shape the `config` event carries
/// them, sorted by device so the panel and `config.save` see one order.
pub(crate) fn input_event_map(
    configs: &std::collections::HashMap<String, crate::config::InputConfig>,
) -> std::collections::BTreeMap<String, viewport_ipc::event::Input> {
    configs
        .iter()
        .map(|(device, config)| {
            (
                device.clone(),
                viewport_ipc::event::Input {
                    tap: config.tap,
                    tap_drag: config.tap_drag,
                    natural_scroll: config.natural_scroll,
                    left_handed: config.left_handed,
                    middle_emulation: config.middle_emulation,
                    disable_while_typing: config.disable_while_typing,
                    accel_speed: config.accel_speed,
                    accel_profile: config.accel_profile.clone(),
                    click_method: config.click_method.clone(),
                    scroll_method: config.scroll_method.clone(),
                    scroll_factor: config.scroll_factor,
                    emulate_discrete_scroll: config.emulate_discrete_scroll,
                    scroll_button: config.scroll_button,
                    scroll_button_lock: config.scroll_button_lock,
                    drag_3fg: config.drag_3fg,
                },
            )
        })
        .collect()
}
/// Validate a file's `input` map field by field before it replaces the live
/// map.
///
/// The runtime `config.input` message refuses values outside libinput's
/// ranges and the known profile/method names; the file path used to copy its
/// block straight into the live map and the `config` event, advertising (and
/// persisting) values the socket would refuse. Each bad field here keeps the
/// value the compositor already had for that device — absent on a first load,
/// matching the carried gaps/border blocks — and the rest of the entry still
/// applies.
fn validated_input_block(
    incoming: std::collections::HashMap<String, crate::config::InputConfig>,
    prior: &std::collections::HashMap<String, crate::config::InputConfig>,
) -> std::collections::HashMap<String, crate::config::InputConfig> {
    incoming
        .into_iter()
        .map(|(device, mut config)| {
            let previous = prior.get(&device);
            if let Some(v) = config.accel_speed {
                if !(v.is_finite() && (-1.0..=1.0).contains(&v)) {
                    tracing::warn!(
                        "config.input.{device}.accel_speed {v} is outside -1..=1; keeping the current value"
                    );
                    config.accel_speed = previous.and_then(|p| p.accel_speed);
                }
            }
            if let Some(v) = config.accel_profile.as_deref() {
                if !["adaptive", "flat"].contains(&v) {
                    tracing::warn!(
                        "config.input.{device}.accel_profile {v:?} is not adaptive or flat; keeping the current value"
                    );
                    config.accel_profile = previous.and_then(|p| p.accel_profile.clone());
                }
            }
            if let Some(v) = config.click_method.as_deref() {
                if !["button_areas", "clickfinger"].contains(&v) {
                    tracing::warn!(
                        "config.input.{device}.click_method {v:?} is not button_areas or clickfinger; keeping the current value"
                    );
                    config.click_method = previous.and_then(|p| p.click_method.clone());
                }
            }
            if let Some(v) = config.scroll_method.as_deref() {
                if !["none", "two_finger", "edge", "on_button_down"].contains(&v) {
                    tracing::warn!(
                        "config.input.{device}.scroll_method {v:?} is not none, two_finger, edge or on_button_down; keeping the current value"
                    );
                    config.scroll_method = previous.and_then(|p| p.scroll_method.clone());
                }
            }
            if let Some(v) = config.scroll_factor {
                if !(v.is_finite() && v != 0.0 && (v as f32).is_finite()) {
                    tracing::warn!(
                        "config.input.{device}.scroll_factor {v} is not a finite non-zero f32; keeping the current value"
                    );
                    config.scroll_factor = previous.and_then(|p| p.scroll_factor);
                }
            }
            (device, config)
        })
        .collect()
}

/// The styles a category may name. An unknown one is dropped with a warning
/// rather than carried: the shell would otherwise silently fall back and the
/// config would look like it had been ignored, which it would have been.
pub(super) const MOTION_WINDOW_STYLES: [&str; 6] =
    ["fade", "popin", "zoom", "slide", "slidefade", "gnomed"];
/// The styles a close may name. The entrance-only ones (`popin`, `gnomed`)
/// are not here: a window leaving fades, slides, zooms or does both, and the
/// compositor draws each as a transform of the last frame it kept.
const MOTION_WINDOW_OUT_STYLES: [&str; 4] = ["fade", "slide", "slidefade", "zoom"];
pub(super) const MOTION_WORKSPACE_STYLES: [&str; 3] = ["fade", "slide", "slidefade"];
const MOTION_LAYER_STYLES: [&str; 1] = ["fade"];

/// One leaf of the motion tree, validated field by field.
///
/// A field is dropped rather than taking the category with it, for the same
/// reason a bad workspace rule does not take the rest of the set: one
/// mistyped curve should not turn the whole desktop's motion off.
/// The config file's motion block as the wire event the shell draws from.
///
/// The one conversion, used by both paths that read a motion block: the
/// config file at load and reload (`apply_config` above), and the settings
/// overlay (`settings::apply`, which used to copy four fields by hand and
/// drop the rest of the tree on the floor). `what` prefixes the warnings so
/// a bad value names where it came from.
pub(crate) fn motion_event(
    what: &str,
    block: &crate::config::MotionConfig,
) -> viewport_ipc::event::Motion {
    viewport_ipc::event::Motion {
        enabled: block.enabled,
        duration: block.duration,
        slow: block.slow,
        ease: validated_ease(&format!("{what}.ease"), block.ease.clone()),
        bezier: validated_bezier(&format!("{what}.bezier"), block.bezier),
        windows: motion_category(
            &format!("{what}.windows"),
            block.windows.as_ref(),
            &MOTION_WINDOW_STYLES,
        ),
        windows_in: motion_category(
            &format!("{what}.windows_in"),
            block.windows_in.as_ref(),
            &MOTION_WINDOW_STYLES,
        ),
        windows_out: motion_category(
            &format!("{what}.windows_out"),
            block.windows_out.as_ref(),
            &MOTION_WINDOW_OUT_STYLES,
        ),
        windows_move: motion_category(
            &format!("{what}.windows_move"),
            block.windows_move.as_ref(),
            &[],
        ),
        workspaces: motion_category(
            &format!("{what}.workspaces"),
            block.workspaces.as_ref(),
            &MOTION_WORKSPACE_STYLES,
        ),
        layers: motion_category(
            &format!("{what}.layers"),
            block.layers.as_ref(),
            &MOTION_LAYER_STYLES,
        ),
        border: motion_category(&format!("{what}.border"), block.border.as_ref(), &[]),
        fade_dim: motion_category(
            &format!("{what}.fade_dim"),
            block.fade_dim.as_ref(),
            &MOTION_LAYER_STYLES,
        ),
        fade_popups: motion_category(
            &format!("{what}.fade_popups"),
            block.fade_popups.as_ref(),
            &MOTION_LAYER_STYLES,
        ),
    }
}

pub(super) fn motion_category(
    what: &str,
    category: Option<&crate::config::MotionCategory>,
    styles: &[&str],
) -> Option<viewport_ipc::event::MotionCategory> {
    let category = category?;
    let style = category.style.clone().filter(|style| {
        let valid = styles.iter().any(|known| known == style);
        if !valid && !styles.is_empty() {
            tracing::warn!("{what}.style {style:?} is not a known style; inheriting");
        }
        valid
    });
    let duration = category.duration.filter(|value| {
        let valid = value.is_finite()
            && *value >= 0.0
            && std::time::Duration::try_from_secs_f64(*value / 1000.0).is_ok();
        if !valid {
            tracing::warn!(
                "{what}.duration {value} is not a finite non-negative number; inheriting"
            );
        }
        valid
    });
    Some(viewport_ipc::event::MotionCategory {
        style,
        duration,
        ease: validated_ease(&format!("{what}.ease"), category.ease.clone()),
        bezier: validated_bezier(&format!("{what}.bezier"), category.bezier),
        spring: category.spring.as_ref().and_then(|spring| {
            let mass = spring.mass.unwrap_or(1.0);
            let stiffness = spring.stiffness.unwrap_or(400.0);
            let damping = spring.damping.unwrap_or(40.0);
            let valid = mass.is_finite()
                && stiffness.is_finite()
                && damping.is_finite()
                && mass > 0.0
                && stiffness > 0.0
                && damping >= 0.0;
            if !valid {
                tracing::warn!(
                    "{what}.spring (mass {mass}, stiffness {stiffness}, damping {damping}) \
                     is not a physical spring; inheriting"
                );
                return None;
            }
            Some(viewport_ipc::event::MotionSpring {
                mass,
                stiffness,
                damping,
            })
        }),
        enabled: category.enabled,
    })
}

/// A CSS timing function, dropped when it is empty or not a string worth
/// handing to the engine.
fn validated_ease(what: &str, ease: Option<String>) -> Option<String> {
    let ease = ease?;
    if ease.trim().is_empty() {
        tracing::warn!("{what} is empty; keeping the inherited curve");
        return None;
    }
    Some(ease)
}

/// Four numbers as a curve. The x coordinates have to stay in 0..=1 or the
/// function is not a cubic-bezier the engine will accept; the y coordinates may
/// overshoot, which is how a bouncy curve is written.
pub(super) fn validated_bezier(what: &str, bezier: Option<[f64; 4]>) -> Option<[f64; 4]> {
    let bezier = bezier?;
    let valid = bezier.iter().all(|value| value.is_finite())
        && (0.0..=1.0).contains(&bezier[0])
        && (0.0..=1.0).contains(&bezier[2]);
    if !valid {
        tracing::warn!("{what} {:?} is not a cubic-bezier; inheriting", bezier);
        return None;
    }
    Some(bezier)
}

#[cfg(test)]
mod lid_reload_tests {
    use super::lid_after_file;
    use crate::power::LidAction;

    /// The three shapes a reload can present: a named action, no key, and a
    /// name that is not an action.
    ///
    /// The absent case is the bug this pins. A runtime `config.lid --action
    /// ignore` on a laptop used with the lid shut must survive any reload that
    /// names no `lid` — the runtime tier lives until the next *start*, not the
    /// next reload — and the `config` event must go on saying "ignore", since
    /// the hinge still does.
    #[test]
    fn a_reload_only_applies_a_lid_the_file_names() {
        // Named: it applies, and the event carries that name.
        assert_eq!(
            lid_after_file(
                Some("suspend"),
                LidAction::Ignore,
                Some("ignore".to_owned())
            ),
            (LidAction::Suspend, Some("suspend".to_owned()))
        );

        // Silent: both the live policy and the announced name stand.
        assert_eq!(
            lid_after_file(None, LidAction::Ignore, Some("ignore".to_owned())),
            (LidAction::Ignore, Some("ignore".to_owned()))
        );

        // Named but not an action: the same, with the warning made by the
        // caller — this function is pure and has no log to write to.
        assert_eq!(
            lid_after_file(Some("nap"), LidAction::Blank, Some("blank".to_owned())),
            (LidAction::Blank, Some("blank".to_owned()))
        );
    }
}

#[cfg(test)]
mod icc_reload_tests {
    /// Which names a reload has to reap the ICC calibration for: a head
    /// whose previous config named a profile and whose new config names
    /// none — the `icc` key removed, or emptied (the loader normalizes an
    /// empty value to absent). Still-named, never-named and
    /// not-mentioned-at-all heads are left alone, exactly as the
    /// mirror/VRR reaps leave theirs. Free function over the config maps
    /// because `ViewportState` cannot be built in a unit test.
    fn stale_icc_names(
        previous: &std::collections::HashMap<String, crate::config::OutputConfig>,
        next: &std::collections::HashMap<String, crate::config::OutputConfig>,
    ) -> Vec<String> {
        let mut names: Vec<String> = previous
            .iter()
            .filter(|(name, prior)| {
                prior.icc.is_some()
                    && next
                        .get(*name)
                        .is_some_and(|following| following.icc.is_none())
            })
            .map(|(name, _)| name.clone())
            .collect();
        names.sort();
        names
    }

    fn config_with(icc: Option<&str>) -> crate::config::OutputConfig {
        crate::config::OutputConfig {
            icc: icc.map(str::to_owned),
            ..Default::default()
        }
    }

    #[test]
    fn a_reload_that_un_names_a_profile_reaps_its_calibration() {
        let mut previous = std::collections::HashMap::new();
        previous.insert("DP-1".to_owned(), config_with(Some("/p/dp.icc")));
        previous.insert("HDMI-A-1".to_owned(), config_with(Some("/p/hdmi.icc")));
        previous.insert("eDP-1".to_owned(), config_with(None));

        let mut next = std::collections::HashMap::new();
        // DP-1: the key is gone.
        next.insert("DP-1".to_owned(), config_with(None));
        // HDMI-A-1: still named.
        next.insert("HDMI-A-1".to_owned(), config_with(Some("/p/hdmi.icc")));
        // eDP-1: was never named, is not named now.
        next.insert("eDP-1".to_owned(), config_with(None));
        // DP-2: not mentioned before, named now — nothing to reap.
        next.insert("DP-2".to_owned(), config_with(Some("/p/dp2.icc")));

        assert_eq!(stale_icc_names(&previous, &next), vec!["DP-1"]);
    }

    #[test]
    fn a_head_the_new_file_does_not_mention_is_left_alone() {
        // Not this pass's: it reaps only a head still named by the new file
        // that stopped naming its `icc` key. A head the new block omits
        // entirely has its profile withdrawn by the dropped-head reap beside
        // the mirror/VRR ones (`unload_output_icc`), which is what the
        // replace-the-whole-map assignment below would otherwise leave
        // installed with no entry left to notice it.
        let mut previous = std::collections::HashMap::new();
        previous.insert("DP-1".to_owned(), config_with(Some("/p/dp.icc")));
        let next = std::collections::HashMap::new();
        assert!(stale_icc_names(&previous, &next).is_empty());
    }

    /// The reap in `load_config` has to run the withdrawal, in the same
    /// place and shape as the mirror/VRR ones it sits beside, and the
    /// decision itself must keep the previous-named / now-unnamed shape —
    /// not a blanket clear of every head's calibration on every reload,
    /// which would throw away a profile a reload did not touch. Pinned on
    /// the source, whole-line comments stripped: prose quoting the code
    /// must not satisfy it.
    #[test]
    fn the_reload_reap_withdraws_a_stale_profile() {
        let source = include_str!("config_apply.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let strip = |text: &str| -> String {
            text.lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let body = strip(source);

        let stale = body
            .find("let stale_icc: Vec<String> = self")
            .expect("the stale-ICC reap in load_config");
        let reap = &body[stale..];
        let detach = reap
            .find("for name in stale_mirrors")
            .expect("the mirror reap beside the ICC one");
        let decision = &reap[..detach];
        assert!(
            decision.contains("previous.icc.is_some()"),
            "only a head whose previous config named a profile is reaped"
        );
        assert!(
            decision.contains("next.icc.is_none()"),
            "only a head the new file leaves unnamed is reaped"
        );
        assert!(
            reap[..reap
                .find("self.output_config = file.outputs;")
                .expect("the outputs assignment in load_config")]
                .contains("self.clear_output_icc(&name);"),
            "the reap must withdraw the stored calibration and cube before \
             the new block replaces the old one"
        );
    }
}

#[cfg(test)]
mod reload_patch_tests {
    use super::{cursor_reload_target, hide_after_reload_ms, stale_output_names};

    /// The deadline a reload applies is the file's, guarded: absent leaves
    /// the live (runtime-set) deadline alone, a negative is refused the same
    /// way, and a named value — zero included, as the deliberate off —
    /// passes through. Passing the file value straight to `set_after_ms`
    /// cleared a runtime deadline to off on every reload that omitted the
    /// key, while the carried `config.cursor` block advertised the old one.
    #[test]
    fn a_reload_without_hide_after_ms_leaves_the_live_deadline_alone() {
        assert_eq!(hide_after_reload_ms(None), None);
        assert_eq!(hide_after_reload_ms(Some(-1)), None);
        assert_eq!(hide_after_reload_ms(Some(0)), Some(0));
        assert_eq!(hide_after_reload_ms(Some(2000)), Some(2000));

        // And the reload path goes through the guard, not around it: the
        // unconditional call is the bug, so it must not come back.
        let source = include_str!("config_apply.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        assert!(
            source.contains("hide_after_reload_ms(file.cursor.hide_after_ms)"),
            "the live deadline is set through the reload guard"
        );
        assert!(
            !source.contains("set_after_ms(file.cursor.hide_after_ms)"),
            "an absent or negative hide_after_ms must not clear the live deadline"
        );
    }

    /// Absent cursor fields keep the live triple, `enable_hyprcursor`
    /// included. The old default to `true` made every reload rebuild and
    /// preload the cursor theme in a session that had switched hyprcursor off
    /// in the config file.
    #[test]
    fn cursor_reload_target_preserves_live_values_for_absent_fields() {
        assert_eq!(
            cursor_reload_target(None, None, None, "Adwaita", 32, false),
            ("Adwaita".to_owned(), 32, false)
        );
        assert_eq!(
            cursor_reload_target(Some("Bibata"), Some(48), Some(true), "Adwaita", 32, false),
            ("Bibata".to_owned(), 48, true)
        );
        // A size the socket refuses keeps the live size here as it does in
        // the carried `config.cursor` block.
        for bad in [0, 1025, u32::MAX] {
            assert_eq!(
                cursor_reload_target(None, Some(bad), None, "Adwaita", 32, false),
                ("Adwaita".to_owned(), 32, false),
                "size {bad} must not rebuild the theme at a refused size"
            );
        }
        assert_eq!(
            cursor_reload_target(None, Some(1024), None, "Adwaita", 32, false),
            ("Adwaita".to_owned(), 1024, false)
        );
        let (theme, size, hyprcursor) =
            cursor_reload_target(Some("Adwaita"), Some(32), None, "Adwaita", 32, false);
        assert_eq!(
            (theme.as_str(), size, hyprcursor),
            ("Adwaita", 32, false),
            "a reload without enable_hyprcursor must not flip a disabled live theme back on"
        );

        let source = include_str!("config_apply.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        assert!(
            source.contains("cursor_reload_target("),
            "the cursor reload resolves through the patch helper"
        );
        assert!(
            !source.contains("enable_hyprcursor.unwrap_or(true)"),
            "an absent enable_hyprcursor must keep the live choice, not default to true"
        );
    }

    /// An unchanged reload must not rebuild the theme or mark damage; a moved
    /// theme, size or hyprcursor choice still does.
    #[test]
    fn apply_cursor_theme_skips_when_the_triple_is_unchanged() {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<crate::state::ViewportState>::try_new()
                .expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<crate::state::ViewportState>::new()
                .expect("display");
        let mut state =
            crate::state::ViewportState::new(&mut event_loop, display, None, false).expect("state");
        state.cursor_theme = crate::cursor::Theme::named("Adwaita", 24, false);

        state.needs_render = false;
        state.apply_cursor_theme("Adwaita".to_owned(), 24, false);
        assert!(
            !state.needs_render,
            "an unchanged cursor triple must not reload or repaint"
        );

        state.apply_cursor_theme("Adwaita".to_owned(), 32, false);
        assert!(
            state.needs_render,
            "a moved size reloads the theme and requests a frame"
        );

        state.needs_render = false;
        state.apply_cursor_theme("Adwaita".to_owned(), 32, false);
        assert!(
            !state.needs_render,
            "a second reload with the new values is a no-op"
        );

        state.apply_cursor_theme("Bibata".to_owned(), 32, false);
        assert!(state.needs_render, "a moved theme reloads");
    }

    fn output_with(mirror: Option<&str>, vrr: bool) -> crate::config::OutputConfig {
        crate::config::OutputConfig {
            mirror: mirror.map(str::to_owned),
            vrr: vrr.then_some(viewport_ipc::event::VrrMode::Always),
            ..Default::default()
        }
    }

    /// Which heads a reload reaps a per-head policy for: previously named,
    /// now unnamed — including a head the new block does not name at all.
    /// The dropped head is the regression: the reload replaces the whole
    /// map, so leaving it out of the reap meant its mirror/VRR policy was
    /// never withdrawn and no later reload could see the entry again.
    #[test]
    fn a_head_dropped_from_the_outputs_block_loses_its_mirror_and_vrr_policy() {
        let mut previous = std::collections::HashMap::new();
        previous.insert("DP-1".to_owned(), output_with(Some("eDP-1"), true));
        previous.insert("HDMI-A-1".to_owned(), output_with(Some("eDP-1"), true));
        previous.insert("eDP-1".to_owned(), output_with(None, true));
        previous.insert("DP-2".to_owned(), output_with(None, false));

        let mut next = std::collections::HashMap::new();
        // DP-1: still named, both policies gone.
        next.insert("DP-1".to_owned(), output_with(None, false));
        // HDMI-A-1: dropped from the block entirely.
        // eDP-1: still named, mirror still none, VRR still named.
        next.insert("eDP-1".to_owned(), output_with(None, true));
        // DP-2: still named, nothing named before or now.
        next.insert("DP-2".to_owned(), output_with(None, false));

        assert_eq!(
            stale_output_names(&previous, &next, |config| config.mirror.is_some()),
            vec!["DP-1", "HDMI-A-1"]
        );
        assert_eq!(
            stale_output_names(&previous, &next, |config| config.vrr.is_some()),
            vec!["DP-1", "HDMI-A-1"]
        );
    }

    /// A refused `layer_rules` set must not overwrite the advertised
    /// `config.layer_rules`: the panel and `config.save` read that field, so
    /// writing it before `Rules::compile` validated the set advertised (and
    /// persisted on save) rules the live set had refused, while
    /// `self.layer_rules` kept the old ones. Pinned on the source, whole-line
    /// comments stripped: prose quoting the code must not satisfy it.
    #[test]
    fn invalid_layer_rules_do_not_overwrite_the_advertised_set() {
        let source = include_str!("config_apply.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let strip = |text: &str| -> String {
            text.lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let body = strip(source);

        let start = body
            .find("if let Some(configured) = file.layer_rules")
            .expect("the layer_rules reload block");
        let block = &body[start..];
        let refused = block
            .find("Err(error) =>")
            .expect("the compile refusal arm");
        let accepted = &block[..refused];
        assert!(
            accepted.contains("Ok(rules) =>")
                && accepted.contains("self.config.layer_rules = advertised;"),
            "the advertised set is written only on the compile Ok arm"
        );
        assert!(
            accepted.find("crate::layer::Rules::compile(configured)")
                < accepted.find("self.config.layer_rules = advertised;"),
            "compiling comes before advertising, so a refused set changes neither"
        );
        let after_refused = &block[refused..];
        let end = after_refused
            .find("if file.rules.is_some()")
            .expect("the end of the layer_rules block");
        assert!(
            !after_refused[..end].contains("self.config.layer_rules"),
            "the refusal arm keeps the current advertised set"
        );
    }

    /// Every VRR reload path in `apply_config` drops a head's applied-request
    /// record (`output_vrr_wanted`), and each has to clear that surface's
    /// refusal backoff beside it: the frame path reads the remaining stamp
    /// as "measured under the current state" and would skip the re-asked
    /// policy until it ran out. Pinned on the source, comments stripped.
    #[test]
    fn vrr_reload_paths_clear_the_refusal_backoff_beside_the_wanted_record() {
        let source = include_str!("config_apply.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let strip = |text: &str| -> String {
            text.lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let body = strip(source);

        let stale = body
            .find("for name in stale_vrr")
            .expect("the stale-VRR reap");
        let stale_block = &body[stale..];
        let stale_end = stale_block
            .find("let dropped_icc")
            .expect("the end of the stale-VRR reap");
        let stale_block = &stale_block[..stale_end];
        assert!(
            stale_block.contains("self.output_vrr_wanted.remove(&name);")
                && stale_block.contains("surface.vrr_retry_at = None;"),
            "losing a head's VRR policy clears its refusal backoff with the maps"
        );

        let global = body
            .find("if let Some(vrr) = file.adaptive_sync")
            .expect("the global adaptive-sync reload");
        let global_block = &body[global..];
        let global_end = global_block
            .find("if let Some(mode) = file.decorations.as_deref()")
            .expect("the end of the global adaptive-sync reload");
        let global_block = &global_block[..global_end];
        assert!(
            global_block.contains("self.output_vrr_wanted.clear();")
                && global_block.contains("surface.vrr_retry_at = None;"),
            "clearing every wanted record clears every surface's backoff with it"
        );
    }
}
