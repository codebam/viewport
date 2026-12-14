// SPDX-License-Identifier: GPL-3.0-or-later
//
// The config file. Ports src/config.c.
//
// Every key is optional, and absence is not the same as a default: a reload
// applies only what the file actually contains, so a key left out never
// overwrites something a command-line flag set. That is why almost everything
// here is an `Option` rather than a value with a default baked in — the
// defaults live in `Config::default`, and the file is a patch over them.
//
// Unknown keys are ignored rather than refused. A config written for a later
// version has to keep working, and the alternative is a compositor that will
// not start because of a key it does not need.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Refuse a retained config `Value` over the parse-time bounds the IPC side
/// enforces (`viewport_ipc::request::config_value_error`): at most
/// `MAX_CONFIG_VALUE_BYTES` serialised bytes, nested at most
/// `MAX_CONFIG_VALUE_DEPTH` deep.
///
/// The config file and the settings overlay feed the same retained fields
/// (`theme`, `rules`, `wallpaper_options`, and each output's
/// `wallpaper_options`) that the `config.*` requests set, and they are
/// re-broadcast whole on every `notify_config` and persisted whole by
/// `config.save`. Bounding them only on the socket would leave the file —
/// the first thing read at startup — as the unbounded door. `workspaces` and
/// `layer_rules` arrive already typed (`HashMap`/`Vec` of configs compiled
/// and count-capped in `layer::Rules::compile`), and the per-output
/// `wallpaper_options` is retained the same way the page-level one is, so it
/// takes the same bound.
fn ensure_value_within_bounds(
    path: &Path,
    key: &str,
    value: &serde_json::Value,
) -> anyhow::Result<()> {
    match viewport_ipc::request::config_value_error(value) {
        Some(message) => Err(anyhow::anyhow!("{}: {key}: {message}", path.display())),
        None => Ok(()),
    }
}

/// A single `outputs` entry.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct OutputConfig {
    /// Whether the monitor is on at all.
    ///
    /// Absent leaves it as it is, which is what every config file written
    /// before this key existed means and what a block that only sets a mode
    /// means too. `false` turns the screen off — the same thing
    /// `output.configure` does, refused when it would be the last one left on.
    ///
    /// It is here because the settings panel can turn a screen off and had
    /// nowhere to write that down: everything else in this block persisted and
    /// the one setting somebody is most likely to want back the same way after
    /// a restart — a laptop panel left dark while the desk monitor is plugged
    /// in — came back on at every start.
    pub enabled: Option<bool>,
    /// Pick the highest refresh rate the mode list offers.
    pub max_refresh: Option<bool>,
    /// `WIDTHxHEIGHT` or `WIDTHxHEIGHT@RATE`.
    ///
    /// A string, and only a string. `"mode": 5` reads back as absent in C
    /// (`src/config.c:175`), so a number is not silently rounded into one.
    pub mode: Option<String>,
    pub scale: Option<f64>,
    pub transform: Option<String>,
    pub hdr: Option<bool>,
    pub x: Option<i32>,
    pub y: Option<i32>,
    /// Another physical output whose logical desktop this head scans out.
    pub mirror: Option<String>,
    /// Variable-refresh policy for this physical head.
    pub vrr: Option<viewport_ipc::event::VrrMode>,
    /// An ICC profile to load this monitor's calibration from.
    ///
    /// The `vcgt` tag is applied as a gamma ramp under whatever a night-light
    /// client asks for, which is the one part of ICC support that does not
    /// need a colour-management engine: it is a table, not a transform. See
    /// `crate::icc`. Relative paths are resolved beside the config file.
    pub icc: Option<String>,
    /// A wallpaper extension to draw this output's background with, overriding
    /// the page-level `wallpaper_extension`. Absent follows the page-level
    /// selection; an empty string is no extension (the ordinary picture
    /// wallpaper shows). The script renders in the shell, per output, so the
    /// desk can be one continuous scene or two independent ones.
    pub wallpaper_extension: Option<String>,
    /// Options handed to this output's wallpaper extension untouched, the same
    /// passthrough as the page-level `wallpaper_options`.
    pub wallpaper_options: Option<serde_json::Value>,
}

/// The keyboard block.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct KeyboardConfig {
    pub layout: Option<String>,
    pub variant: Option<String>,
    pub options: Option<String>,
    /// The xkb rules file to read, by name (`"evdev"` is the usual one). Absent
    /// lets xkb choose, which is what every desktop that does not have a
    /// reason to name one does.
    pub rules: Option<String>,
    /// The xkb model. Absent lets xkb choose, which is right for everything
    /// that is not a keyboard old enough for the difference to matter.
    pub model: Option<String>,
    pub repeat_rate: Option<i32>,
    pub repeat_delay: Option<i32>,
    /// Whether Num Lock is on when the session starts. Hyprland's
    /// `numlock_by_default`. Absent is off, which is what the seat starts with.
    ///
    /// A startup setting, not a runtime one: it latches the modifier once the
    /// keyboard is first up, and never forces it again — a reload or a later
    /// `config.keyboard` must not turn Num Lock back on over somebody who has
    /// since switched it off by hand.
    pub numlock_by_default: Option<bool>,
}

/// The cursor block.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct CursorConfig {
    pub theme: Option<String>,
    pub size: Option<u32>,
    /// Whether hyprcursor themes are consulted before XCursor ones, Hyprland's
    /// `cursor:enable_hyprcursor`. Absent is on, as it is there.
    ///
    /// The format is read when a theme written in it answers to the configured
    /// name; a name it does not answer still comes from the XCursor files, so
    /// turning this on never leaves a name unanswered that was answered before.
    pub enable_hyprcursor: Option<bool>,
    /// Milliseconds of no pointer input before the cursor is taken off the
    /// screen. Zero or absent is off, as for every other deadline here.
    ///
    /// Milliseconds rather than the seconds the idle block uses, because this
    /// deadline is a second or two and the useful settings are not whole
    /// numbers of seconds — sway spells the same setting the same way.
    pub hide_after_ms: Option<i64>,
    /// Whether keyboard focus follows the pointer. When true, moving the
    /// pointer over a window gives it the keyboard without a click.
    ///
    /// Absent is off. Threshold is the minimum pointer travel in logical
    /// pixels before focus changes — prevents focus churn from small tremors.
    pub follow_mouse: Option<bool>,
    /// Minimum distance the pointer must travel before focus changes when
    /// `follow_mouse` is on. Absent is 0 (every motion triggers a focus
    /// check).
    pub follow_mouse_threshold: Option<f64>,
    /// How many logical pixels the focus-follow hit test is inset on each
    /// side of a window's bounding box, Hyprland's
    /// `cursor:follow_mouse_shrink`. A client's shadows and decoration
    /// margins are part of the box the hover test sees, so with the shrink on
    /// focus only changes once the pointer is genuinely inside the window
    /// rather than merely over the padding around it.
    ///
    /// Absent is 0 (the whole bounding box, exactly as without this). The
    /// hover path only: clicks and the wheel still hit wherever the pointer
    /// really is, because the user aimed at it. Negative is refused — an
    /// inset of negative pixels grows the box and defeats the point.
    pub follow_mouse_shrink: Option<f64>,
    /// Whether the compositor refrains from moving the pointer on its own,
    /// Hyprland's `cursor:no_warps`. Absent is off.
    ///
    /// The warp it gates today is the workspace-switch one below. A client
    /// moving its own pointer through `wp-pointer-warp-v1`, or a script through
    /// `input.pointer`, is asking for the move rather than having it done to
    /// them, so neither is a warp this touches.
    pub no_warps: Option<bool>,
    /// Whether switching workspaces moves the pointer to the window the shell
    /// focuses there, Hyprland's `cursor:warp_on_change_workspace`. Absent is
    /// 0 (off, the pointer stays where it was).
    ///
    /// `1` warps to the centre of the focused window unless `no_warps` is set;
    /// `2` forces the warp even then. Anything above 2 is refused — there is
    /// no third behaviour to name.
    pub warp_on_change_workspace: Option<u8>,
    /// Hide the cursor when a key is pressed, and bring it back on the next
    /// pointer motion. Absent is off.
    ///
    /// Hyprland's `cursor:hide_on_key_press`, and useful for the same reason
    /// its `hide_after_ms` here is: a cursor sitting in the middle of a
    /// fullscreen video or a terminal is a thing you look at instead of the
    /// thing you are reading. This one is immediate rather than a deadline,
    /// which is what makes it work while typing.
    pub hide_on_key_press: Option<bool>,
    /// The same for a touch, Hyprland's `cursor:hide_on_touch`. A finger on a
    /// touch screen is a pointer already; the arrow beside it is not being
    /// used and does not need to be drawn.
    pub hide_on_touch: Option<bool>,
}

/// Settings libinput applies to one device.
///
/// Entries under `input` are keyed by `vendor:product:name`. The `*` entry is
/// applied first and an exact entry overrides the fields it names.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct InputConfig {
    pub tap: Option<bool>,
    pub tap_drag: Option<bool>,
    pub natural_scroll: Option<bool>,
    pub left_handed: Option<bool>,
    pub middle_emulation: Option<bool>,
    pub disable_while_typing: Option<bool>,
    /// libinput's normalized range, from -1 to 1.
    pub accel_speed: Option<f64>,
    /// `adaptive` or `flat`.
    pub accel_profile: Option<String>,
    /// `button_areas` or `clickfinger`.
    pub click_method: Option<String>,
    /// `none`, `two_finger`, `edge`, or `on_button_down`.
    pub scroll_method: Option<String>,
    /// What a scroll is multiplied by. Absent is 1.0, and Hyprland's
    /// `input:scroll_factor` is the same number.
    ///
    /// Applied to the continuous amount and the discrete steps alike, so a
    /// wheel and a touchpad on the same device move together. A negative value
    /// reverses the direction; zero is refused, because a scroll that goes
    /// nowhere looks like a broken device.
    pub scroll_factor: Option<f64>,
    /// Send discrete (wheel-like) steps for a touchpad's continuous scroll.
    /// Hyprland's `emulate_discrete_scroll`, for a client that only reads the
    /// discrete value.
    pub emulate_discrete_scroll: Option<bool>,
    /// The button scrolling is pinned to while `scroll_method` is
    /// `on_button_down`. Absent lets libinput choose, which is usually the
    /// middle button.
    ///
    /// Hyprland's `input:scroll_button`. The number is an evdev button code,
    /// not an X11 one — the middle button libinput picks by default is 274
    /// (`BTN_MIDDLE`), where X11 calls it 2 — so anything read off an X11
    /// button mapping needs translating before it lands here. Any `u32` is a
    /// legal code, and libinput refuses on the device if it is not, logging
    /// like every other refused setting. Zero disables button scrolling.
    pub scroll_button: Option<u32>,
    /// Whether the scroll button toggles scroll mode rather than having to be
    /// held. Hyprland's `input:scroll_button_lock`. Absent is off — the
    /// button is held, which is what libinput does — and it only does
    /// anything while `scroll_method` is `on_button_down` with a button set.
    pub scroll_button_lock: Option<bool>,
    /// Drag with three fingers down instead of a tap followed by a drag.
    /// Hyprland's `input:drag_3fg`. Absent is off.
    ///
    /// libinput has no separate two-setting story here: its three-finger drag
    /// replaces tap-and-drag rather than sitting beside it, so this is a
    /// user-facing alias for the same device setting `tap_drag` programs —
    /// either one set on its own wins over the default, and setting both to
    /// different values makes the last one applied (`tap_drag`) the state.
    pub drag_3fg: Option<bool>,
}

/// The `magnify` block: the screen magnifier's step and its ceiling.
///
/// Only the two numbers, because everything else about the magnifier is a
/// chord rather than a setting — it is off until somebody presses zoom-in,
/// and where it looks is wherever the pointer is. Absent is a step of 0.5 and
/// a maximum of 8.0; see [`crate::magnify`] for why those, and for what
/// happens to a file that asks for something impossible.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct MagnifyConfig {
    pub step: Option<f64>,
    pub max: Option<f64>,
}

/// The idle block.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct IdleConfig {
    pub lock_after: Option<i64>,
    pub blank_after: Option<i64>,
    /// Seconds the outputs stay black after a lock is asked for before it
    /// locks. Zero or absent is off: locking is immediate, as before.
    pub lock_delay: Option<i64>,
    /// The locker to run, or absent for the lock screen the shell draws.
    ///
    /// The one setting that decides what locking means anywhere — see
    /// `crate::lock::Mode`, which every path that locks reads and which is the
    /// only place that reads this.
    pub lock_command: Option<String>,
    /// Seconds of inactivity before the panel starts to dim, ramping the
    /// brightness down toward `dim_floor` by `blank_after`. Zero or absent is
    /// off. See `crate::idle::Settings::dim_level`.
    pub dim_after: Option<i64>,
    /// The brightness the dim ramps down to, 0..1. Absent is 0 (fully dark by
    /// the end of the window).
    pub dim_floor: Option<f64>,
}

/// The `notifications` block.
///
/// What a notification that names no sound of its own sounds like. The keys
/// are the specification's two sound hints, spelled the way every other key
/// here is, and a sender that sets either hint overrides them for its own
/// notification — see `crate::notification::sound`.
///
/// Absent is silence, which is what this compositor did before it could play
/// anything at all. There is deliberately no built-in default sound: the
/// freedesktop sound theme has no notification event, so a name picked here
/// would be one distribution's choice imposed on everyone else's.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct NotificationsConfig {
    /// A path to a sound file, played as given.
    pub sound_file: Option<String>,
    /// A name from the sound naming specification, resolved against the
    /// installed sound theme — `"message-new-instant"`, `"bell"`.
    ///
    /// Ignored when `sound_file` is set, for the reason `Sound::from_config`
    /// gives: a path always resolves and a name may resolve to nothing.
    pub sound_name: Option<String>,

    /// How many notifications the centre keeps after their popups have gone.
    ///
    /// Absent is 50. Zero turns the record off: a popup is drawn and then it
    /// is nothing, which is what this compositor did before it kept any, and
    /// what a session that would rather not have a list of everything that
    /// notified it asks for.
    ///
    /// The setting applies on reload, so lowering it drops the oldest entries
    /// there and then rather than at the next restart.
    pub history: Option<usize>,

    /// Whether notification popups are suppressed by hand — the same switch
    /// the bar draws and `Mod4+Shift+i` presses, persisted so it survives a
    /// restart.
    ///
    /// The shell draws the popups, so this is carried to it in the `config`
    /// event rather than acted on here; what the compositor keeps it for is
    /// `config.save`, which writes the runtime copy into `settings.json`.
    /// Absent is off, and a fullscreen window or an active screencast
    /// suppresses popups on its own without touching this choice.
    pub dnd: Option<bool>,
}

/// The `gaps` block.
///
/// The shell spaces windows with a pair of CSS custom properties: the inner
/// gap between adjacent windows, and the outer gap at the edge of the output.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GapsConfig {
    /// Pixels between adjacent windows, as sway's `gaps.inner`. Absent keeps
    /// the shell's own default, which is 8.
    pub inner: Option<i32>,
    /// Extra pixels around the edge of the output, added *outside* the inner
    /// gap — sway's `gaps.outer`. So the space where the desktop meets the
    /// screen edge is `inner + outer`, while between two windows it is still
    /// just `inner`. Absent means 0 (the edge is only the inner gap).
    pub outer: Option<i32>,
    /// When true and a workspace holds exactly one window that fills the tiling
    /// area, only the outer gap is applied and the inner one is dropped — so a
    /// lone window does not get a large border on its empty workspace. Sway's
    /// `smart_gaps`. In the scrolling layout a lone column narrower than the
    /// output does not reach the screen edge to begin with and keeps both gaps.
    /// Absent means off (a single window keeps both gaps).
    pub smart: Option<bool>,
}

/// Policy for one of the shell's positive numbered workspaces.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceConfig {
    /// Preferred output connector. The shell decides when that output exists.
    pub output: Option<String>,
    /// Layout model for this workspace; absent inherits the global `layout`.
    pub layout: Option<String>,
    /// Tiling arrangement for this workspace; absent inherits `tiling_mode`.
    pub tiling_mode: Option<String>,
    /// Gap fields override the corresponding global fields.
    pub gaps: GapsConfig,
    /// Keep this workspace even when it is empty. Hyprland's `persistent`.
    ///
    /// Without it an empty workspace a bar or a command created is removed
    /// again, which is what stops a session accumulating numbers nobody uses;
    /// with it the space stays, which is what a workspace a bar is watching
    /// needs.
    pub persistent: Option<bool>,
    /// The name a freshly created workspace takes. Hyprland's `default_name`.
    ///
    /// Only a name the workspace does not already have: a session file, a
    /// command or `ext-workspace-v1` that named it wins, because that is
    /// somebody saying what it is rather than a default.
    pub default_name: Option<String>,
    /// A command to run when the workspace is created and empty. Hyprland's
    /// `on-created-empty`, for a dashboard or a terminal that belongs there.
    pub on_created_empty: Option<String>,
    /// Draw no border around the windows on this workspace. Hyprland's
    /// `no_border`. Absent is off — the global `border` block stands.
    pub no_border: Option<bool>,
    /// Draw the windows on this workspace with square corners. Hyprland's
    /// `no_rounding`. Absent is off — the global radius stands. The shell
    /// squares the frame and tells the compositor not to crop the client, the
    /// same pair the smart radius uses.
    pub no_rounding: Option<bool>,
    /// Draw no decorations around this workspace's windows. Hyprland's
    /// `decorate`, which is the umbrella over the border, the shadow and the
    /// groupbar: absent or true leaves each to its own setting, false turns
    /// them all off. Rounding stays its own rule, as it is there, so
    /// `decorate: false` with `no_rounding: false` is a borderless window with
    /// rounded corners.
    pub decorate: Option<bool>,
    /// Where floating windows on this workspace may be placed, as the space
    /// between them and the reserved area's edges. Hyprland's `float_gaps`,
    /// with its `css_gaps` spelling: one number for every side, two for
    /// vertical and horizontal, three for top/horizontal/bottom, or four for
    /// top/right/bottom/left.
    ///
    /// Only placement: a window centred or clamped by the shell uses this
    /// inset, and a window given a rectangle by a rule or by the user's own
    /// drag keeps it.
    pub float_gaps: Option<viewport_ipc::event::CssGaps>,
    /// The animation a switch to this workspace runs, by name. Hyprland's
    /// per-workspace `animation` rule: the names are the styles the `motion`
    /// block's `workspaces` leaf accepts (`fade`, `slide`, `slidefade`), and
    /// absent keeps whatever that leaf says.
    pub animation: Option<String>,
    /// The layout's own options for this workspace. Hyprland's `layout_opts`,
    /// which are the layout's vocabulary rather than the compositor's: a
    /// string map carried to the shell and handed to the layout on this
    /// workspace — a built-in one, or a `layout_extensions` script — so a
    /// layout can be configured per workspace. Absent means the layout's
    /// defaults.
    pub layout_opts: Option<std::collections::HashMap<String, String>>,
}

/// The `border` block.
///
/// The frame the shell draws around a window. Read on both sides: the shell
/// draws the corner, and the compositor crops the client to it — a rounded
/// border with a square client over it is a border that is not there.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct BorderConfig {
    /// The corner radius in logical pixels, on the outside of the border.
    /// Absent keeps the shell's own default, which is `--radius` (6). Zero is
    /// square corners, and turns the cropping off along with them.
    pub radius: Option<i32>,
    /// How thick the border is, in logical pixels. Absent keeps the shell's
    /// own default of 2. Zero is no border at all — the windows then meet the
    /// gap between them directly, which is a desktop that separates windows by
    /// space rather than by a line.
    ///
    /// The compositor reads it for the same reason it reads the radius: the
    /// client's corner is the outer one less the border, so a thicker border
    /// is a tighter curve on the surface inside it.
    pub width: Option<i32>,
    /// Square the corners of a workspace's lone window, the way `gaps.smart`
    /// drops its inner gap — sway's `smart_borders` for the same window.
    ///
    /// Absent is off, and it is its own setting: `gaps.smart` says nothing
    /// about it. It used to follow `gaps.smart`, on the argument that smart
    /// gaps push that window against the edge of the screen, where a rounded
    /// corner is a notch of wallpaper in the corner of the monitor. The
    /// argument holds and the default did not — a radius that had been asked
    /// for went unhonoured on every desktop with one window on it and came
    /// back when a second one opened, which reads as a broken setting rather
    /// than as a rule. Ask for it with `smart: true`; `docs/configuration.md`
    /// has the long version.
    pub smart: Option<bool>,
    /// Drift the focused window's border colour slowly through dim, low-
    /// saturation hues, for an OLED panel. A bright saturated border held in
    /// one place while a window stays focused is a static shape that ages the
    /// subpixels under it; this keeps the border dim and keeps its hue moving
    /// so no one subpixel carries the load. Absent is off. The shell renders
    /// it, so it works under every renderer.
    pub animated: Option<bool>,
}

/// The `motion` block: how the shell animates.
///
/// The shell's motion has always been a stylesheet — `--anim`, `--anim-slow`
/// and `--ease` in `data/shell/shell.css` — which is the right answer for a
/// desktop that is a web page, and had no key that reached it. Tuning a
/// duration meant shipping a stylesheet, and `prefers-reduced-motion` was the
/// only switch. This is the key.
///
/// Deliberately a small vocabulary rather than Hyprland's per-category tree.
/// The categories there name the shapes a compositor draws — a border, a
/// shadow, a workspace slide — and this desktop draws none of them in the
/// compositor: the shell owns every transition and names them in CSS. What
/// travels is the pace and the curve; the shell keeps the decision of what
/// moves.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct MotionConfig {
    /// Whether anything animates. Absent is on; `false` is the same as the
    /// system's reduced-motion setting, for a desk whose session cannot set it.
    pub enabled: Option<bool>,
    /// The ordinary transition, in milliseconds. Absent leaves the shell's own
    /// 180.
    pub duration: Option<f64>,
    /// The slower one — entrances and larger moves. Absent leaves 320.
    pub slow: Option<f64>,
    /// The easing, as any CSS timing function: a `cubic-bezier(...)`, a
    /// `steps(...)`, or one of the keywords. Absent leaves the shell's own
    /// cubic-bezier.
    pub ease: Option<String>,
    /// The root curve as four numbers — `x1, y1, x2, y2` — for a desk that
    /// would rather not write the function out. Wins over `ease` when both are
    /// present, because a curve written as numbers is the more specific form.
    pub bezier: Option<[f64; 4]>,
    /// The default for the categories below: a field they do not name
    /// inherits from here, then from this block's own root fields.
    pub windows: Option<MotionCategory>,
    /// Windows arriving — a new window, or one coming back on screen.
    pub windows_in: Option<MotionCategory>,
    /// Windows leaving — a close, Hyprland's `windowsOut`. The surface is gone
    /// before the shell hears of the close, so this leaf is the compositor's
    /// to draw: it keeps the last frame it drew of the window and fades that
    /// out, rather than asking the page to animate a window it no longer has.
    pub windows_out: Option<MotionCategory>,
    /// Windows moving — the slide a relayout animates, Hyprland's
    /// `windowsMove`.
    pub windows_move: Option<MotionCategory>,
    /// Workspaces arriving and leaving — what a switch animates.
    pub workspaces: Option<MotionCategory>,
    /// The shell's own layers — the bar arriving, a notification, a panel or
    /// the screen-share dialog opening. Hyprland's `layers` leaf, which on this
    /// desktop is the shell drawing itself rather than a layer-shell client.
    pub layers: Option<MotionCategory>,
    /// The frame around a window changing colour — focus moving, in practice.
    /// Hyprland's `border` leaf. A flat border has no angle to rotate, so
    /// `borderangle` and `shadowangle` do not exist here.
    pub border: Option<MotionCategory>,
    /// The dimming of an inactive window easing in and out rather than
    /// snapping, Hyprland's `fadeDim`. The opacity multiplier the compositor
    /// applies is animated over this leaf when a window's active state changes.
    pub fade_dim: Option<MotionCategory>,
    /// A popup fading in, Hyprland's `fadePopups`. Popups are compositor-drawn
    /// here, so this leaf is the compositor's to apply, like `windowsOut`.
    pub fade_popups: Option<MotionCategory>,
}

/// One leaf of the motion tree.
///
/// Hyprland's `animation` block, in this file's shape: a named style, a pace,
/// and either a curve or a spring. Every field is optional and absent ones
/// inherit — first from `motion.windows`, then from the `motion` block's own
/// `duration` and `ease` — so a desk that only wants popin openings writes
/// one line.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct MotionCategory {
    /// The named style. Windows in accept `fade`, `popin`, `zoom`, `slide`,
    /// `slidefade`, and `gnomed`; workspaces accept `fade`, `slide` and
    /// `slidefade`. An unknown name inherits.
    pub style: Option<String>,
    /// Milliseconds, as the root's `duration` is.
    pub duration: Option<f64>,
    /// A CSS timing function, as the root's `ease` is.
    pub ease: Option<String>,
    /// The same curve as four numbers, `x1, y1, x2, y2`.
    pub bezier: Option<[f64; 4]>,
    /// A physical spring, which overrides both the duration and the curve for
    /// this category. Ignored by a category whose animation cannot spring —
    /// the shell says which those are.
    pub spring: Option<MotionSpring>,
    /// Whether this category animates at all. Absent inherits.
    pub enabled: Option<bool>,
}

/// A spring, in the terms the physics uses.
///
/// `mass`, `stiffness` and `damping` are the same three numbers the reference
/// implementation integrates: a heavier or stiffer spring is faster, and a
/// damping of `2 * sqrt(stiffness * mass)` is critical (no overshoot). Absent
/// fields default to 1, 400 and 40, which is a quick, critically damped
/// settle.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct MotionSpring {
    pub mass: Option<f64>,
    pub stiffness: Option<f64>,
    pub damping: Option<f64>,
}

/// The `group` block: how tabbed and stacked containers take new windows.
///
/// A tabbed or stacked container *is* a group here — one child on screen, the
/// rest behind a strip of titles — so this is the one setting Hyprland's
/// `group:auto_group` maps to. The shell owns the tree, and the compositor has
/// no groups at all, so the whole block is carried across rather than acted
/// on here.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct GroupConfig {
    /// Whether a window opened from inside a group joins it.
    ///
    /// Absent keeps the behaviour this has always had, which is a third
    /// state: the new window joins when the group's axis matches the pending
    /// split and splits beside the group otherwise. `Some(true)` always
    /// joins — `group:auto_group = true`; `Some(false)` always splits beside,
    /// which is Hyprland's default.
    pub auto_group: Option<bool>,
    /// Whether dragging a window onto an unlocked group makes it one of the
    /// group's windows. Hyprland's `group:drag_into_group`, whose default is
    /// on; absent here leaves that default.
    pub drag_into_group: Option<bool>,
    /// Whether a group can be dragged onto another group to merge the two.
    /// Hyprland's `group:merge_groups_on_drag`, on by default; the group's
    /// tab strip is the groupbar it is dragged by.
    pub merge_groups_on_drag: Option<bool>,
    /// Whether moving a window to another workspace joins it to that
    /// workspace's solitary unlocked group. Hyprland's
    /// `group:group_on_movetoworkspace`, off by default.
    pub group_on_movetoworkspace: Option<bool>,
}

/// Compositor-side opacity multipliers.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct OpacityConfig {
    /// Multiplier for the focused window.
    pub active: Option<f64>,
    /// Multiplier for windows without keyboard focus.
    pub inactive: Option<f64>,
    /// Multiplier used instead of active/inactive while fullscreen.
    pub fullscreen: Option<f64>,
}

/// The `clock` block.
///
/// The bar's clock and the calendar under it. The shell had neither of these
/// as settings: it passed the literal `"en-US"` to `toLocaleDateString` and
/// assembled the time out of `getHours()`, so every desk in the world read an
/// American date and a 24-hour clock whether or not that is how it writes one.
///
/// Nothing here is validated beyond its type. A language tag the engine has no
/// data for is the engine's business — it falls back to the system locale and
/// says so in the shell's console — and a format string is a template the page
/// expands, not a thing the compositor can be wrong about.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct ClockConfig {
    /// A BCP 47 language tag — `"de-DE"`, `"ja-JP"`, `"en-GB"` — used for the
    /// month and weekday names, the order the date is written in, and the day
    /// the calendar's week starts on.
    ///
    /// Absent is the locale the engine itself runs under, which is what
    /// `LANG` and friends already say. That is the answer somebody who has set
    /// up their system expects, and it is the one this had no way of giving.
    pub locale: Option<String>,
    /// True for a twelve-hour clock with an AM/PM after it, false for a
    /// twenty-four-hour one. Absent is whichever the locale writes, so a desk
    /// that only wants its own convention sets `locale` and nothing else.
    pub hour12: Option<bool>,
    /// A strftime-style template for the whole module — `"%a %d %b  %H:%M"` —
    /// when the shipped shape is not the wanted one.
    ///
    /// A string rather than more booleans because the thing people change is
    /// the *arrangement*: the seconds, the week number, the date after the
    /// time rather than before it, no leading glyph. Every flag that could be
    /// added here would be a worse spelling of one line of `date(1)`, and the
    /// list would never be finished. The locale-dependent conversions in it —
    /// `%A`, `%B`, `%p`, `%x` — still go through `locale`, so a template is a
    /// layout and not a second place to write English.
    ///
    /// Absent draws the shipped shape: the clock glyph, then the date and time
    /// as the locale writes them.
    pub format: Option<String>,
}

/// The corner the shell rounds a window to when the config says nothing:
/// `--radius` in `data/shell/shell.css`, which is what `.window` inherits.
///
/// Named here because the compositor needs the same number the page used —
/// it crops the client to that corner — and a shell that has not sent a
/// config yet has already drawn one. Keep it in step with the stylesheet.
pub const DEFAULT_BORDER_RADIUS: i32 = 6;

/// The thickness of `.window`'s border in the same stylesheet, when the config
/// says nothing.
///
/// The radius in the config is the one on the *outside* of the border, which
/// is where a person looking at the screen sees the corner. The client sits
/// inside the border, so its own corner is this much tighter — the rule CSS
/// applies to a padding box, done on this side because the compositor is what
/// cuts the client.
pub const DEFAULT_BORDER_WIDTH: i32 = 2;

/// One entry in a `bar_items` override: either a module the bar already knows
/// how to draw, or an extra widget.
///
/// Untagged, so a config file writes a bare string for a module (`"net"`) or
/// an object for a widget (`{"type":"disk",...}`). The shell builds the whole
/// right side of the bar from the list, in order — which is how a widget ends
/// up anywhere the built-ins can sit, not just after them.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum BarItemConfig {
    /// A module the bar draws by default: `mode`, `clock`, `cpu`, `memory`,
    /// `load`, `disk` or `net`.
    Module(String),
    /// An extra widget, taking the same options as a `bar_widgets` entry.
    Widget(BarWidgetConfig),
}

/// One extra bar widget, beyond the modules the bar ships with.
///
/// The default bar is untouched: nothing here changes what it draws, it only
/// lets a config file add to it, one widget per entry. Tagged on `type`, so a
/// config file names the kind and then the options that kind takes.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum BarWidgetConfig {
    /// Free space on a particular mount. `path` defaults to `/` when absent.
    ///
    /// The free and total bytes are sampled by the compositor, like the bar's
    /// own disk module — the page cannot read statvfs any more than it can
    /// read /proc.
    #[serde(rename = "disk")]
    Disk {
        /// The mount point to report, e.g. `"/home"` or `"/mnt/data"`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    /// Current conditions for a location. Only this widget is fetched by the
    /// shell, which talks to a public weather service; the compositor has
    /// nothing to sample for it.
    #[serde(rename = "weather")]
    Weather {
        /// A place the weather service can find, e.g. `"New York"`. Absent is
        /// no widget worth drawing, so the shell shows nothing for it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        location: Option<String>,
    },
    /// The default audio sink's volume and mute state, sampled by the
    /// compositor from the session's PipeWire over `wpctl`.
    #[serde(rename = "volume")]
    Volume,
    /// The default audio source's (microphone) volume and mute state, sampled
    /// by the compositor over `wpctl`, like `volume` but reading
    /// `@DEFAULT_AUDIO_SOURCE@`.
    #[serde(rename = "mic")]
    Mic,
    /// What is playing, over MPRIS, with the buttons to drive it.
    ///
    /// Sampled by the compositor because the page has no bus — and only when
    /// this widget is on the bar: a desktop with no media widget does not
    /// follow every player on the session.
    #[serde(rename = "mpris")]
    Mpris,
    /// Charge and charging state, from UPower, plus a click that opens the
    /// power-profile picker.
    ///
    /// Sampled by the compositor because the page has no bus — and only when
    /// this widget is on the bar. Lid policy can still talk to UPower without
    /// one.
    #[serde(rename = "battery")]
    Battery,
    /// Subscription rate limits for Claude or OpenAI, or the credit balance
    /// for OpenRouter. Credentials are read from the named environment
    /// variable by the compositor and are never sent to the shell.
    #[serde(rename = "ai")]
    Ai {
        provider: AiProvider,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token_env: Option<String>,
        /// OpenAI's ChatGPT account id when the OAuth token belongs to more
        /// than one account. Ignored by the other providers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account_id_env: Option<String>,
    },
    /// A widget drawn by a user script loaded from `widget_extensions`.
    #[serde(rename = "custom")]
    Custom {
        /// The name registered by the script.
        name: String,
        /// Passed through to the script unchanged.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        options: Option<serde_json::Value>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AiProvider {
    Claude,
    Openai,
    Openrouter,
}

impl AiProvider {
    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Openai => "openai",
            Self::Openrouter => "openrouter",
        }
    }

    pub fn token_env(self) -> &'static str {
        match self {
            Self::Claude => "CLAUDE_CODE_OAUTH_TOKEN",
            Self::Openai => "OPENAI_ACCESS_TOKEN",
            Self::Openrouter => "OPENROUTER_API_KEY",
        }
    }

    pub fn usage_url(self) -> &'static str {
        match self {
            Self::Claude => "https://api.anthropic.com/api/oauth/usage",
            Self::Openai => "https://chatgpt.com/backend-api/wham/usage",
            Self::Openrouter => "https://openrouter.ai/api/v1/credits",
        }
    }
}

/// What `background_terminal` was set to.
///
/// Two shapes because there are two things people mean by it: `true` is "the
/// terminal I already have configured", and a string is a command line for
/// when the point is the program inside it rather than the terminal — which is
/// the usual case, because the wallpaper is never typed into.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum BackgroundTerminal {
    Enabled(bool),
    Command(String),
}

/// What the file says. Everything optional; see the module comment.
/// The `render` block.
///
/// Hyprland's `render:` options, as far as this compositor implements them.
/// Unknown keys inside the block are ignored like everywhere else, so a config
/// written for a newer version still starts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct RenderConfig {
    /// `render:cm_enabled` — whether the colour management pipeline runs at
    /// all. Off means no `wp_color_management_v1` global, no ICC transform and
    /// no HDR: every client is sRGB and every output is driven as sRGB. Hyprland
    /// needs a restart for this, and so does this compositor, because a global
    /// cannot be taken back from clients that already bound it.
    pub cm_enabled: Option<bool>,

    /// `render:cm_auto_hdr` — switch an output into HDR while a fullscreen
    /// window asks for it. `0` off, `1` switch to HDR, `2` switch to HDR with
    /// the display's EDID primaries.
    ///
    /// Absent is `1`, Hyprland's default. This compositor draws HDR as BT.2020
    /// whatever the display's EDID says, so `2` behaves as `1` and says so in
    /// the log when it switches. Only the switch this makes is undone when the
    /// window leaves: a display in HDR because somebody asked for it stays in
    /// HDR. A window with a `no_auto_hdr` rule never causes a switch.
    pub cm_auto_hdr: Option<i64>,

    /// `render:cm_sdr_eotf` — what SDR content is assumed to be encoded with
    /// when the client declares no image description. `"default"` and
    /// `"srgb"` are the protocol's own answer, `"gamma22"` treats undeclared
    /// buffers as a pure 2.2 power curve, and `"gamma22force"` treats declared
    /// sRGB that way too — for sources that write gamma 2.2 into an sRGB
    /// buffer and mean the pure curve.
    ///
    /// Absent is `"default"`. An output with an ICC profile always assumes
    /// sRGB, because the profile's cube maps sRGB into that panel.
    pub cm_sdr_eotf: Option<String>,
}

impl RenderConfig {
    /// The mode Hyprland documents, clamped to its range.
    ///
    /// Clamped rather than refused: a number out of range is not the typo a
    /// misspelt name is, and Hyprland's own table is `[0 - 2]`. Out of range
    /// gets the nearest of the three behaviours, with a warning.
    /// Whether the pipeline runs. Absent is on, Hyprland's default.
    pub fn enabled(&self) -> bool {
        self.cm_enabled.unwrap_or(true)
    }

    pub fn auto_hdr(&self) -> u8 {
        self.cm_auto_hdr.unwrap_or(1).clamp(0, 2) as u8
    }

    /// The SDR assumption this block names, if any.
    ///
    /// An unknown name keeps the protocol default with a warning rather than
    /// refusing the file: a desk that misspells this should still start.
    pub fn sdr_eotf(&self) -> Option<viewport_vulkan::color::SdrEotf> {
        use viewport_vulkan::color::SdrEotf;
        let name = self.cm_sdr_eotf.as_deref()?;
        match name {
            "default" | "srgb" => Some(SdrEotf::Srgb),
            "gamma22" => Some(SdrEotf::Gamma22),
            "gamma22force" => Some(SdrEotf::Gamma22Force),
            other => {
                tracing::warn!(
                    "unknown render.cm_sdr_eotf {other:?}; expected default, gamma22, gamma22force or srgb"
                );
                Some(SdrEotf::Srgb)
            }
        }
    }
}

/// Miscellaneous policy, Hyprland's `misc` block.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct MiscConfig {
    /// Whether to prompt when a window stops responding, Hyprland's
    /// `misc:enable_anr_dialog`. Absent is on. The compositor pings each
    /// mapped window and, when one goes quiet past a deadline, asks the shell
    /// to show a wait-or-force-quit dialog. Off, a quiet window is left alone.
    pub enable_anr_dialog: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct File {
    /// The page the desktop draws, as `--url` takes it: a path or a URL.
    ///
    /// Resolved like `--url` when the file is read, and subject to the same
    /// origin policy — `file:` and loopback `http(s)` by default, a remote
    /// origin only with `VIEWPORT_ALLOW_REMOTE_SHELL=1`. See
    /// [`ensure_shell_url_allowed`].
    pub url: Option<String>,
    /// Whether `url` spans every monitor rather than taking the first and
    /// leaving the rest to the shipped desktop. See `shell_client::plan_shells`.
    pub url_span: Option<bool>,
    /// Draw a terminal as the wallpaper: `true` for the configured
    /// `terminal`, or a command line of its own.
    ///
    /// It is never given keyboard or pointer input — see
    /// `crate::background`, which explains why that is deliberate and not a
    /// missing feature.
    pub background_terminal: Option<BackgroundTerminal>,
    /// An image or a video to draw as the wallpaper: a path, or a URL of its
    /// own.
    ///
    /// The shell paints the desktop background, so this is carried across to
    /// it rather than drawn here — see `crate::state::apply_config`. A video
    /// is recognised by the shell from the URL's extension and played in an
    /// element of its own; the compositor's part is the same either way. An
    /// empty string is "no wallpaper", which is how a file takes one away
    /// again without the key having to be a nullable string that also means
    /// absent.
    pub wallpaper: Option<String>,
    /// How that wallpaper is fitted to the screen: `fill`, `fit`, `stretch`,
    /// `center` or `tile`. Absent is `fill`, which is what a wallpaper is
    /// almost always meant to do.
    ///
    /// The names are stylix's `imageScalingMode`, so a themed NixOS session
    /// can hand its setting over unchanged. A video cannot repeat, so the
    /// shell fills the screen for `tile`; see [`parse_wallpaper_mode`].
    pub wallpaper_mode: Option<String>,
    /// The name of a [`Self::wallpaper_extensions`] script to draw the
    /// wallpaper with, instead of a picture/film/colour. Absent means the
    /// ordinary wallpaper path. The script renders in the shell, so it works
    /// under every compositor renderer (Vulkan included).
    pub wallpaper_extension: Option<String>,
    /// Options handed to the selected wallpaper extension untouched. The
    /// compositor never reads it; the script does.
    pub wallpaper_options: Option<serde_json::Value>,
    /// The OLED drive-budget guard for wallpaper extensions: `off`, `warn`
    /// (the default) or `refuse`. When an extension is applied the shell
    /// samples it and measures the panel-drive budgets; `warn` logs a frame
    /// that blows them, `refuse` also takes the extension down. The shell does
    /// the measuring; the compositor only carries the mode.
    pub wallpaper_oled_guard: Option<String>,
    /// Which engine draws the shell: `wpe`, `webkitgtk`, `chromium`, `cef`,
    /// `servo` or `servoshell`.
    /// See `crate::shell_backend`.
    pub shell_backend: Option<String>,
    pub fallback: Option<String>,
    pub timeout_ms: Option<i64>,
    pub terminal: Option<String>,
    pub menu: Option<String>,
    pub startup: Option<String>,

    /// Environment variables for this session and everything it starts.
    ///
    /// Hyprland's `env`, and the gap it filled was real: the variables this
    /// desktop sets for itself — `XDG_CURRENT_DESKTOP`, the portal's
    /// `WAYLAND_DISPLAY` — were not adjustable, and neither was anything a
    /// toolkit needs to be told (`MOZ_ENABLE_WAYLAND`, `QT_QPA_PLATFORM`, an
    /// `EDITOR`). Applied before any backend is opened, so the compositor
    /// itself sees them, and passed explicitly to every child rather than
    /// left to inheritance, so a value changed on reload reaches the next
    /// program started.
    ///
    /// The dedicated `gpu`, `pixel_format` and `cross_gpu` keys still win for
    /// the variables they own, and so does the matching command-line flag:
    /// those validate, and a typo there is a message rather than a session
    /// running on the wrong card.
    pub env: Option<std::collections::HashMap<String, String>>,

    pub layout: Option<String>,
    /// User layout scripts, keyed by the name they register with the shell.
    /// Relative paths are resolved beside this config file by [`load`].
    pub layout_extensions: Option<std::collections::HashMap<String, String>>,
    /// User widget scripts, keyed by the name they register with the shell.
    /// Relative paths are resolved beside this config file by [`load`].
    pub widget_extensions: Option<std::collections::HashMap<String, String>>,
    /// User wallpaper scripts, keyed by the name they register with the shell.
    /// Relative paths are resolved beside this config file by [`load`]. The
    /// selected one is named by [`Self::wallpaper_extension`].
    pub wallpaper_extensions: Option<std::collections::HashMap<String, String>>,
    /// User notification scripts, keyed by the name they register with the
    /// shell. Relative paths are resolved beside this config file by [`load`].
    /// The selected one is named by [`Self::notification_extension`].
    pub notification_extensions: Option<std::collections::HashMap<String, String>>,
    /// The name of a [`Self::notification_extensions`] script to draw or filter
    /// notification popups with. Absent means the shell's own popups.
    pub notification_extension: Option<String>,
    /// User shell extensions discovered from `$XDG_CONFIG_HOME/viewport/extensions/`
    /// (or custom directories) with live hot-reload.
    pub extensions: ExtensionsConfig,
    pub logo: Option<bool>,
    pub tutorial: Option<bool>,
    pub bar: Option<String>,
    /// Whether the floating `auto` bar blurs the windows behind it.
    ///
    /// Absent is on, which is what the bar has always done: under `bar:
    /// "auto"` the bar is only up while Mod4 is held, so there is nothing
    /// opaque behind it and the windows it covers are glass. False leaves it
    /// flat — the windows under it stay sharp and the compositor draws no
    /// framebuffer effect for it. The docked and hidden modes blur nothing
    /// whatever this says, so it only matters for `bar: "auto"`.
    pub bar_blur: Option<bool>,

    /// Whether the compositor claims the system tray.
    ///
    /// Absent is on. False and it claims neither `StatusNotifierWatcher` nor a
    /// host name, which is what a session that would rather run waybar's tray
    /// — or one that wants no tray at all — asks for. The setting is applied
    /// on reload as well as at startup: turning it off releases the names and
    /// empties the bar, and applications see the tray go away exactly as they
    /// would if this program had exited.
    pub tray: Option<bool>,

    /// How many things the clipboard keeps.
    ///
    /// Absent is 25. Zero turns the history off: nothing is read, nothing is
    /// kept, and the picker has nothing to show — which is what a session that
    /// would rather run cliphist, or one that does not want a copy of every
    /// password that passes through the clipboard, asks for.
    ///
    /// Only the clipboard and only text. Recording the primary selection would
    /// mean an entry for every word dragged over with a mouse, and an image is
    /// megabytes with nowhere to draw it.
    pub clipboard_history: Option<usize>,

    /// Which icon theme a tray item's icon name is resolved against.
    ///
    /// Absent is `hicolor`, which is searched in any case — this is the theme
    /// searched *before* it. There is no way to ask a Wayland session what its
    /// icon theme is; GTK keeps it in dconf and Qt in an ini file, and neither
    /// is a thing a compositor should be reading.
    pub icon_theme: Option<String>,

    /// Whether Mod4+h and Mod4+l — and the other directional focus keys —
    /// may step onto the next monitor once there is nothing left to reach on
    /// this one.
    ///
    /// True is the long-standing behaviour and stays the default. False keeps
    /// focus on the monitor it is on, which is what someone wants when the
    /// rightmost window on the left screen is one keypress away from losing
    /// their place entirely.
    pub focus_crosses_outputs: Option<bool>,

    /// How the tiling tree arranges itself: `"manual"`, `"master-stack"`,
    /// `"spiral"`, `"bsp"` or `"grid"`. Absent is `"manual"`.
    ///
    /// Carried across to the shell rather than acted on: the compositor has no
    /// layout, so what an arrangement *is* belongs there.
    pub tiling_mode: Option<String>,

    /// Rules for positive numbered workspaces, keyed by their number.
    /// Presence replaces the prior rule set on reload; an empty object clears it.
    pub workspaces: Option<std::collections::HashMap<u32, WorkspaceConfig>>,

    pub dark_mode: Option<bool>,

    /// Game mode: strip shell animations, hide the bar and pause the wallpaper
    /// drift while gaming, cutting compositing overhead and distraction. The
    /// shell does the work; the compositor carries the flag and the toggle.
    /// Absent is off.
    pub game_mode: Option<bool>,

    /// Draw the built-in lock screen as a translucent scrim over the wallpaper
    /// instead of an opaque cover. The shell hides the desktop furniture
    /// (windows, bar, taskbar, notifications, open pickers) while locked so
    /// nothing sensitive shows through — only the wallpaper, which is not
    /// sensitive. Absent is off (the lock screen covers everything opaquely,
    /// the fail-closed default). Only meaningful with the built-in lock screen.
    pub lock_transparent: Option<bool>,

    /// How many bits per colour channel a scanout buffer carries: `"8"`,
    /// `"10"`, or `"auto"`. Absent is `"auto"`.
    ///
    /// See [`parse_pixel_format`] for what each one does.
    pub pixel_format: Option<String>,

    /// Which graphics card renders and, on a single-GPU machine, scans out.
    ///
    /// Matched as a substring of the device path, so `"card1"`, `"renderD129"`
    /// and a whole `/dev/dri/by-path/...` all work. Absent lets the compositor
    /// rank the cards itself, which prefers one that a Vulkan device actually
    /// exposes and then whatever the seat calls primary.
    ///
    /// The setting exists because on a hybrid laptop the ranking cannot decide
    /// for you: the integrated GPU is the battery answer and the discrete one
    /// is the frames answer, and that is a preference, not something readable
    /// off the hardware. Every card is opened either way — this names the one
    /// clients allocate against and the one the shell draws on.
    pub gpu: Option<String>,

    /// What clients are told to allocate against when there is more than one
    /// card: `"native"` or `"portable"`. Absent is `"native"`.
    ///
    /// See [`crate::multigpu::CrossGpu`] for what each one costs. Nothing on a
    /// machine with one card.
    pub cross_gpu: Option<String>,

    pub adaptive_sync: Option<bool>,
    pub vt_switching: Option<bool>,

    /// Whether the on-screen keyboard is allowed to raise itself, and if not,
    /// whether `Mod4+Shift+k` still can: `"auto"`, `"manual"` or `"off"`.
    /// Absent is `"auto"`. See [`OskMode`] for what each one means and why a
    /// boolean was not enough, and `ViewportState::sync_osk_wanted` in
    /// `input.rs` for how `"auto"` decides.
    pub osk: Option<String>,

    /// `"client"` gives the frame back to the client; anything else, including
    /// absence, keeps it here (`src/config.c:315`).
    pub decorations: Option<String>,

    /// Handed to the shell as parsed JSON rather than re-serialised text, so
    /// it does not parse twice inside a message it already parsed.
    pub rules: Option<serde_json::Value>,
    /// Compositor-owned policy for wlr-layer-shell surfaces. Presence replaces
    /// the prior ordered set on reload; an empty array clears it.
    pub layer_rules: Option<Vec<crate::layer::RuleConfig>>,
    pub theme: Option<serde_json::Value>,

    pub outputs: std::collections::HashMap<String, OutputConfig>,
    /// Per-device libinput settings. An empty map clears the remembered map;
    /// absence leaves settings from an earlier load alone.
    pub input: Option<std::collections::HashMap<String, InputConfig>>,
    /// Discrete touchpad gestures mapped to ordinary binding actions.
    pub gestures: Option<std::collections::HashMap<String, String>>,

    /// Milliseconds three fingers must rest on the touchpad before the motion
    /// that follows drags the focused window instead of running a swipe
    /// binding — the hold-and-drag gesture.
    ///
    /// Absent is 180, which is libinput's own hold timeout for three or more
    /// fingers: long enough that a flick is over before it counts, short
    /// enough that a hand has not noticeably stopped. `0` turns the gesture
    /// off, leaving every three-finger swipe to the `gestures` bindings and the
    /// shell. See `crate::input::HOLD_DRAG_DEFAULT_MS` for why the two are
    /// told apart by time at all: libinput reports a swipe as a hold that was
    /// cancelled by the first movement.
    pub hold_drag_ms: Option<u32>,
    pub keyboard: KeyboardConfig,
    pub cursor: CursorConfig,
    pub magnify: MagnifyConfig,
    pub idle: IdleConfig,
    /// Colour management policy: what this compositor switches on its own.
    pub render: RenderConfig,

    /// What to do when the laptop lid closes: `"ignore"`, `"lock"`, `"blank"`
    /// or `"suspend"`. Absent is lock when `idle.lock_command` is set,
    /// otherwise blank. A desktop has no lid, so the setting never fires.
    pub lid: Option<String>,

    pub gaps: GapsConfig,
    pub border: BorderConfig,
    pub opacity: OpacityConfig,
    pub motion: MotionConfig,
    pub group: GroupConfig,
    pub notifications: NotificationsConfig,
    /// Miscellaneous policy, Hyprland's `misc` block. See [`MiscConfig`].
    pub misc: MiscConfig,

    /// The bar clock's locale and format; see [`ClockConfig`]. Absent leaves
    /// the shell to the locale the engine runs under.
    pub clock: ClockConfig,

    /// What X11 clients are told about this desk's pixel density. See
    /// [`XwaylandConfig`], and `docs/protocols.md` for the decision behind
    /// the default being "nothing".
    pub xwayland: XwaylandConfig,

    /// Extra widgets to add to the bar, beyond the modules it draws by default.
    ///
    /// Empty or absent is the default bar, untouched. See `BarWidgetConfig`.
    pub bar_widgets: Vec<BarWidgetConfig>,

    /// Override the entire right side of the bar with an explicit, ordered
    /// list of modules and widgets.
    ///
    /// When present (even empty), it completely replaces the default module
    /// set and any `bar_widgets` — the shell draws exactly what is listed, in
    /// order. A bare string names a built-in module (`"net"`, `"cpu"`,
    /// `"clock"`, ...); an object is a widget, as in `bar_widgets`. Absent is
    /// the default bar.
    pub bar_items: Option<Vec<BarItemConfig>>,

    /// The whole keymap. Presence means "these and no built-ins", which is why
    /// an empty `"binds": {}` is meaningful — it asks for none at all.
    pub binds: Option<std::collections::HashMap<String, BindValue>>,

    /// Changes to the built-in keymap rather than a replacement for it.
    ///
    /// Rebinding one chord through `binds` costs all the others, because
    /// presence of that key means "this is the whole keymap" — so overriding
    /// one line meant copying the entire default list and keeping it in step
    /// with every later release, and the copy goes stale silently.
    ///
    /// A null claims the chord and does nothing with it, which is how a
    /// default is removed rather than replaced. Without it there is no way to
    /// say "this chord must reach the application", because leaving it out is
    /// exactly what asks for the built-in back.
    pub binds_override: Option<std::collections::HashMap<String, BindValue>>,

    /// How far the pointer may move between a press and its release before a
    /// `click+` binding stops being a click and a `drag+` one starts. Absent
    /// is 5 logical pixels, which is Hyprland's default.
    pub drag_threshold: Option<f64>,
}

/// Configuration for auto-discovered user shell extensions (`extensions` block).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ExtensionsConfig {
    /// Master switch. Absent means enabled (`true`).
    pub enabled: Option<bool>,
    /// Watch extension directories with inotify and push live hot-reload events
    /// to the shell when files change. Absent means enabled (`true`).
    pub hot_reload: Option<bool>,
    /// Directories to scan for `<id>/extension.json` subdirectories. When
    /// omitted, scans `$XDG_CONFIG_HOME/viewport/extensions` (or
    /// `~/.config/viewport/extensions`). Relative paths resolve beside the
    /// config file; `~/` expands against `$HOME`.
    pub dirs: Option<Vec<String>>,
    /// Extension IDs explicitly enabled (overrides `"enabled": false` in
    /// `extension.json`).
    pub enable: Option<Vec<String>>,
    /// Extension IDs explicitly disabled (takes precedence over `enable` and
    /// `extension.json`).
    pub disable: Option<Vec<String>>,
}

/// What a `binds` entry says: an action, or an action with the extras a richer
/// binding carries.
///
/// The string form is what almost every config writes. The object form is
/// Hyprland's `bindd`, which needs somewhere to put a description that a
/// `chord=action` string has no room for — and which the shell's key list and
/// `bind.list` show in place of the raw action.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum BindValue {
    /// The action alone. `null` claims the chord and does nothing with it.
    Action(Option<String>),
    /// An action with a description.
    Detail(BindDetail),
}

/// The object form of a `binds` entry.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct BindDetail {
    /// The action. Absent or null claims the chord and does nothing.
    pub action: Option<String>,
    /// Shown instead of the action, wherever a binding is listed.
    pub description: Option<String>,
}

/// One parsed `binds` entry: the `chord=action` string the binding parser
/// takes, and the description that travels beside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindSpec {
    pub spec: String,
    pub description: Option<String>,
}

/// `$XDG_CONFIG_HOME/viewport/config.json`, or `~/.config` (`src/config.c:76`).
pub fn default_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
        if !dir.is_empty() {
            return Some(PathBuf::from(dir).join("viewport/config.json"));
        }
    }
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(".config/viewport/config.json"))
}

/// Read and parse a config file.
///
/// `Ok(None)` means there was no file. A missing default is ordinary and a
/// missing `--config` is not, but that judgement belongs to the caller, which
/// is the only place that knows which one this is.
pub fn load(path: &Path) -> anyhow::Result<Option<File>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(anyhow::anyhow!("{}: {e}", path.display())),
    };
    // The line and column come from serde_json, which is what makes a
    // misplaced comma findable rather than "config is invalid".
    let mut file: File =
        serde_json::from_str(&text).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    // The retained `Value` keys, bounded where they are read — the file is
    // the first door these payloads come through, and everything downstream
    // (notify_config's clone-and-broadcast, config.save's whole-document
    // write) pays for whatever size is let in here.
    if let Some(value) = file.theme.as_ref() {
        ensure_value_within_bounds(path, "theme", value)?;
    }
    if let Some(value) = file.rules.as_ref() {
        ensure_value_within_bounds(path, "rules", value)?;
    }
    if let Some(value) = file.wallpaper_options.as_ref() {
        ensure_value_within_bounds(path, "wallpaper_options", value)?;
    }
    for (name, output) in file.outputs.iter() {
        if let Some(value) = output.wallpaper_options.as_ref() {
            ensure_value_within_bounds(path, &format!("outputs.{name}.wallpaper_options"), value)?;
        }
    }
    // The shell URL is privileged, and it can come from the config file just
    // as it can from `--url`. Resolve it the same way and apply the same
    // origin policy here, so a remote shell is refused at load with the file
    // it came from named rather than later as a silent blank desktop.
    if let Some(url) = file.url.take() {
        let resolved =
            resolve_url(&url, "url").map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        ensure_shell_url_allowed(&resolved, "url")
            .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        file.url = Some(resolved);
    }
    if let Some(extensions) = file.layout_extensions.as_mut() {
        for (name, value) in extensions {
            anyhow::ensure!(
                valid_layout_name(name),
                "{}: invalid layout extension name {name:?}",
                path.display()
            );
            anyhow::ensure!(
                !BUILTIN_LAYOUTS.contains(&name.as_str()),
                "{}: layout extension {name:?} cannot replace a built-in layout",
                path.display()
            );
            *value = layout_extension_url(value, path).map_err(|e| {
                anyhow::anyhow!("{}: layout extension {name:?}: {e}", path.display())
            })?;
        }
    }
    if let Some(extensions) = file.widget_extensions.as_mut() {
        for (name, value) in extensions {
            anyhow::ensure!(
                valid_layout_name(name),
                "{}: invalid widget extension name {name:?}",
                path.display()
            );
            anyhow::ensure!(
                !BUILTIN_WIDGET_NAMES.contains(&name.as_str()),
                "{}: widget extension {name:?} cannot replace a built-in widget or module",
                path.display()
            );
            *value = layout_extension_url(value, path).map_err(|e| {
                anyhow::anyhow!("{}: widget extension {name:?}: {e}", path.display())
            })?;
        }
    }
    if let Some(extensions) = file.wallpaper_extensions.as_mut() {
        for (name, value) in extensions {
            anyhow::ensure!(
                valid_layout_name(name),
                "{}: invalid wallpaper extension name {name:?}",
                path.display()
            );
            *value = layout_extension_url(value, path).map_err(|e| {
                anyhow::anyhow!("{}: wallpaper extension {name:?}: {e}", path.display())
            })?;
        }
    }
    if let Some(extensions) = file.notification_extensions.as_mut() {
        for (name, value) in extensions {
            anyhow::ensure!(
                valid_layout_name(name),
                "{}: invalid notification extension name {name:?}",
                path.display()
            );
            *value = layout_extension_url(value, path).map_err(|e| {
                anyhow::anyhow!("{}: notification extension {name:?}: {e}", path.display())
            })?;
        }
    }
    if let Some(dirs) = file.extensions.dirs.as_mut() {
        for dir in dirs {
            let trimmed = dir.trim();
            anyhow::ensure!(
                !trimmed.is_empty(),
                "{}: extensions.dirs contains an empty path",
                path.display()
            );
            anyhow::ensure!(
                !trimmed.contains('\0'),
                "{}: extensions.dirs path contains a NUL byte",
                path.display()
            );
            anyhow::ensure!(
                !trimmed.contains("://"),
                "{}: extensions.dirs only accepts local directory paths",
                path.display()
            );
            let expanded = match trimmed.strip_prefix("~/") {
                Some(rest) => std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_default()
                    .join(rest),
                None => PathBuf::from(trimmed),
            };
            let resolved = if expanded.is_absolute() {
                expanded
            } else {
                path.parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."))
                    .join(expanded)
            };
            *dir = resolved.to_string_lossy().into_owned();
        }
    }
    for (field, ids) in [
        ("extensions.enable", file.extensions.enable.as_ref()),
        ("extensions.disable", file.extensions.disable.as_ref()),
    ] {
        if let Some(ids) = ids {
            for id in ids {
                anyhow::ensure!(
                    crate::extensions::valid_id(id),
                    "{}: invalid extension id {id:?} in {field}",
                    path.display()
                );
            }
        }
    }
    if let Some(workspaces) = file.workspaces.as_ref() {
        for workspace in workspaces.keys() {
            anyhow::ensure!(
                *workspace > 0,
                "{}: workspace numbers must be positive",
                path.display()
            );
        }
    }
    // `env` entries reach `std::env::set_var` at startup, before the event
    // loop exists, and `set_var` panics outright on a key that is empty or
    // carries an `=` or a NUL, or a value that carries a NUL. Every one of
    // those is writable by hand in the JSON, and a panic there would end the
    // session before it began, on a TTY-launched machine with nothing running
    // to fix the file from. Refused here instead, with the file named, the
    // same way every other mistake a hand-written config can make is.
    if let Some(env) = file.env.as_ref() {
        for (key, value) in env {
            anyhow::ensure!(!key.is_empty(), "{}: env key is empty", path.display());
            anyhow::ensure!(
                !key.contains('='),
                "{}: env key {key:?} contains '='",
                path.display()
            );
            anyhow::ensure!(
                !key.contains('\0'),
                "{}: env key {key:?} contains a NUL byte",
                path.display()
            );
            anyhow::ensure!(
                !value.contains('\0'),
                "{}: env value for {key:?} contains a NUL byte",
                path.display()
            );
        }
    }
    // `gpu` reaches the same API (`VIEWPORT_GPU` at startup) and is the one
    // value that gets there without a closed set of accepted spellings to
    // filter it first — `pixel_format` and `cross_gpu` both run through their
    // parsers before they are set, and a parser that only accepts `"8"` or
    // `"10"` cannot accept a NUL. A JSON string may carry one; refusing it
    // here is the same panic avoided.
    if let Some(gpu) = file.gpu.as_ref() {
        anyhow::ensure!(
            !gpu.contains('\0'),
            "{}: gpu value contains a NUL byte",
            path.display()
        );
    }
    for output in file.outputs.values_mut() {
        let Some(icc) = output.icc.as_mut() else {
            continue;
        };
        if icc.trim().is_empty() {
            output.icc = None;
            continue;
        }
        // A relative path is beside the config file, as a layout extension and
        // the wallpaper are — so a profile kept next to the file that names it
        // does not depend on where the compositor was started from.
        let named = Path::new(icc.trim());
        if named.is_relative() {
            if let Some(parent) = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                *icc = parent.join(named).to_string_lossy().into_owned();
            }
        }
    }
    // A relative wallpaper path is beside the config file too, which the
    // comment above already claimed it was: `wallpaper_value` resolves against
    // the process's working directory, so a desktop started from anywhere but
    // its own config directory lost the picture. A URL, a `~` path and a CSS
    // value are all left alone.
    if let Some(wallpaper) = file.wallpaper.as_mut() {
        let trimmed = wallpaper.trim();
        if !trimmed.is_empty()
            && !trimmed.contains("://")
            && !trimmed.starts_with('~')
            && !looks_like_css(trimmed)
            && Path::new(trimmed).is_relative()
        {
            if let Some(parent) = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                *wallpaper = parent.join(trimmed).to_string_lossy().into_owned();
            }
        }
    }
    // An empty terminal is not a terminal. It is formatted straight into the
    // command line behind every `Terminal=true` entry, and an empty one leaves
    // ` -e …`, which `/bin/sh` then runs as the command `-e` — every such
    // entry silently does nothing. Unlike `wallpaper`, where the empty string
    // is how a file takes a picture away, "" cannot mean anything here but
    // "not set", so it is read as absent and the default terminal stands —
    // the same shape as `icc` above.
    if file
        .terminal
        .as_deref()
        .is_some_and(|terminal| terminal.trim().is_empty())
    {
        file.terminal = None;
    }
    if let Some(rules) = file.layer_rules.as_ref() {
        crate::layer::Rules::compile(rules.clone())
            .map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))?;
    }
    Ok(Some(file))
}

/// Layout names implemented by the shipped shell.
pub const BUILTIN_LAYOUTS: [&str; 5] = ["tiling", "scrolling", "solar", "matrix", "canvas"];

/// The bar's own module and widget names. A user widget script may not take
/// one of these: the shipped shell draws them itself.
pub const BUILTIN_WIDGET_NAMES: [&str; 14] = [
    "mode", "tray", "net", "disk", "clock", "cpu", "load", "memory", "weather", "volume", "mic",
    "mpris", "battery", "ai",
];

fn valid_layout_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

/// Whether a layout extension name is one at all: non-empty, ASCII, and
/// without the characters a path or a shell word could sneak through.
///
/// `pub(crate)`: the config file path enforces it inline; the socket path
/// (`config.layout_extensions` in `apply.rs`) asks the same question here,
/// because a name that skipped it would be a rule nobody could spell.
pub(crate) fn layout_extension_name_allowed(name: &str) -> bool {
    valid_layout_name(name)
}

/// The local path of a layout extension value, as a `file://` URL the shell
/// loads.
///
/// The config file path runs every extension through this; the socket path
/// does too, or a `config.layout_extensions` message naming `https://…`
/// would hand the privileged shell a script from wherever the message said —
/// and `config.save` would write it into the overlay, so every restart after
/// that would load it again.
pub(crate) fn layout_extension_path(value: &str, config_path: &Path) -> anyhow::Result<String> {
    layout_extension_url(value, config_path)
}

fn layout_extension_url(value: &str, config_path: &Path) -> anyhow::Result<String> {
    let value = value.trim();
    anyhow::ensure!(!value.is_empty(), "path is empty");
    anyhow::ensure!(
        !value.contains("://"),
        "only local script paths are accepted"
    );
    let expanded = match value.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_default()
            .join(rest),
        None => std::path::PathBuf::from(value),
    };
    let path = if expanded.is_absolute() {
        expanded
    } else {
        config_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(expanded)
    };
    // Existing files are canonicalised so the shell receives one stable URL.
    // A missing file still has to reach the shell: script.onerror is where an
    // extension load falls back to tiling without taking the compositor down.
    let path = path.canonicalize().unwrap_or(path);
    Ok(format!("file://{}", encode_path(&path.to_string_lossy())))
}

/// The binding specifications a file asks for, in the form `parse` takes.
///
/// `binds` replaces the defaults and `binds_override` layers over them, but
/// both produce the same `chord=action` strings — the difference is only
/// whether the defaults were added first, which is the caller's business.
pub fn bind_specs(binds: &std::collections::HashMap<String, BindValue>) -> Vec<BindSpec> {
    let mut specs: Vec<BindSpec> = binds
        .iter()
        .map(|(chord, value)| {
            let (action, description) = match value {
                BindValue::Action(action) => (action.as_deref(), None),
                BindValue::Detail(detail) => (detail.action.as_deref(), detail.description.clone()),
            };
            // A null unbinds: the chord is claimed and does nothing, so the
            // built-in does not come back.
            BindSpec {
                spec: format!("{chord}={}", action.unwrap_or("none")),
                description,
            }
        })
        .collect();
    // A HashMap has no order and bindings are matched first-wins, so without
    // this the same file could produce different behaviour between runs.
    specs.sort_by(|a, b| a.spec.cmp(&b.spec));
    specs
}

/// The `@RATE` half of a mode string, in Hz, validated.
///
/// Shared by [`parse_mode`] and [`pick_mode`] so the two cannot disagree about
/// what a rate is. Finite as well as positive: `"NaN"` and `"inf"` parse as
/// `f64`, `NaN <= 0.0` is false, and `NaN as u32` is 0 — which reads
/// downstream as "any rate" or matches nothing instead of being the typo it
/// is. Bounded so the millihertz conversion cannot overflow an `i32`.
fn parse_rate(rate: &str) -> Option<f64> {
    let hz: f64 = rate.trim().parse().ok()?;
    if !hz.is_finite() || hz <= 0.0 || hz > i32::MAX as f64 / 1000.0 {
        return None;
    }
    Some(hz)
}

/// Parse a mode string: `WIDTHxHEIGHT` or `WIDTHxHEIGHT@RATE`.
///
/// The refresh rate is in Hz with optional decimals and comes back in mHz,
/// which is what DRM and the IPC protocol both use. Without a rate the answer
/// is a resolution to match on, which is why it is optional rather than zero
/// — zero is a real refresh rate to a mode search.
pub fn parse_mode(text: &str) -> Option<(i32, i32, Option<i32>)> {
    let (size, rate) = match text.split_once('@') {
        Some((size, rate)) => (size, Some(rate)),
        None => (text, None),
    };
    let (width, height) = size.trim().split_once('x')?;
    let width: i32 = width.trim().parse().ok()?;
    let height: i32 = height.trim().parse().ok()?;
    if width <= 0 || height <= 0 {
        return None;
    }
    let rate = match rate {
        Some(rate) => {
            let hz = parse_rate(rate)?;
            Some((hz * 1000.0).round() as i32)
        }
        None => None,
    };
    Some((width, height, rate))
}

/// The mode a configuration block asks for, if the connector offers it.
///
/// `"mode": "2560x1440@240"` names one exactly; without a rate it is the
/// fastest mode of that size, because a resolution alone almost always means
/// "that size, as fast as it goes". `"max_refresh": true` is the same question
/// without a size: the fastest mode the display has.
///
/// A rate is matched to the nearest whole hertz. The kernel reports 239765
/// millihertz where a person writes 240, and a configuration that has to be
/// exact to three decimal places is a configuration nobody can write.
pub fn pick_mode(
    modes: &[smithay::reexports::drm::control::Mode],
    config: &OutputConfig,
) -> Option<smithay::reexports::drm::control::Mode> {
    let summaries: Vec<((u16, u16), u32)> =
        modes.iter().map(|m| (m.size(), m.vrefresh())).collect();
    pick_mode_index(&summaries, config).map(|idx| modes[idx])
}

fn pick_mode_index(modes: &[((u16, u16), u32)], config: &OutputConfig) -> Option<usize> {
    let fastest = |candidates: &mut dyn Iterator<Item = (usize, u32)>| {
        candidates.max_by_key(|&(_, hz)| hz).map(|(idx, _)| idx)
    };

    if let Some(spec) = config.mode.as_deref() {
        let (size, rate) = match spec.split_once('@') {
            Some((size, rate)) => (size, Some(rate)),
            None => (spec, None),
        };
        // The rate goes through the same parser `parse_mode` uses, so a typo
        // like `@NaN` — which parses as f64 and rounds to 0 — is refused as a
        // typo instead of silently matching no mode and warning about a rate
        // nobody asked for. A rate that was named and cannot be read refuses
        // the whole spec, exactly as `parse_mode` refuses the whole string.
        let rate = match rate {
            Some(rate) => match parse_rate(rate) {
                Some(hz) => Some(hz),
                None => {
                    tracing::warn!("ignoring mode {spec:?}: not a valid refresh rate");
                    return None;
                }
            },
            None => None,
        };
        let (width, height) = size.trim().split_once('x')?;
        let width: u16 = width.trim().parse().ok()?;
        let height: u16 = height.trim().parse().ok()?;
        let matching = modes
            .iter()
            .enumerate()
            .filter(|(_, (dims, _))| *dims == (width, height))
            .map(|(idx, (_, hz))| (idx, *hz));

        return match rate {
            Some(rate) => {
                let wanted = rate.round() as u32;
                matching
                    .clone()
                    .find(|&(_, hz)| hz == wanted)
                    .map(|(idx, _)| idx)
                    .or_else(|| {
                        // Nothing at that rate. The size is the part the user
                        // can see, so it wins, and the miss is said out loud.
                        let closest = fastest(&mut matching.clone());
                        if closest.is_some() {
                            tracing::warn!(
                                "no {width}x{height}@{wanted} mode; using the fastest {width}x{height}"
                            );
                        }
                        closest
                    })
            }
            None => fastest(&mut matching.clone()),
        };
    }

    if config.max_refresh == Some(true) {
        // The fastest mode at the largest size, rather than the fastest mode
        // outright: a display will happily offer 360Hz at a resolution nobody
        // wants to use.
        let widest = modes.iter().map(|(dims, _)| *dims).max()?;
        return fastest(
            &mut modes
                .iter()
                .enumerate()
                .filter(|(_, (dims, _))| *dims == widest)
                .map(|(idx, (_, hz))| (idx, *hz)),
        );
    }

    None
}

/// Turn what someone typed after `--url` into something WebKit will load.
///
/// Two things go wrong otherwise, and both look identical from the outside —
/// an empty desktop, with the fallback page eventually taking over:
///
///   a bare path      `--url /home/me/shell/index.html` is the obvious thing
///                    to type and is not a URL. WebKit is handed it verbatim
///                    and has no scheme to resolve it with.
///
///   a space          `file:///home/me/Telegram Desktop/index.html` is not a
///                    valid URI. A space has to be `%20`; unencoded, the URL
///                    is rejected or truncated at the space, and the shell
///                    that does load is not the one that was asked for.
///
/// A path is made absolute, checked, and encoded. A URL already carrying a
/// scheme is left alone apart from its spaces, because everything else in it
/// may be deliberately encoded already and re-encoding would turn `%20` into
/// `%2520`.
///
/// The resolved URL also has to pass [`ensure_shell_url_allowed`]: `file:` and
/// loopback `http(s)` are always allowed, a remote origin only with
/// `VIEWPORT_ALLOW_REMOTE_SHELL=1`. The page behind this URL can run commands
/// through the shell bridge, so that is a decision somebody has to make for
/// the session rather than one a typed URL makes by itself.
pub fn shell_url(value: &str) -> anyhow::Result<String> {
    let resolved = resolve_url(value, "--url")?;
    ensure_shell_url_allowed(&resolved, "--url")?;
    Ok(resolved)
}

/// Refuse a shell URL whose origin has not been opted into.
///
/// `named` is what the caller called the value, so the message names the thing
/// to fix — `--url`, `url`, or the shell a supervisor was about to start.
pub fn ensure_shell_url_allowed(url: &str, named: &str) -> anyhow::Result<()> {
    if viewport_ipc::js::shell_url_allowed(url) {
        return Ok(());
    }
    anyhow::bail!(
        "{named}: {url} is not a file: or loopback http(s) shell URL. \
         A remote page can run commands through the shell bridge, so set \
         {}=1 to allow it for this run",
        viewport_ipc::js::ALLOW_REMOTE_SHELL_ENV
    )
}

/// What `wallpaper`, `--wallpaper` and `config.wallpaper` were given: a
/// picture or a video, or a colour to paint the desktop instead.
///
/// A picture or video is named the way `--url` is — a path, usually, because
/// that is what a file manager and a theme generator both hand you — and
/// reaches the shell as a URL. So the resolution is identical, down to the
/// encoding: a wallpaper under `~/Pictures/Wall Papers` is not a URI until its
/// space is `%20`, and unencoded the page silently draws its own gradient
/// instead. What the shell does with the URL — `url()` for a picture, a media
/// element for a video — is the page's business and does not change how the
/// file is found.
///
/// A CSS value is passed through untouched. Not every wallpaper is a
/// photograph: `#1a1b26` is what somebody with a colour scheme wants, and a
/// `linear-gradient(...)` is what somebody replacing the shipped one wants —
/// neither is a file, and turning them into one is the difference between the
/// setting doing what it says and refusing what was asked. See
/// [`looks_like_css`] for how the two are told apart.
///
/// The name in the error is the thing the caller was given, so a bad path in
/// the config file says `wallpaper` and one on the command line says
/// `--wallpaper`.
pub fn wallpaper_value(value: &str, named: &str) -> anyhow::Result<String> {
    let trimmed = value.trim();
    if looks_like_css(trimmed) {
        return Ok(trimmed.to_owned());
    }
    resolve_url(trimmed, named).map_err(|e| {
        // A bare word is almost always a colour somebody wrote by name, and
        // "black does not exist" is a message about the wrong thing. Named
        // colours are not accepted, because a relative path is a real way to
        // name a picture and there is no telling the two apart.
        if !trimmed.contains('/') && !trimmed.contains('.') {
            return anyhow::anyhow!(
                "{e}. A colour has to be written as #rrggbb or rgb(...), not by name"
            );
        }
        e
    })
}

/// Whether a wallpaper is a CSS value rather than a picture to go and find.
///
/// Three shapes, and deliberately no more: `#rrggbb`, anything of the form
/// `name(...)` — which covers `rgb()`, `hsl()`, every `gradient()` and `url()`
/// itself — and the keyword `transparent`. Everything else is a path, because
/// a path is what the setting is mostly given and a guess that goes the wrong
/// way is a picture that never appears.
///
/// A file whose name ends in `)` stays a path: the part before the `(` has to
/// look like a CSS identifier, and `/home/me/holiday (1)` does not.
fn looks_like_css(text: &str) -> bool {
    if text.starts_with('#') || text.eq_ignore_ascii_case("transparent") {
        return true;
    }
    let Some(rest) = text.strip_suffix(')') else {
        return false;
    };
    let Some((name, _)) = rest.split_once('(') else {
        return false;
    };
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// A path or a URL, as something a web engine will load.
///
/// `named` is what the value was called where it came from, and is what an
/// error names — the whole point of the message is that somebody can find the
/// thing they typed.
fn resolve_url(value: &str, named: &str) -> anyhow::Result<String> {
    let trimmed = value.trim();
    anyhow::ensure!(!trimmed.is_empty(), "{named} was given nothing to load");

    if let Some((scheme, rest)) = trimmed.split_once("://") {
        let encoded = format!("{scheme}://{}", rest.replace(' ', "%20"));
        // Only a local file can be checked, and only a local file is worth
        // checking: a http:// shell that is not up yet is a waiting game, not
        // a mistake.
        if scheme.eq_ignore_ascii_case("file") {
            let raw_path = rest.split(['?', '#']).next().unwrap_or(rest);
            let path = std::path::PathBuf::from(percent_decode(raw_path));
            anyhow::ensure!(path.exists(), "{named}: {} does not exist", path.display());
        }
        return Ok(encoded);
    }

    // No scheme, so it is a path — which is what someone types when they have
    // just unpacked a package and is pointing at the file they can see.
    //
    // A leading `~` is expanded here because a config file is not a shell:
    // `"wallpaper": "~/Pictures/wall.png"` is the obvious thing to write, and
    // nothing else in the process would ever turn it into a directory. On the
    // command line the shell has usually done it already, and doing it twice
    // costs nothing.
    let expanded = match trimmed.strip_prefix("~/") {
        Some(rest) => match std::env::var_os("HOME") {
            Some(home) => std::path::PathBuf::from(home).join(rest),
            None => std::path::PathBuf::from(trimmed),
        },
        None => std::path::PathBuf::from(trimmed),
    };
    let path = expanded.as_path();
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    anyhow::ensure!(
        absolute.exists(),
        "{named}: {} does not exist",
        absolute.display()
    );
    Ok(format!(
        "file://{}",
        encode_path(&absolute.to_string_lossy())
    ))
}

/// How a wallpaper picture is fitted to the screen.
///
/// The five names are stylix's `imageScalingMode`, spelled exactly as it
/// spells them, because a NixOS desktop themed by stylix hands this setting
/// straight across and a second vocabulary for the same five behaviours is a
/// translation table somebody has to write. sway's `output bg` uses four of
/// the five under other names; those are accepted as aliases. The mode reaches
/// a video too; `tile` fills the screen there, see `WALLPAPER_MODES`.
pub const WALLPAPER_MODES: [&str; 5] = ["fill", "fit", "stretch", "center", "tile"];

/// What `wallpaper_mode`, `--wallpaper-mode` and `config.wallpaper` accept.
///
/// The stylix names, plus sway's for the same thing: `cover` is `fill`,
/// `contain` is `fit`, `stretch` is already shared. Unknown is an error rather
/// than a silent `fill`, because the mode is the difference between a photo
/// and a stretched photo and a typo would look like the setting doing nothing.
pub fn parse_wallpaper_mode(value: &str) -> anyhow::Result<String> {
    let name = value.trim().to_ascii_lowercase();
    let name = match name.as_str() {
        // sway spells these two differently, and swaybg is what most people
        // set a wallpaper with before they set one here.
        "cover" => "fill",
        "contain" => "fit",
        other => other,
    };
    if WALLPAPER_MODES.contains(&name) {
        return Ok(name.to_owned());
    }
    Err(anyhow::anyhow!(
        "wallpaper mode {value:?} is not one of {}",
        WALLPAPER_MODES.join(", ")
    ))
}

/// How many bits per colour channel a scanout buffer carries.
///
/// Depth rather than a fourcc, because the byte order is not the interesting
/// part: a display takes several orderings of the same depth and the driver
/// picks between them, while the choice between eight and ten bits is the one
/// that shows on screen — banding in a gradient on one side, and on the other
/// a wider buffer that some displays will not scan out at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Ten bits first, eight if the display will not take it. The default.
    Auto,
    /// Eight bits, whatever the display can do.
    Eight,
    /// Ten bits and nothing else. An output whose plane will not take a
    /// ten-bit format does not come up at all, which is the point — it is how
    /// "did I get ten bits" is answered without reading a plane dump.
    Ten,
}

/// What `pixel_format`, `--pixel-format` and `$VIEWPORT_PIXEL_FORMAT` accept.
///
/// The bit depth is what is named, in every form somebody types it: `10`,
/// `10bit`, `10-bit`. `auto` and an empty value are the default, so unsetting
/// the variable and setting it to nothing agree.
pub fn parse_pixel_format(value: &str) -> anyhow::Result<PixelFormat> {
    let trimmed = value.trim().to_ascii_lowercase();
    // Only where a depth is left in front of it, or a bare "bit" would strip
    // down to the empty string and be read as the default.
    let depth = match trimmed
        .strip_suffix("bit")
        .map(|d| d.trim_end_matches(['-', '_', ' ']))
    {
        Some(depth) if !depth.is_empty() => depth,
        _ => trimmed.as_str(),
    };
    match depth {
        "" | "auto" | "default" => Ok(PixelFormat::Auto),
        "8" => Ok(PixelFormat::Eight),
        "10" => Ok(PixelFormat::Ten),
        _ => Err(anyhow::anyhow!(
            "pixel format {value:?} is not one of 8, 10 or auto"
        )),
    }
}

/// Whether the on-screen keyboard is allowed to raise itself, and if not,
/// whether `Mod4+Shift+k` still can.
///
/// A boolean is not enough because it conflates two different complaints. "I
/// have a hardware keyboard, stop putting a second one on top of my search
/// box" and "I never want to see this thing" are not the same request: the
/// first still wants the on-screen keyboard reachable by hand for the rare
/// window that never takes hardware input in the first place — a login
/// prompt XWayland drew before the session's own input method was up, most
/// often — while the second is asking for it gone entirely, chord included.
/// A plain on/off can only grant one of those two without also granting the
/// other, so this is three values instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OskMode {
    /// Raises itself the way it always has, and `Mod4+Shift+k` still works
    /// on top of that. The default — but see `ViewportState::sync_osk_wanted`
    /// in `input.rs` for the one change made to what "raises itself" means:
    /// only once the seat has actually seen a touch device, rather than on
    /// every text-input a focused client enables. A desktop with a keyboard
    /// and a mouse and nothing else never sees one, so this behaves like
    /// [`OskMode::Manual`] there without a config file having to say so.
    Auto,
    /// Never raises itself; only `Mod4+Shift+k`, or the keyboard's own hide
    /// button once it is up, brings it up or down. For a desk that has a
    /// keyboard already and wants the on-screen one kept out of the way but
    /// not out of reach.
    Manual,
    /// Neither raises itself nor answers the chord. `Mod4+Shift+k` is bound
    /// to nothing else while this is set, so pressing it does exactly
    /// nothing — a deliberate consequence of asking for the keyboard gone
    /// entirely, not a bug in the keymap. See `commands.js`'s `osk` case in
    /// the shell for where that is enforced, since the chord reaches the
    /// shell as a plain `shell osk` action the compositor does not itself
    /// interpret.
    Off,
}

impl OskMode {
    /// The spelling this reads back as, over the config event to the shell —
    /// kept next to [`parse_osk_mode`] so the two stay in agreement about
    /// what the three values are called.
    pub fn as_str(self) -> &'static str {
        match self {
            OskMode::Auto => "auto",
            OskMode::Manual => "manual",
            OskMode::Off => "off",
        }
    }
}

/// What `osk` in the config file accepts.
///
/// Unknown is an error rather than a silent `"auto"`, for the same reason
/// [`parse_pixel_format`] refuses a bad value instead of guessing: a typo
/// here would leave someone's hardware-keyboard desktop with the popup they
/// were trying to turn off, and no indication the setting was ignored.
pub fn parse_osk_mode(value: &str) -> anyhow::Result<OskMode> {
    match value.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(OskMode::Auto),
        "manual" => Ok(OskMode::Manual),
        "off" => Ok(OskMode::Off),
        _ => Err(anyhow::anyhow!(
            "osk mode {value:?} is not one of auto, manual or off"
        )),
    }
}

/// Percent-encode everything a path may contain that a URI may not.
///
/// `/` is kept, because it is the path separator rather than data. Everything
/// outside the unreserved set goes, which over-encodes a little — `@` and `+`
/// would have been legal — and is never wrong.
pub(crate) fn encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Undo percent-encoding, so an encoded path can be checked on disk.
///
/// Anything that is not a well-formed escape is passed through, because this
/// only feeds an existence check — a wrong guess there produces a worse error
/// message, not a worse outcome.
pub(crate) fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(byte) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What `xwayland.scale` was written as: a name, or a number.
///
/// Two shapes for one key because the two useful answers are different kinds
/// of thing — `"auto"` is a policy and `2` is a decision, and a desk that has
/// picked a number does not want it re-derived from the monitors the next
/// time one is plugged in. [`parse_xwayland_scale`] turns either into a
/// [`XwaylandScale`]; the untagged enum only gets it out of JSON without the
/// file having to say which of the two it meant.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum XwaylandScaleSetting {
    Name(String),
    Factor(f64),
}

/// What `xwayland.scale` means once it has been read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum XwaylandScale {
    /// X11 clients are left at 1x: their buffers are logical pixels and the
    /// compositor magnifies them onto a HiDPI panel, which is blurry and is
    /// the right *size*. The default, and the only setting under which an X11
    /// application that cannot scale itself still comes out the size it
    /// should be — see the Xwayland section of `docs/protocols.md` for why
    /// that is the trade and not an oversight.
    #[default]
    Off,
    /// Take the number from the monitors — [`pick_xwayland_scale`].
    Auto,
    /// The number the file gave, whatever the monitors say.
    Fixed(u32),
}

impl XwaylandScale {
    /// The spelling this reads back as, for a log line that has to say what
    /// was asked for as well as what came of it.
    pub fn as_str(self) -> std::borrow::Cow<'static, str> {
        match self {
            XwaylandScale::Off => "off".into(),
            XwaylandScale::Auto => "auto".into(),
            XwaylandScale::Fixed(n) => n.to_string().into(),
        }
    }
}

/// The `xwayland` block.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct XwaylandConfig {
    /// `"off"` (the default), `"auto"`, or a whole number — see
    /// [`parse_xwayland_scale`] and [`XwaylandScale`].
    ///
    /// Read once, when Xwayland is started. A reload moves the value here and
    /// nothing on screen with it: the X screen's size in X pixels is a
    /// function of this, X clients read it once at connect, and resizing the
    /// root window under a running xterm is not a thing X11 lets a window
    /// manager do gracefully.
    pub scale: Option<XwaylandScaleSetting>,
}

/// The largest scale the key will accept.
///
/// Not a hardware limit — an arbitrary one, so that a typo (`"scale": 200`,
/// meaning percent) does not hand Xwayland a root window two hundred times
/// the size of the desk and an allocation to match.
pub const MAX_XWAYLAND_SCALE: u32 = 8;

/// The scale X11 clients should be told to draw at.
///
/// Pure, and deliberately so: which number falls out of a set of monitors is
/// the whole of the policy, and a policy that can only be exercised by
/// plugging a 4K panel in is a policy nobody ever checks. `scales` is every
/// monitor's scale — the live ones *and* whatever the config file asked for,
/// because on the first start the file has been read and an output may not
/// have arrived yet, and because a monitor that is switched off still has a
/// scale somebody chose for it.
///
/// A mixed-DPI desk has no right answer here, and this does not pretend to
/// one. There is a single X screen behind every monitor, so there is a single
/// number: the largest. That makes the sharpest panel right and leaves an X
/// window on the 1x monitor drawing four times the pixels it needs into the
/// same rectangle — wasteful, and the correct size on both, which is the part
/// that matters. Picking the smallest instead would keep the blur on exactly
/// the panel that was the reason to turn this on.
///
/// Fractional scales round rather than truncate. The only wire this has to
/// the toolkits is an integer window-scaling factor, so 1.5 is either 1 or 2,
/// and 2 is the one that leaves text sharp.
pub fn pick_xwayland_scale(setting: XwaylandScale, scales: impl IntoIterator<Item = f64>) -> u32 {
    match setting {
        XwaylandScale::Off => 1,
        XwaylandScale::Fixed(n) => n,
        XwaylandScale::Auto => scales
            .into_iter()
            .filter(|scale| scale.is_finite())
            .map(|scale| (scale.round() as i64).clamp(1, MAX_XWAYLAND_SCALE as i64) as u32)
            .max()
            .unwrap_or(1),
    }
}

/// What `xwayland.scale` in the config file accepts.
///
/// `"off"` and `"auto"` by name, or a whole number. Refused rather than
/// guessed at, the way [`parse_osk_mode`] refuses: this key decides how every
/// X11 window on the desk is sized, and a value quietly ignored reads as
/// "Viewport cannot do this" rather than "that is not a value".
///
/// A fractional number is refused outright rather than rounded. The scale
/// reaches the toolkits as an integer window-scaling factor — X11 has no wire
/// for anything else — so `1.5` would silently become `2`, and a setting that
/// means something other than what it says is worse than one that will not
/// load.
pub fn parse_xwayland_scale(value: &XwaylandScaleSetting) -> anyhow::Result<XwaylandScale> {
    match value {
        XwaylandScaleSetting::Name(name) => match name.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "1" => Ok(XwaylandScale::Off),
            "auto" => Ok(XwaylandScale::Auto),
            _ => Err(anyhow::anyhow!(
                "xwayland scale {name:?} is not off, auto or a whole number"
            )),
        },
        XwaylandScaleSetting::Factor(factor) => {
            if !factor.is_finite() || factor.fract() != 0.0 {
                return Err(anyhow::anyhow!(
                    "xwayland scale {factor} is not a whole number, and X11 toolkits take \
                     an integer window scale and nothing else"
                ));
            }
            let whole = *factor as i64;
            if !(1..=MAX_XWAYLAND_SCALE as i64).contains(&whole) {
                return Err(anyhow::anyhow!(
                    "xwayland scale {whole} is outside 1..={MAX_XWAYLAND_SCALE}"
                ));
            }
            // 1 is off rather than a scale of one, so that the whole of the
            // scaling apparatus — the client scale, the X settings, the
            // doubled cursor — is never set up to multiply by nothing.
            if whole == 1 {
                Ok(XwaylandScale::Off)
            } else {
                Ok(XwaylandScale::Fixed(whole as u32))
            }
        }
    }
}

/// Conservative capture policy before the shell resolves the full rule.
///
/// Layout policy belongs to the shell, but privacy cannot fail open while that
/// shell starts or after it crashes. Any identity-matching `capture: false`
/// rule starts the view private. `class`/`initial_class` are matched as the
/// app_id and `initial_title` as the title, the aliases the shell resolves at
/// map time. Predicates this side cannot evaluate — `workspace`, `xwayland`,
/// `modal`, `content` and anything a newer shell may know — are deliberately
/// treated as possible matches; the shell's later `view.capture` answer may
/// safely make the result less conservative.
///
/// A shell that is lost has the answers it gave forgotten, so this is asked
/// again for each window (`ViewportState::forget_capture_answers`).
pub fn initially_allows_capture(
    rules: Option<&serde_json::Value>,
    app_id: &str,
    title: &str,
    tag: Option<&str>,
) -> bool {
    let Some(rules) = rules.and_then(serde_json::Value::as_array) else {
        return true;
    };
    !rules.iter().any(|rule| {
        rule.get("capture").and_then(serde_json::Value::as_bool) == Some(false)
            && rule_might_match(rule, app_id, title, tag)
    })
}

/// A boolean window-rule key for a window with these facts.
///
/// `None` when no rule mentions `key` at all, so "the file says nothing" and
/// "the file says `false`" stay different answers — the distinction every
/// other rule keeps. Matching is the conservative matcher the capture policy
/// uses at map time: a rule naming a fact this side cannot evaluate counts as
/// a match rather than being skipped.
pub fn rule_flag(
    rules: Option<&serde_json::Value>,
    key: &str,
    app_id: &str,
    title: &str,
    tag: Option<&str>,
) -> Option<bool> {
    let rules = rules.and_then(serde_json::Value::as_array)?;
    let mut answer = None;
    for rule in rules {
        let Some(value) = rule.get(key).and_then(serde_json::Value::as_bool) else {
            continue;
        };
        if rule_might_match(rule, app_id, title, tag) {
            // Any rule that claims the window decides it; a later rule saying
            // false does not take an earlier one back, the same way the
            // capture policy treats its denies.
            answer = Some(answer.is_some_and(|held| held) || value);
        }
    }
    answer
}

/// A string-valued window-rule key for a window with these facts.
///
/// The same matching and the same first-match order as the rest of the rules:
/// the first rule that claims the window and names `key` answers.
pub fn rule_text<'a>(
    rules: Option<&'a serde_json::Value>,
    key: &str,
    app_id: &str,
    title: &str,
    tag: Option<&str>,
) -> Option<&'a str> {
    let rules = rules.and_then(serde_json::Value::as_array)?;
    rules.iter().find_map(|rule| {
        let value = rule.get(key).and_then(serde_json::Value::as_str)?;
        rule_might_match(rule, app_id, title, tag).then_some(value)
    })
}

/// Hyprland's `tonemap` rule values, in the renderer's terms.
pub fn tonemap_mode(name: &str) -> Option<viewport_vulkan::color::TonemapMode> {
    use viewport_vulkan::color::TonemapMode;
    Some(match name {
        "on" => TonemapMode::On,
        "off" => TonemapMode::Off,
        "clamp" => TonemapMode::Clamp,
        "limited" => TonemapMode::Limited,
        _ => return None,
    })
}

fn rule_might_match(
    rule: &serde_json::Value,
    app_id: &str,
    title: &str,
    tag: Option<&str>,
) -> bool {
    let Some(rule) = rule.as_object() else {
        return false;
    };
    if let Some(matcher) = rule.get("match").and_then(serde_json::Value::as_object) {
        let mut matched = false;
        for (name, condition) in matcher {
            matched = true;
            let value = match name.as_str() {
                // Hyprland's names for the same strings. The shell resolves
                // them to `app_id`/`title` at map time — which is when this
                // runs — so a `capture: false` rule that uses one must not
                // fail open here.
                "app_id" | "class" | "initial_class" => app_id,
                "title" | "initial_title" => title,
                "tag" => tag.unwrap_or(""),
                // `workspace`, `xwayland`, `modal`, `content` and anything a
                // newer shell knows are facts this side cannot evaluate.
                // Treating them as possible matches is the safe startup
                // answer: the shell's later `view.capture` can lift the
                // denial, and losing the shell must not turn a deny rule
                // into an allow.
                _ => continue,
            };
            if !capture_value_matches(value, condition) {
                return false;
            }
        }
        matched
    } else {
        let app = rule.get("app_id").filter(|value| json_truthy(value));
        let title_rule = rule.get("title").filter(|value| json_truthy(value));
        if app.is_none() && title_rule.is_none() {
            return false;
        }
        app.is_none_or(|condition| contains_ignoring_case(app_id, &json_text(condition)))
            && title_rule
                .is_none_or(|condition| contains_ignoring_case(title, &json_text(condition)))
    }
}

fn capture_value_matches(value: &str, condition: &serde_json::Value) -> bool {
    if let Some(condition) = condition.as_str() {
        return contains_ignoring_case(value, condition);
    }
    let Some(condition) = condition.as_object() else {
        return false;
    };
    if let Some(wanted) = condition.get("contains") {
        return contains_ignoring_case(value, &json_text(wanted));
    }
    if let Some(wanted) = condition.get("equals") {
        return value.to_lowercase() == json_text(wanted).to_lowercase();
    }
    let Some(pattern) = condition.get("regex") else {
        return false;
    };
    let mut regex = regex::RegexBuilder::new(&json_text(pattern));
    if let Some(flags) = condition.get("flags").map(json_text) {
        for flag in flags.chars() {
            match flag {
                'i' => {
                    regex.case_insensitive(true);
                }
                'm' => {
                    regex.multi_line(true);
                }
                's' => {
                    regex.dot_matches_new_line(true);
                }
                // JavaScript flags that do not change whether a single test
                // matches. Duplicate or unknown flags make RegExp invalid.
                'd' | 'g' | 'u' | 'v' | 'y' => {}
                _ => return false,
            }
        }
    }
    // A pattern the Rust regex crate cannot compile may still be one the
    // shell's engine accepts — lookaround, backreferences — so refusing to
    // match it here would let a `capture: false` rule fail open during the
    // window before the shell answers, or after it has crashed. Treat the
    // failure as a possible match.
    regex.build().map_or(true, |regex| regex.is_match(value))
}

fn contains_ignoring_case(value: &str, wanted: &str) -> bool {
    value.to_lowercase().contains(&wanted.to_lowercase())
}

fn json_text(value: &serde_json::Value) -> String {
    value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string())
}

fn json_truthy(value: &serde_json::Value) -> bool {
    !matches!(
        value,
        serde_json::Value::Null | serde_json::Value::Bool(false)
    ) && value.as_str() != Some("")
        && value.as_f64() != Some(0.0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_no_auto_hdr_rule_is_read_for_the_window_it_names() {
        let rules = serde_json::json!([
            {"match": {"app_id": {"equals": "foot"}}, "no_auto_hdr": true},
        ]);
        assert_eq!(
            super::rule_flag(Some(&rules), "no_auto_hdr", "foot", "", None),
            Some(true)
        );
        // A rule that does not claim the window has no opinion about it,
        // which is not the same as a rule that said false.
        assert_eq!(
            super::rule_flag(Some(&rules), "no_auto_hdr", "mpv", "", None),
            None
        );
        // A rule that does claim it says what it says, either way.
        let off = serde_json::json!([{"app_id": "foot", "no_auto_hdr": false}]);
        assert_eq!(
            super::rule_flag(Some(&off), "no_auto_hdr", "foot", "", None),
            Some(false)
        );
        assert_eq!(
            super::rule_flag(Some(&off), "no_auto_hdr", "mpv", "", None),
            None
        );
    }

    #[test]
    fn a_tonemap_rule_is_read_and_spelled_hyprlands_way() {
        use viewport_vulkan::color::TonemapMode;
        let rules = serde_json::json!([
            {"app_id": "mpv", "tonemap": "limited"},
            {"app_id": "foot", "tonemap": "off"},
        ]);
        assert_eq!(
            super::rule_text(Some(&rules), "tonemap", "mpv", "", None),
            Some("limited")
        );
        assert_eq!(
            super::tonemap_mode("limited").unwrap(),
            TonemapMode::Limited
        );
        assert_eq!(super::tonemap_mode("clamp").unwrap(), TonemapMode::Clamp);
        assert_eq!(super::tonemap_mode("on").unwrap(), TonemapMode::On);
        assert_eq!(super::tonemap_mode("off").unwrap(), TonemapMode::Off);
        // A window the rules do not name has no opinion.
        assert_eq!(
            super::rule_text(Some(&rules), "tonemap", "kitty", "", None),
            None
        );
        // A misspelt value is not a mode.
        assert_eq!(super::tonemap_mode("compressed"), None);
    }

    #[test]
    fn colour_management_is_on_unless_it_is_turned_off() {
        assert!(RenderConfig::default().enabled());
        assert!(RenderConfig {
            cm_enabled: Some(true),
            ..Default::default()
        }
        .enabled());
        assert!(!RenderConfig {
            cm_enabled: Some(false),
            ..Default::default()
        }
        .enabled());
    }

    #[test]
    fn the_sdr_eotf_names_are_hyprlands() {
        use viewport_vulkan::color::SdrEotf;
        let named = |value: Option<&str>| {
            RenderConfig {
                cm_sdr_eotf: value.map(str::to_owned),
                ..Default::default()
            }
            .sdr_eotf()
        };
        assert_eq!(named(None), None);
        assert_eq!(named(Some("default")), Some(SdrEotf::Srgb));
        assert_eq!(named(Some("srgb")), Some(SdrEotf::Srgb));
        assert_eq!(named(Some("gamma22")), Some(SdrEotf::Gamma22));
        assert_eq!(named(Some("gamma22force")), Some(SdrEotf::Gamma22Force));
        // A misspelling keeps the default rather than stopping the config.
        assert_eq!(named(Some("gamma2.2")), Some(SdrEotf::Srgb));
    }

    #[test]
    fn an_out_of_range_auto_hdr_setting_has_the_nearest_behaviour() {
        let mode = |value: Option<i64>| {
            RenderConfig {
                cm_auto_hdr: value,
                ..Default::default()
            }
            .auto_hdr()
        };
        assert_eq!(mode(None), 1);
        assert_eq!(mode(Some(0)), 0);
        assert_eq!(mode(Some(-3)), 0);
        assert_eq!(mode(Some(9)), 2);
    }

    use super::*;

    #[test]
    fn capture_denials_are_applied_before_the_shell_can_answer() {
        let rules = serde_json::json!([
            {"app_id": "keepass", "capture": false},
            {"match": {"title": {"regex": "secret$", "flags": "i"}}, "capture": false}
        ]);
        assert!(!initially_allows_capture(
            Some(&rules),
            "org.keepassxc.KeePassXC",
            "Passwords",
            None
        ));
        assert!(!initially_allows_capture(
            Some(&rules),
            "terminal",
            "Project Secret",
            None
        ));
        assert!(initially_allows_capture(
            Some(&rules),
            "terminal",
            "ordinary",
            None
        ));
    }

    #[test]
    fn workspace_capture_denials_start_private_until_the_shell_resolves_them() {
        let rules = serde_json::json!([
            {"match": {"app_id": {"equals": "vault"}, "workspace": 3}, "capture": false}
        ]);
        assert!(!initially_allows_capture(
            Some(&rules),
            "vault",
            "Vault",
            None
        ));
        assert!(initially_allows_capture(
            Some(&rules),
            "terminal",
            "Terminal",
            None
        ));
    }

    #[test]
    fn capture_denials_understand_the_shells_matcher_aliases() {
        // `class`/`initial_class` are the app_id under Hyprland's names, and
        // `initial_title` is the title at map time. The shell resolves them
        // that way (`data/shell/session.js`), so a deny rule that uses one
        // has to keep the window private before the shell answers and after
        // it is lost.
        let rules = serde_json::json!([
            {"match": {"class": {"equals": "org.keepassxc.KeePassXC"}}, "capture": false}
        ]);
        assert!(!initially_allows_capture(
            Some(&rules),
            "org.keepassxc.KeePassXC",
            "Passwords",
            None
        ));
        assert!(initially_allows_capture(
            Some(&rules),
            "firefox",
            "Tab",
            None
        ));

        // `initial_class` and `initial_title` are the same strings at this
        // point in a window's life, because this is where a new window is
        // resolved.
        let rules = serde_json::json!([
            {"match": {"initial_class": "keepass"}, "capture": false}
        ]);
        assert!(!initially_allows_capture(
            Some(&rules),
            "org.keepassxc.KeePassXC",
            "Passwords",
            None
        ));
        let rules = serde_json::json!([
            {"match": {"initial_title": {"contains": "secret"}}, "capture": false}
        ]);
        assert!(!initially_allows_capture(
            Some(&rules),
            "terminal",
            "Project Secret",
            None
        ));
        assert!(initially_allows_capture(
            Some(&rules),
            "terminal",
            "ordinary",
            None
        ));

        // The matchers this side cannot evaluate are possible matches, like
        // `workspace`: losing the shell must not turn one into an allow.
        for matcher in [
            serde_json::json!({"xwayland": true}),
            serde_json::json!({"modal": true}),
            serde_json::json!({"content": "game"}),
            serde_json::json!({"something_from_a_newer_shell": "x"}),
        ] {
            let rules = serde_json::json!([{"match": matcher, "capture": false}]);
            assert!(
                !initially_allows_capture(Some(&rules), "game", "Game", None),
                "{rules}"
            );
        }

        // A known field that disagrees still rules the rule out, even when
        // an unevaluable one is along for the ride.
        let rules = serde_json::json!([
            {"match": {"class": "keepass", "xwayland": true}, "capture": false}
        ]);
        assert!(initially_allows_capture(
            Some(&rules),
            "firefox",
            "Tab",
            None
        ));

        // An empty matcher still matches nothing, exactly as it does in the
        // shell.
        let rules = serde_json::json!([{"match": {}, "capture": false}]);
        assert!(initially_allows_capture(
            Some(&rules),
            "firefox",
            "Tab",
            None
        ));
    }

    #[test]
    fn input_and_gesture_blocks_parse() {
        let file: File = serde_json::from_str(
            r#"{
                "input": {
                    "*": {"tap": true, "accel_speed": 0.25},
                    "046d:c52b:USB Receiver": {"natural_scroll": true}
                },
                "gestures": {
                    "swipe:3:left": "shell workspace.next",
                    "pinch:2:out": "magnify in"
                }
            }"#,
        )
        .expect("should parse");
        assert_eq!(file.input.as_ref().unwrap()["*"].tap, Some(true));
        assert_eq!(
            file.input.as_ref().unwrap()["046d:c52b:USB Receiver"].natural_scroll,
            Some(true)
        );
        assert_eq!(file.gestures.as_ref().unwrap().len(), 2);
    }

    #[test]
    fn the_notifications_block_carries_the_manual_dnd_switch() {
        // The bar toggle's state has to come back on the next start, and the
        // only thing that makes that true is this key parsing — the shell is
        // handed the value from the `config` event, and `config.save` writes
        // it back out as the same key.
        let absent: File = serde_json::from_str("{}").expect("should parse");
        assert_eq!(absent.notifications.dnd, None);

        let file: File = serde_json::from_str(r#"{"notifications": {"history": 20, "dnd": true}}"#)
            .expect("should parse");
        assert_eq!(file.notifications.dnd, Some(true));
        assert_eq!(file.notifications.history, Some(20));

        // And off is an answer, not an omission: somebody who turned it off
        // wants the next start to stay quiet about nothing.
        let off: File =
            serde_json::from_str(r#"{"notifications": {"dnd": false}}"#).expect("should parse");
        assert_eq!(off.notifications.dnd, Some(false));
    }

    #[test]
    fn the_session_environment_is_a_map_of_names_to_values() {
        // Hyprland's `env`, and the shape matters: the whole point is a
        // variable a toolkit reads, so an absent block is no variables and a
        // present one is exactly what it says — no `NAME=VALUE` string to
        // split, which is where a value containing an `=` would go wrong.
        let absent: File = serde_json::from_str("{}").expect("should parse");
        assert!(absent.env.is_none());

        let file: File =
            serde_json::from_str(r#"{"env": {"MOZ_ENABLE_WAYLAND": "1", "EDITOR": "hx"}}"#)
                .expect("should parse");
        let env = file.env.expect("the block is present");
        assert_eq!(env.get("MOZ_ENABLE_WAYLAND").map(String::as_str), Some("1"));
        assert_eq!(env.get("EDITOR").map(String::as_str), Some("hx"));
    }

    #[test]
    fn an_env_entry_that_would_panic_set_var_is_refused() {
        // `std::env::set_var` panics at startup on an empty key, a key
        // carrying `=` or a NUL, or a value carrying a NUL — every one
        // writable by hand here — and at startup that panic is the whole
        // session: no event loop, no shell, nothing to fix config.json from.
        // The parse layer refuses the entry instead, naming the file, so the
        // mistake is a message rather than a dead TTY session.
        let dir = std::env::temp_dir().join(format!("viewport-env-check-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("config.json");
        for (json, expected) in [
            (r#"{"env": {"": "x"}}"#, "env key is empty"),
            (r#"{"env": {"FOO=BAR": "x"}}"#, "contains '='"),
            (r#"{"env": {"FOO\u0000BAR": "x"}}"#, "NUL"),
            (r#"{"env": {"FOO": "a\u0000b"}}"#, "NUL"),
        ] {
            std::fs::write(&path, json).expect("config");
            let error = load(&path).expect_err("must be refused").to_string();
            assert!(error.contains(expected), "{json}: {error}");
            assert!(error.contains("config.json"), "{error}");
        }
        // A well-formed entry still loads: refusing the bad ones must not
        // have made `env` itself suspect.
        std::fs::write(&path, r#"{"env": {"MOZ_ENABLE_WAYLAND": "1"}}"#).expect("config");
        let file = load(&path).expect("valid config").expect("present");
        let env = file.env.expect("env block");
        assert_eq!(env.get("MOZ_ENABLE_WAYLAND").map(String::as_str), Some("1"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_retained_value_over_the_byte_or_depth_cap_is_refused() {
        // theme, rules and wallpaper_options (and each output's
        // wallpaper_options) are retained whole, cloned and re-broadcast on
        // every notify_config and persisted whole by config.save. The socket
        // setters bound them at parse (viewport-ipc); the file is the other
        // door into the same retained state, so it takes the same bound,
        // naming the file and the key.
        let dir =
            std::env::temp_dir().join(format!("viewport-retained-cap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("config.json");
        let big = "x".repeat(viewport_ipc::request::MAX_CONFIG_VALUE_BYTES + 1);
        let deep = format!(
            "{}1{}",
            "[".repeat(viewport_ipc::request::MAX_CONFIG_VALUE_DEPTH + 1),
            "]".repeat(viewport_ipc::request::MAX_CONFIG_VALUE_DEPTH + 1)
        );
        for (json, key) in [
            (format!(r#"{{"theme":"{big}"}}"#), "theme"),
            (format!(r#"{{"rules":"{big}"}}"#), "rules"),
            (
                format!(r#"{{"wallpaper_options":"{big}"}}"#),
                "wallpaper_options",
            ),
            (
                format!(r#"{{"outputs":{{"DP-1":{{"wallpaper_options":"{big}"}}}}}}"#),
                "outputs.DP-1.wallpaper_options",
            ),
            (format!(r#"{{"theme":{deep}}}"#), "theme"),
        ] {
            std::fs::write(&path, &json).expect("config");
            let error = load(&path).expect_err("must be refused").to_string();
            assert!(error.contains(key), "{key}: {error}");
            assert!(error.contains("config.json"), "{error}");
        }
        // Ordinary payloads still load whole.
        std::fs::write(
            &path,
            r##"{"theme":{"bg":"#111"},"rules":[{"app_id":"foot"}],"wallpaper_options":{"n":1}}"##,
        )
        .expect("config");
        let file = load(&path).expect("valid config").expect("present");
        assert!(file.theme.is_some() && file.rules.is_some() && file.wallpaper_options.is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_gpu_value_with_a_nul_is_refused() {
        // `gpu` reaches `set_var` (`VIEWPORT_GPU`) at startup like the env
        // block does, and unlike `pixel_format` and `cross_gpu` there is no
        // closed set of accepted spellings to filter it first. A JSON string
        // may carry a NUL; that is the exact value `set_var` panics on.
        let dir = std::env::temp_dir().join(format!("viewport-gpu-check-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{"gpu": "a\u0000b"}"#).expect("config");
        let error = load(&path).expect_err("must be refused").to_string();
        assert!(error.contains("gpu value"), "{error}");
        assert!(error.contains("NUL"), "{error}");
        assert!(error.contains("config.json"), "{error}");
        std::fs::write(&path, r#"{"gpu": "card1"}"#).expect("config");
        let file = load(&path).expect("valid config").expect("present");
        assert_eq!(file.gpu.as_deref(), Some("card1"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_empty_terminal_is_absent() {
        // An empty terminal formatted into the `Terminal=true` command line
        // leaves ` -e …`, which `/bin/sh` runs as the command `-e` — every
        // such entry silently doing nothing. "" cannot mean anything here
        // but "not set", so it reads as absent and the default terminal
        // stands.
        let dir =
            std::env::temp_dir().join(format!("viewport-terminal-check-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("config.json");
        for empty in [r#"{"terminal": ""}"#, r#"{"terminal": "   "}"#] {
            std::fs::write(&path, empty).expect("config");
            let file = load(&path).expect("valid config").expect("present");
            assert_eq!(file.terminal, None, "{empty} should read as absent");
        }
        // A terminal that names something is kept as written.
        std::fs::write(&path, r#"{"terminal": "foot"}"#).expect("config");
        let file = load(&path).expect("valid config").expect("present");
        assert_eq!(file.terminal.as_deref(), Some("foot"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_motion_block_names_a_pace_and_a_curve() {
        // Absent is the shell's own stylesheet values, which is what makes the
        // block additive: a desk that names only a duration keeps the default
        // curve, and one that names only the curve keeps the default pace.
        let absent: File = serde_json::from_str("{}").expect("should parse");
        assert_eq!(absent.motion, MotionConfig::default());

        let file: File = serde_json::from_str(
            r#"{"motion":{"enabled":false,"duration":90,"slow":140,"ease":"steps(4)"}}"#,
        )
        .expect("should parse");
        assert_eq!(file.motion.enabled, Some(false));
        assert_eq!(file.motion.duration, Some(90.0));
        assert_eq!(file.motion.slow, Some(140.0));
        assert_eq!(file.motion.ease.as_deref(), Some("steps(4)"));
    }

    #[test]
    fn the_group_block_names_one_boolean() {
        // Absent leaves the shell's own axis rule, so a config that never
        // mentions groups behaves exactly as it did.
        let absent: File = serde_json::from_str("{}").expect("should parse");
        assert_eq!(absent.group, GroupConfig::default());

        let file: File =
            serde_json::from_str(r#"{"group":{"auto_group":true}}"#).expect("should parse");
        assert_eq!(file.group.auto_group, Some(true));
    }

    #[test]
    fn a_workspace_rule_can_be_persistent_named_and_start_something() {
        let file: File = serde_json::from_str(
            r#"{"workspaces":{"300":{"persistent":true,"default_name":"code","on_created_empty":"rio"}}}"#,
        )
        .expect("should parse");
        let rule = file
            .workspaces
            .as_ref()
            .and_then(|rules| rules.get(&300))
            .expect("workspace 300");
        assert_eq!(rule.persistent, Some(true));
        assert_eq!(rule.default_name.as_deref(), Some("code"));
        assert_eq!(rule.on_created_empty.as_deref(), Some("rio"));
    }

    #[test]
    fn a_device_can_scale_its_scroll_and_emulate_wheel_steps() {
        let file: File = serde_json::from_str(
            r#"{"input":{"*":{"scroll_factor":0.5,"emulate_discrete_scroll":true}}}"#,
        )
        .expect("should parse");
        let device = &file.input.as_ref().expect("input block")["*"];
        assert_eq!(device.scroll_factor, Some(0.5));
        assert_eq!(device.emulate_discrete_scroll, Some(true));
    }

    #[test]
    fn a_device_can_pin_a_scroll_button_lock_it_and_drag_with_three_fingers() {
        // Hyprland's scroll_button, scroll_button_lock and drag_3fg, spelled
        // the way the file spells everything else.
        let file: File = serde_json::from_str(
            r#"{"input":{"*":{"scroll_button":274,"scroll_button_lock":true,"drag_3fg":true}}}"#,
        )
        .expect("should parse");
        let device = &file.input.as_ref().expect("input block")["*"];
        assert_eq!(device.scroll_button, Some(274));
        assert_eq!(device.scroll_button_lock, Some(true));
        assert_eq!(device.drag_3fg, Some(true));

        // Absent is absent, as with every other per-device field: the
        // compositor leaves the device's own default standing.
        let absent: File = serde_json::from_str(r#"{"input":{"*":{}}}"#).expect("should parse");
        let device = &absent.input.as_ref().expect("input block")["*"];
        assert_eq!(device.scroll_button, None);
        assert_eq!(device.scroll_button_lock, None);
        assert_eq!(device.drag_3fg, None);
    }

    #[test]
    fn the_keyboard_block_names_xkb_rules_and_model() {
        let file: File =
            serde_json::from_str(r#"{"keyboard":{"rules":"evdev","model":"pc105","layout":"de"}}"#)
                .expect("should parse");
        assert_eq!(file.keyboard.rules.as_deref(), Some("evdev"));
        assert_eq!(file.keyboard.model.as_deref(), Some("pc105"));
        assert_eq!(file.keyboard.layout.as_deref(), Some("de"));
    }

    #[test]
    fn numlock_by_default_parses_and_is_off_when_absent() {
        let file: File = serde_json::from_str(r#"{"keyboard":{"numlock_by_default":true}}"#)
            .expect("should parse");
        assert_eq!(file.keyboard.numlock_by_default, Some(true));
        let absent: File =
            serde_json::from_str(r#"{"keyboard":{"layout":"us"}}"#).expect("should parse");
        assert_eq!(absent.keyboard.numlock_by_default, None);
    }

    #[test]
    fn a_pixel_format_names_its_bit_depth_in_any_form_somebody_types_it() {
        assert_eq!(parse_pixel_format("8").unwrap(), PixelFormat::Eight);
        assert_eq!(parse_pixel_format("10").unwrap(), PixelFormat::Ten);
        assert_eq!(parse_pixel_format(" 10bit ").unwrap(), PixelFormat::Ten);
        assert_eq!(parse_pixel_format("10-BIT").unwrap(), PixelFormat::Ten);
        assert_eq!(parse_pixel_format("8_bit").unwrap(), PixelFormat::Eight);
    }

    #[test]
    fn an_unset_pixel_format_and_an_empty_one_agree() {
        // The environment variable is read with unwrap_or_default, so "" is
        // what "not set at all" looks like by the time it is parsed. If that
        // were an error, every session without the variable would log a
        // warning about a value nobody wrote.
        assert_eq!(parse_pixel_format("").unwrap(), PixelFormat::Auto);
        assert_eq!(parse_pixel_format("  ").unwrap(), PixelFormat::Auto);
        assert_eq!(parse_pixel_format("auto").unwrap(), PixelFormat::Auto);
    }

    #[test]
    fn a_pixel_format_that_is_not_a_depth_is_reported_not_ignored() {
        // Silently defaulting would leave someone chasing banding with the
        // setting meant to fix it sitting in their config doing nothing.
        assert!(parse_pixel_format("16").is_err());
        assert!(parse_pixel_format("argb8888").is_err());
        assert!(parse_pixel_format("bit").is_err());
    }

    #[test]
    fn an_osk_mode_names_the_three_things_someone_can_mean() {
        assert_eq!(parse_osk_mode("auto").unwrap(), OskMode::Auto);
        assert_eq!(parse_osk_mode("manual").unwrap(), OskMode::Manual);
        assert_eq!(parse_osk_mode("off").unwrap(), OskMode::Off);
        // Trimmed and case-folded, the same forgiveness pixel_format gets —
        // a config file is typed by hand and "Off" is as clear as "off".
        assert_eq!(parse_osk_mode(" Off ").unwrap(), OskMode::Off);
        assert_eq!(parse_osk_mode("MANUAL").unwrap(), OskMode::Manual);
    }

    #[test]
    fn an_osk_mode_round_trips_through_its_own_spelling() {
        // as_str is what state.rs hands the shell back over the config event;
        // it has to agree with what parse_osk_mode accepted or a reload could
        // display a mode the file never actually asked for.
        for mode in [OskMode::Auto, OskMode::Manual, OskMode::Off] {
            assert_eq!(parse_osk_mode(mode.as_str()).unwrap(), mode);
        }
    }

    #[test]
    fn an_osk_mode_that_is_not_one_of_the_three_is_reported_not_ignored() {
        // A typo silently falling back to auto would leave the keyboard
        // popping up on exactly the desk that configured it to stop.
        assert!(parse_osk_mode("").is_err());
        assert!(parse_osk_mode("never").is_err());
        assert!(parse_osk_mode("true").is_err());
    }

    #[test]
    fn a_mode_string_parses_the_way_the_c_build_wrote_them() {
        // `src/config.c:145` documents both forms.
        assert_eq!(parse_mode("2560x1440"), Some((2560, 1440, None)));
        assert_eq!(
            parse_mode("2560x1440@239.760"),
            Some((2560, 1440, Some(239_760)))
        );
        // Hz to mHz, which is what DRM and the protocol both use.
        assert_eq!(parse_mode("1920x1080@60"), Some((1920, 1080, Some(60_000))));
    }

    #[test]
    fn a_mode_string_that_is_not_one_is_refused() {
        // Rather than becoming a zero, which is a real refresh rate to a mode
        // search and would silently match nothing.
        for bad in [
            "",
            "2560",
            "2560x",
            "x1440",
            "2560x1440@",
            "0x1440",
            "2560x1440@0",
        ] {
            assert_eq!(parse_mode(bad), None, "{bad:?} should not parse");
        }
    }

    #[test]
    fn a_nan_or_infinite_rate_is_the_typo_it_looks_like() {
        // "NaN" and "inf" parse as f64, `NaN as i32` is 0 and `inf` saturates
        // — a rate like that used to reach the mode search as 0 or u32::MAX,
        // match nothing, and fall back behind a warning naming a mode nobody
        // asked for. `parse_mode` and `pick_mode` (what `outputs.<name>.mode`
        // goes through) share this parser now, so both refuse it outright.
        for bad in ["NaN", "inf", "-inf", "1e400", "0", "-60", "junk"] {
            assert_eq!(parse_rate(bad), None, "{bad:?} should not parse");
        }
        assert_eq!(parse_rate("239.760"), Some(239.760));
        assert_eq!(parse_mode("2560x1440@NaN"), None);
        assert_eq!(parse_mode("2560x1440@inf"), None);
        assert_eq!(parse_mode("2560x1440@1e400"), None);
    }

    #[test]
    fn an_empty_object_is_a_valid_config() {
        // Every key is optional, so this is the file that changes nothing.
        let file: File = serde_json::from_str("{}").expect("should parse");
        assert_eq!(file, File::default());
        assert!(file.logo.is_none(), "absent is not false");
    }

    #[test]
    fn an_unknown_key_is_ignored() {
        // A config written for a later version has to keep working. Refusing
        // it means a compositor that will not start over a key it does not
        // need.
        let file: File = serde_json::from_str(r#"{"terminal":"foot","invented_later":true}"#)
            .expect("should parse");
        assert_eq!(file.terminal.as_deref(), Some("foot"));
    }

    #[test]
    fn absence_and_false_stay_different() {
        // The whole reason these are Options. A reload applies only what the
        // file contains, so "logo" left out must not turn the logo off.
        let absent: File = serde_json::from_str("{}").unwrap();
        let present: File = serde_json::from_str(r#"{"logo":false}"#).unwrap();
        assert_eq!(absent.logo, None);
        assert_eq!(present.logo, Some(false));
    }

    #[test]
    fn a_null_bind_unbinds_rather_than_being_dropped() {
        // Without this there is no way to say "this chord must reach the
        // application": leaving it out is what asks for the built-in back.
        let file: File =
            serde_json::from_str(r#"{"binds_override":{"Mod4+d":null,"Mod4+Return":"exec foot"}}"#)
                .expect("should parse");
        let specs = bind_specs(file.binds_override.as_ref().unwrap());
        assert!(specs.iter().any(|s| s.spec == "Mod4+d=none"));
        assert!(specs.iter().any(|s| s.spec == "Mod4+Return=exec foot"));
        assert!(specs.iter().all(|s| s.description.is_none()));
    }

    #[test]
    fn the_drag_threshold_is_a_top_level_number() {
        let file: File = serde_json::from_str(r#"{"drag_threshold":12}"#).expect("should parse");
        assert_eq!(file.drag_threshold, Some(12.0));
        let absent: File = serde_json::from_str("{}").expect("should parse");
        assert_eq!(absent.drag_threshold, None);
    }

    #[test]
    fn the_hold_drag_threshold_is_a_top_level_number_of_milliseconds() {
        let file: File = serde_json::from_str(r#"{"hold_drag_ms":240}"#).expect("should parse");
        assert_eq!(file.hold_drag_ms, Some(240));
        // Zero is a real answer — it turns the gesture off — and must not be
        // read as "absent, so use the default".
        let off: File = serde_json::from_str(r#"{"hold_drag_ms":0}"#).expect("should parse");
        assert_eq!(off.hold_drag_ms, Some(0));
        let absent: File = serde_json::from_str("{}").expect("should parse");
        assert_eq!(absent.hold_drag_ms, None);
        // Negative or fractional milliseconds are not a duration anything can
        // wait out, so the file is refused rather than rounded.
        assert!(serde_json::from_str::<File>(r#"{"hold_drag_ms":-1}"#).is_err());
        assert!(serde_json::from_str::<File>(r#"{"hold_drag_ms":1.5}"#).is_err());
    }

    #[test]
    fn a_bind_can_carry_a_description() {
        // Hyprland's `bindd`: the object form is the only place a binding can
        // explain itself, and it travels beside the spec rather than in it.
        let file: File = serde_json::from_str(
            r#"{"binds":{
                "Mod4+Return":"exec foot",
                "Mod4+d":{"action":"exec wmenu-run -i","description":"open the menu"},
                "Mod4+q":{"description":"claimed, but does nothing"}
            }}"#,
        )
        .expect("should parse");
        let specs = bind_specs(file.binds.as_ref().unwrap());
        let described = |chord: &str| {
            specs
                .iter()
                .find(|s| s.spec.starts_with(&format!("{chord}=")))
                .and_then(|s| s.description.clone())
        };
        assert_eq!(described("Mod4+Return"), None);
        assert_eq!(described("Mod4+d").as_deref(), Some("open the menu"));
        assert_eq!(
            described("Mod4+q").as_deref(),
            Some("claimed, but does nothing")
        );
        // An object with no action claims the chord and does nothing, exactly
        // as a null does.
        assert!(specs.iter().any(|s| s.spec == "Mod4+q=none"));
    }

    #[test]
    fn an_empty_binds_block_is_not_the_same_as_no_binds_block() {
        // Presence means "this is the whole keymap", so an empty one asks for
        // no defaults at all.
        let empty: File = serde_json::from_str(r#"{"binds":{}}"#).unwrap();
        let absent: File = serde_json::from_str("{}").unwrap();
        assert_eq!(empty.binds.as_ref().map(|b| b.len()), Some(0));
        assert!(absent.binds.is_none());
    }

    #[test]
    fn bind_order_does_not_depend_on_the_hash() {
        // Bindings are matched first-wins and a HashMap has no order, so
        // without sorting the same file could behave differently between runs.
        let file: File = serde_json::from_str(
            r#"{"binds":{"Mod4+b":"exec b","Mod4+a":"exec a","Mod4+c":"exec c"}}"#,
        )
        .unwrap();
        let specs = bind_specs(file.binds.as_ref().unwrap());
        let mut sorted = specs.clone();
        sorted.sort_by(|a, b| a.spec.cmp(&b.spec));
        assert_eq!(specs, sorted);
    }

    #[test]
    fn the_group_block_carries_its_drag_and_follow_options() {
        let file: File = serde_json::from_str(
            r#"{
                "group": {
                    "auto_group": true,
                    "drag_into_group": false,
                    "merge_groups_on_drag": false,
                    "group_on_movetoworkspace": true
                }
            }"#,
        )
        .expect("should parse");
        assert_eq!(file.group.auto_group, Some(true));
        assert_eq!(file.group.drag_into_group, Some(false));
        assert_eq!(file.group.merge_groups_on_drag, Some(false));
        assert_eq!(file.group.group_on_movetoworkspace, Some(true));
    }

    #[test]
    fn the_motion_tree_parses_with_styles_object_curves_and_springs() {
        let file: File = serde_json::from_str(
            r#"{
                "motion": {
                    "duration": 90,
                    "ease": "ease-out",
                    "bezier": [0.2, 0.9, 0.3, 1.0],
                    "windows": {"duration": 120},
                    "windows_in": {"style": "popin", "spring": {"mass": 1, "stiffness": 400}},
                    "windows_out": {"style": "fade", "duration": 180},
                    "windows_move": {"duration": 75, "bezier": [0.4, 0, 0.2, 1]},
                    "workspaces": {"style": "slidefade", "enabled": false},
                    "layers": {"duration": 200, "ease": "ease-out"},
                    "border": {"duration": 150}
                }
            }"#,
        )
        .expect("should parse");
        let motion = file.motion;
        assert_eq!(motion.duration, Some(90.0));
        assert_eq!(motion.ease.as_deref(), Some("ease-out"));
        assert_eq!(motion.bezier, Some([0.2, 0.9, 0.3, 1.0]));
        assert_eq!(motion.windows.and_then(|leaf| leaf.duration), Some(120.0));
        let inside = motion.windows_in.expect("windows_in");
        assert_eq!(inside.style.as_deref(), Some("popin"));
        let spring = inside.spring.expect("spring");
        assert_eq!(spring.mass, Some(1.0));
        assert_eq!(spring.stiffness, Some(400.0));
        assert_eq!(spring.damping, None, "an absent field takes the default");
        let leaving = motion.windows_out.expect("windows_out");
        assert_eq!(leaving.style.as_deref(), Some("fade"));
        assert_eq!(leaving.duration, Some(180.0));
        assert_eq!(
            motion.windows_move.and_then(|leaf| leaf.bezier),
            Some([0.4, 0.0, 0.2, 1.0])
        );
        let workspaces = motion.workspaces.expect("workspaces");
        assert_eq!(workspaces.style.as_deref(), Some("slidefade"));
        assert_eq!(workspaces.enabled, Some(false));
        let layers = motion.layers.expect("layers");
        assert_eq!(layers.duration, Some(200.0));
        assert_eq!(layers.ease.as_deref(), Some("ease-out"));
        assert_eq!(motion.border.and_then(|leaf| leaf.duration), Some(150.0));
    }

    #[test]
    fn a_workspace_rule_carries_decorations_and_float_gaps() {
        let file: File = serde_json::from_str(
            r#"{
                "workspaces": {
                    "4": {"decorate": false, "float_gaps": [10, 20, 30, 40]},
                    "5": {"float_gaps": 6}
                }
            }"#,
        )
        .expect("should parse");
        let workspaces = file.workspaces.expect("workspaces block");
        let four = workspaces.get(&4).expect("workspace 4");
        assert_eq!(four.decorate, Some(false));
        let gaps = four.float_gaps.expect("four sides");
        assert_eq!(
            (gaps.top, gaps.right, gaps.bottom, gaps.left),
            (10, 20, 30, 40)
        );
        let six = workspaces.get(&5).expect("workspace 5");
        let gaps = six.float_gaps.expect("one number is every side");
        assert_eq!((gaps.top, gaps.right, gaps.bottom, gaps.left), (6, 6, 6, 6));
        assert_eq!(six.decorate, None, "absent is inherited, not false");
    }

    #[test]
    fn a_workspace_rule_carries_its_animation_and_layout_options() {
        let file: File = serde_json::from_str(
            r#"{
                "workspaces": {
                    "6": {
                        "animation": "slidefade",
                        "layout_opts": {"columns": "3", "gap": "8"}
                    }
                }
            }"#,
        )
        .expect("should parse");
        let rule = file
            .workspaces
            .expect("workspaces block")
            .remove(&6)
            .expect("workspace 6");
        assert_eq!(rule.animation.as_deref(), Some("slidefade"));
        let opts = rule.layout_opts.expect("layout options");
        assert_eq!(opts.get("columns").map(String::as_str), Some("3"));
        assert_eq!(opts.get("gap").map(String::as_str), Some("8"));
    }

    #[test]
    fn the_nested_blocks_parse() {
        let file: File = serde_json::from_str(
            r#"{
                "keyboard": {"layout":"us","repeat_rate":25},
                "cursor": {"theme":"Adwaita","size":32,"hide_after_ms":1500,"enable_hyprcursor":false},
                "idle": {"lock_after":300,"lock_delay":10,"lock_command":"swaylock"},
                "magnify": {"step":0.25,"max":6.0},
                "outputs": {"DP-1":{"mode":"2560x1440@120","x":0,"hdr":true}}
            }"#,
        )
        .expect("should parse");
        assert_eq!(file.keyboard.layout.as_deref(), Some("us"));
        assert_eq!(file.keyboard.repeat_rate, Some(25));
        assert_eq!(file.cursor.size, Some(32));
        assert_eq!(file.cursor.hide_after_ms, Some(1500));
        assert_eq!(file.cursor.enable_hyprcursor, Some(false));
        assert_eq!(file.idle.lock_after, Some(300));
        assert_eq!(file.idle.lock_delay, Some(10));
        assert_eq!(file.magnify.step, Some(0.25));
        assert_eq!(file.magnify.max, Some(6.0));
        let dp1 = file.outputs.get("DP-1").expect("DP-1");
        assert_eq!(dp1.mode.as_deref(), Some("2560x1440@120"));
        assert_eq!(dp1.hdr, Some(true));
        // Absent within a block is still absent, not zero.
        assert_eq!(dp1.y, None);
    }

    #[test]
    fn follow_mouse_shrink_parses_when_named_and_stays_absent_when_not() {
        let file: File = serde_json::from_str(
            r#"{"cursor":{"follow_mouse":true,"follow_mouse_threshold":5,"follow_mouse_shrink":4}}"#,
        )
        .expect("should parse");
        assert_eq!(file.cursor.follow_mouse, Some(true));
        assert_eq!(file.cursor.follow_mouse_threshold, Some(5.0));
        assert_eq!(file.cursor.follow_mouse_shrink, Some(4.0));

        // Absent is None, which every apply path reads as 0 — the whole
        // bounding box, as the hover test has always seen it.
        let absent: File =
            serde_json::from_str(r#"{"cursor":{"follow_mouse":true}}"#).expect("should parse");
        assert_eq!(absent.cursor.follow_mouse_shrink, None);
    }

    #[test]
    fn a_negative_follow_mouse_shrink_is_refused_at_the_boundaries() {
        // The file block has no refusal of its own — every field is optional
        // and the values travel as written — so the two readers do the
        // refusing: the runtime message (`config.cursor` in apply.rs) and
        // here, the one spot the hover test cannot come out of wrong.
        // This test pins the parse side only: the negative number is data,
        // and what refuses it is the reader below.
        let file: File =
            serde_json::from_str(r#"{"cursor":{"follow_mouse_shrink":-1}}"#).expect("should parse");
        assert_eq!(file.cursor.follow_mouse_shrink, Some(-1.0));
    }

    #[test]
    fn the_warp_policy_parses_when_named_and_stays_absent_when_not() {
        let file: File =
            serde_json::from_str(r#"{"cursor":{"no_warps":true,"warp_on_change_workspace":2}}"#)
                .expect("should parse");
        assert_eq!(file.cursor.no_warps, Some(true));
        assert_eq!(file.cursor.warp_on_change_workspace, Some(2));

        // Absent is None, which the apply paths read as off — the pointer
        // stays where it was, as it always has on a switch.
        let absent: File =
            serde_json::from_str(r#"{"cursor":{"follow_mouse":true}}"#).expect("should parse");
        assert_eq!(absent.cursor.no_warps, None);
        assert_eq!(absent.cursor.warp_on_change_workspace, None);

        // A value above 2 is data here, as the negative shrink is: the file
        // block does no refusing of its own, and the readers keep what they
        // had rather than inventing a third behaviour.
        let out_of_range: File =
            serde_json::from_str(r#"{"cursor":{"warp_on_change_workspace":7}}"#)
                .expect("should parse");
        assert_eq!(out_of_range.cursor.warp_on_change_workspace, Some(7));
    }

    #[test]
    fn an_output_can_name_an_icc_profile() {
        let file: File =
            serde_json::from_str(r#"{"outputs":{"DP-1":{"icc":"profiles/monitor.icc"}}}"#)
                .expect("should parse");
        assert_eq!(
            file.outputs["DP-1"].icc.as_deref(),
            Some("profiles/monitor.icc")
        );
        // Absent is no calibration, not an empty path to open.
        let absent: File = serde_json::from_str(r#"{"outputs":{"DP-1":{}}}"#).expect("parse");
        assert_eq!(absent.outputs["DP-1"].icc, None);
    }

    #[test]
    fn bar_widgets_parse_by_type() {
        // Each widget names its kind and then the options that kind takes. The
        // default bar does not change — these only add to it.
        let file: File = serde_json::from_str(
            r#"{
                "bar_widgets": [
                    {"type":"disk","path":"/home"},
                    {"type":"disk"},
                    {"type":"weather","location":"New York"},
                    {"type":"volume"},
                    {"type":"mic"},
                    {"type":"battery"},
                    {"type":"ai","provider":"claude","token_env":"MY_CLAUDE_TOKEN"}
                ]
            }"#,
        )
        .expect("should parse");
        assert_eq!(file.bar_widgets.len(), 7);
        assert_eq!(
            file.bar_widgets[0],
            BarWidgetConfig::Disk {
                path: Some("/home".into())
            }
        );
        // A path is optional and defaults to nothing here; the sampler treats
        // None as the root mount.
        assert_eq!(file.bar_widgets[1], BarWidgetConfig::Disk { path: None });
        assert_eq!(
            file.bar_widgets[2],
            BarWidgetConfig::Weather {
                location: Some("New York".into())
            }
        );
        assert_eq!(file.bar_widgets[3], BarWidgetConfig::Volume);
        assert_eq!(file.bar_widgets[4], BarWidgetConfig::Mic);
        assert_eq!(file.bar_widgets[5], BarWidgetConfig::Battery);
        assert_eq!(
            file.bar_widgets[6],
            BarWidgetConfig::Ai {
                provider: AiProvider::Claude,
                token_env: Some("MY_CLAUDE_TOKEN".into()),
                account_id_env: None,
            }
        );
    }

    #[test]
    fn clock_block_parses_and_absence_is_the_engine_s_own_locale() {
        // Every field optional and independent: the common case is naming one
        // of them. A `clock` block that named a locale and nothing else used
        // to be the only way to get a German month, and there was no way at
        // all.
        let file: File = serde_json::from_str(
            r#"{"clock":{"locale":"de-DE","hour12":false,"format":"%a %d %b %H:%M"}}"#,
        )
        .expect("should parse");
        assert_eq!(file.clock.locale.as_deref(), Some("de-DE"));
        assert_eq!(file.clock.hour12, Some(false));
        assert_eq!(file.clock.format.as_deref(), Some("%a %d %b %H:%M"));

        let file: File =
            serde_json::from_str(r#"{"clock":{"hour12":true}}"#).expect("should parse");
        assert_eq!(file.clock.hour12, Some(true));
        // Not "en-US", and not any other tag this side could invent: an absent
        // locale is the shell asking the engine what the session's is.
        assert_eq!(file.clock.locale, None);

        // And an absent block is distinguishable from an empty one only in
        // that neither says anything, which is what apply_config tests for
        // before it forwards a thing.
        let file: File = serde_json::from_str("{}").expect("should parse");
        assert_eq!(file.clock, ClockConfig::default());
    }

    #[test]
    fn lid_parses_as_a_name() {
        let file: File = serde_json::from_str(r#"{"lid":"suspend"}"#).expect("should parse");
        assert_eq!(file.lid.as_deref(), Some("suspend"));
        let file: File = serde_json::from_str("{}").expect("should parse");
        assert_eq!(file.lid, None);
    }

    #[test]
    fn bar_widgets_absent_is_the_default_bar() {
        // No widgets means the default bar, exactly as if the key were not
        // there at all.
        let file: File = serde_json::from_str("{}").expect("should parse");
        assert!(file.bar_widgets.is_empty());
        assert!(file.bar_items.is_none());
    }

    #[test]
    fn bar_items_parse_mixed_modules_and_widgets() {
        // A bar_items override names built-in modules as bare strings and
        // widgets as objects, in whatever order the user wants them drawn.
        let file: File = serde_json::from_str(
            r#"{
                "bar_items": [
                    "net",
                    {"type":"disk","path":"/games"},
                    "clock",
                    {"type":"weather","location":"Pickering, ON, Canada"}
                ]
            }"#,
        )
        .expect("should parse");
        let items = file.bar_items.as_ref().unwrap();
        assert_eq!(items.len(), 4);
        assert_eq!(items[0], BarItemConfig::Module("net".into()));
        assert_eq!(
            items[1],
            BarItemConfig::Widget(BarWidgetConfig::Disk {
                path: Some("/games".into())
            })
        );
        assert_eq!(items[2], BarItemConfig::Module("clock".into()));
        assert_eq!(
            items[3],
            BarItemConfig::Widget(BarWidgetConfig::Weather {
                location: Some("Pickering, ON, Canada".into())
            })
        );
    }

    #[test]
    fn bar_items_empty_still_overrides() {
        // Present but empty: the user asked for no right-side contents at all.
        let file: File = serde_json::from_str(r#"{"bar_items":[]}"#).expect("should parse");
        assert_eq!(file.bar_items.as_ref().unwrap().len(), 0);
    }

    #[test]
    fn rules_and_theme_stay_json() {
        // They go to the shell as parsed JSON rather than a string, so it does
        // not parse twice inside a message it already parsed.
        let file: File = serde_json::from_str(
            r##"{"rules":[{"app_id":"foot","floating":true}],"theme":{"accent":"#ff0000"}}"##,
        )
        .expect("should parse");
        assert!(file.rules.as_ref().unwrap().is_array());
        assert!(file.theme.as_ref().unwrap().is_object());
    }

    #[test]
    fn gaps_block_parses() {
        let set: File = serde_json::from_str(r#"{"gaps":{"inner":15}}"#).expect("should parse");
        assert_eq!(set.gaps.inner, Some(15));
        // Absent within the block, and an absent block, are both absent.
        let empty_block: File = serde_json::from_str(r#"{"gaps":{}}"#).expect("should parse");
        assert_eq!(empty_block.gaps.inner, None);
        let absent: File = serde_json::from_str("{}").expect("should parse");
        assert_eq!(absent.gaps, GapsConfig::default());
    }

    #[test]
    fn numbered_workspace_rules_parse() {
        let file: File = serde_json::from_str(
            r#"{"workspaces":{"2":{"output":"DP-2","layout":"scrolling","tiling_mode":"grid","gaps":{"inner":12,"smart":true}}}}"#,
        )
        .expect("should parse");
        let rule = &file.workspaces.expect("workspace rules")[&2];
        assert_eq!(rule.output.as_deref(), Some("DP-2"));
        assert_eq!(rule.layout.as_deref(), Some("scrolling"));
        assert_eq!(rule.tiling_mode.as_deref(), Some("grid"));
        assert_eq!(rule.gaps.inner, Some(12));
        assert_eq!(rule.gaps.smart, Some(true));
    }

    #[test]
    fn workspace_numbers_are_positive_and_not_limited_to_nine() {
        let dir =
            std::env::temp_dir().join(format!("viewport-workspace-rules-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{"workspaces":{"10":{"layout":"tiling"}}}"#).expect("config");
        let file = load(&path)
            .expect("workspace 10 should load")
            .expect("config");
        assert!(file.workspaces.expect("workspace rules").contains_key(&10));
        std::fs::write(&path, r#"{"workspaces":{"0":{"layout":"tiling"}}}"#).expect("config");
        let error = load(&path).expect_err("workspace 0 must fail").to_string();
        assert!(error.contains("must be positive"), "{error}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn border_block_parses() {
        let set: File = serde_json::from_str(
            r#"{"border":{"radius":12,"width":3,"smart":true,"animated":true}}"#,
        )
        .expect("should parse");
        assert_eq!(set.border.radius, Some(12));
        assert_eq!(set.border.width, Some(3));
        assert_eq!(set.border.smart, Some(true));
        assert_eq!(set.border.animated, Some(true));
        // Absent is not false: it follows `gaps.smart`, and only the shell can
        // tell those apart, so it has to reach the wire as absent.
        let quiet: File = serde_json::from_str(r#"{"border":{}}"#).expect("should parse");
        assert_eq!(quiet.border.smart, None);
        assert_eq!(quiet.border.animated, None);
        // Zero is a decision — square corners — and not an absent field.
        let square: File =
            serde_json::from_str(r#"{"border":{"radius":0}}"#).expect("should parse");
        assert_eq!(square.border.radius, Some(0));
        assert_ne!(square.border, BorderConfig::default());
        let absent: File = serde_json::from_str("{}").expect("should parse");
        assert_eq!(absent.border, BorderConfig::default());
    }

    #[test]
    fn the_wallpaper_keys_parse() {
        let file: File =
            serde_json::from_str(r#"{"wallpaper":"~/wall.png","wallpaper_mode":"fit"}"#)
                .expect("should parse");
        assert_eq!(file.wallpaper.as_deref(), Some("~/wall.png"));
        assert_eq!(file.wallpaper_mode.as_deref(), Some("fit"));
        // Absent is the shell's own background, and an empty string is how a
        // file asks for it back — the two have to stay distinguishable, or a
        // reload could not remove a wallpaper it had set.
        let absent: File = serde_json::from_str("{}").expect("should parse");
        assert_eq!(absent.wallpaper, None);
        let cleared: File = serde_json::from_str(r#"{"wallpaper":""}"#).expect("should parse");
        assert_eq!(cleared.wallpaper.as_deref(), Some(""));
    }

    #[test]
    fn the_wallpaper_modes_are_the_ones_stylix_writes() {
        // stylix's `imageScalingMode` is handed across unchanged by a themed
        // NixOS session, so these five names are a compatibility promise and
        // not a vocabulary of ours.
        for mode in ["stretch", "fill", "fit", "center", "tile"] {
            assert_eq!(parse_wallpaper_mode(mode).unwrap(), mode);
        }
        // Case and spacing are what a config file has, not a mistake.
        assert_eq!(parse_wallpaper_mode(" Fill ").unwrap(), "fill");
        // And sway's two names for the same fittings, because swaybg is what
        // most people set a wallpaper with before they set one here.
        assert_eq!(parse_wallpaper_mode("cover").unwrap(), "fill");
        assert_eq!(parse_wallpaper_mode("contain").unwrap(), "fit");
    }

    #[test]
    fn an_unknown_wallpaper_mode_is_refused_rather_than_filled() {
        // The mode is the difference between a photo and a stretched photo, so
        // a typo silently becoming `fill` is a setting that looks ignored.
        let error = parse_wallpaper_mode("zoom")
            .expect_err("not a mode")
            .to_string();
        assert!(error.contains("fill"), "{error}");
    }

    #[test]
    fn a_wallpaper_path_becomes_a_url_the_page_can_load() {
        let dir = std::env::temp_dir().join("viewport wallpaper test");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let file = dir.join("wall paper.png");
        std::fs::write(&file, "not really a png").expect("write");

        let url = wallpaper_value(&file.to_string_lossy(), "--wallpaper").expect("exists");
        assert!(url.starts_with("file:///"), "{url}");
        // The same encoding `--url` needs, and for the same reason: a picture
        // in a directory with a space in it is not a URI until the space is.
        assert!(!url.contains(' '), "a space survived: {url}");
        // Both spaces in the file's own name, and however many the temporary
        // directory above it happens to carry.
        assert!(url.ends_with("/wall%20paper.png"), "{url}");
        assert!(url.contains("wallpaper%20test"), "{url}");

        // A missing one is named, and named as whatever asked for it — the
        // point of the message is that somebody can find what they typed.
        let error = wallpaper_value("/nowhere/wall.png", "wallpaper").expect_err("missing");
        assert!(error.to_string().starts_with("wallpaper:"), "{error}");

        // And `~`, which a config file is entitled to write because it is not
        // a shell and nothing else in the process would expand it.
        let home = std::env::var("HOME").expect("a home directory");
        let in_home = std::path::Path::new(&home).join("viewport-wallpaper-test.png");
        std::fs::write(&in_home, "not really a png").expect("write");
        let url = wallpaper_value("~/viewport-wallpaper-test.png", "wallpaper").expect("exists");
        assert_eq!(
            url,
            format!("file://{}", in_home.display()),
            "a leading ~ was not expanded"
        );
        let _ = std::fs::remove_file(&in_home);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_colour_or_a_gradient_is_a_wallpaper_too() {
        // Not every wallpaper is a photograph. These are passed through
        // untouched — resolving them as paths would refuse what was asked.
        for css in [
            "#1a1b26",
            "rgb(26, 27, 38)",
            "transparent",
            "linear-gradient(#1a1b26, #24283b)",
            "radial-gradient(circle at 20% 0, #24283b, #1a1b26)",
            // The spelling somebody arriving from a CSS background writes.
            "url(/pic/wall.png)",
        ] {
            assert_eq!(
                wallpaper_value(css, "wallpaper").expect("a css value"),
                css,
                "{css} was not passed through"
            );
        }
        // And whitespace around one, which is what a config file has.
        assert_eq!(
            wallpaper_value("  #1a1b26  ", "wallpaper").unwrap(),
            "#1a1b26"
        );
    }

    #[test]
    fn a_path_that_ends_in_a_bracket_is_still_a_path() {
        // The rule is `name(...)` with a CSS identifier in front, so a holiday
        // picture with a number after it is not mistaken for a function.
        assert!(!looks_like_css("/home/me/holiday (1)"));
        assert!(!looks_like_css("wall.png"));
        assert!(!looks_like_css("~/Pictures/wall.png"));
        assert!(looks_like_css("rgb(0,0,0)"));
        assert!(looks_like_css("#fff"));
    }

    #[test]
    fn a_colour_written_by_name_says_how_to_write_it() {
        // `"wallpaper": "black"` is a relative path as far as this can tell,
        // and "black does not exist" is a message about the wrong thing.
        // Named colours are not accepted, because a relative path is a real
        // way to name a picture and there is no telling the two apart.
        let error = wallpaper_value("black", "wallpaper")
            .expect_err("not a file")
            .to_string();
        assert!(error.contains("#rrggbb"), "{error}");
    }

    #[test]
    fn a_missing_file_is_not_an_error() {
        let missing = std::path::Path::new("/nonexistent/viewport/config.json");
        assert!(matches!(load(missing), Ok(None)));
    }

    #[test]
    fn a_malformed_file_names_where() {
        let dir = std::env::temp_dir().join("viewport-config-test");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("bad.json");
        std::fs::write(&path, "{ \"terminal\": }").expect("write");
        let error = load(&path).expect_err("should fail").to_string();
        // The path and the position, so a misplaced comma is findable rather
        // than "config is invalid".
        assert!(error.contains("bad.json"), "{error}");
        assert!(error.contains("line"), "{error}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_space_in_the_path_is_encoded() {
        // The case this exists for: a package unpacked under "Telegram
        // Desktop". Unencoded, the URL is not a URI at all and the shell that
        // loads is not the one that was named.
        let dir = std::env::temp_dir().join("viewport url test/shell");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let file = dir.join("index.html");
        std::fs::write(&file, "<html></html>").expect("write");

        let url = shell_url(&format!("file://{}", file.display())).expect("a file that exists");
        assert!(!url.contains(' '), "a space survived: {url}");
        assert!(url.contains("%20"), "the space was not encoded: {url}");

        // And the same file named as a plain path, which is what someone types.
        let from_path = shell_url(&file.to_string_lossy()).expect("a path that exists");
        assert!(from_path.starts_with("file:///"), "{from_path}");
        assert!(from_path.contains("%20"), "{from_path}");

        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("viewport url test"));
    }

    #[test]
    fn a_missing_file_is_named_rather_than_silently_ignored() {
        // Falling back to the default shell here is what made a typo look like
        // a compositor that ignores --url.
        let error = shell_url("/definitely/not/here/index.html").expect_err("missing");
        assert!(error.to_string().contains("does not exist"), "{error}");

        let error = shell_url("file:///definitely/not/here/index.html").expect_err("missing");
        assert!(error.to_string().contains("does not exist"), "{error}");
    }

    #[test]
    fn an_already_encoded_url_is_not_encoded_twice() {
        // %20 becoming %2520 would break a URL that was already correct.
        let dir = std::env::temp_dir().join("viewport url test2/a b");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let file = dir.join("index.html");
        std::fs::write(&file, "x").expect("write");

        let encoded = format!("file://{}", file.display().to_string().replace(' ', "%20"));
        let url = shell_url(&encoded).expect("exists");
        assert!(!url.contains("%2520"), "double-encoded: {url}");
        assert_eq!(url, encoded);

        // Query strings and fragments belong to the URL, not the filesystem path.
        let with_query = format!("{encoded}?debug=1#top");
        assert_eq!(
            shell_url(&with_query).expect("file URL with query and fragment"),
            with_query
        );

        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("viewport url test2"));
    }

    #[test]
    fn a_remote_url_is_left_alone_and_not_checked_on_disk() {
        // An http shell that is not up yet is a waiting game, not a mistake.
        assert_eq!(
            shell_url("http://localhost:8000/index.html").expect("remote"),
            "http://localhost:8000/index.html"
        );
        assert!(shell_url("").is_err(), "nothing to load");
    }

    #[test]
    fn a_non_loopback_shell_url_needs_the_override() {
        if viewport_ipc::js::remote_shell_allowed() {
            // The test process is running with the override; there is nothing
            // to prove about the default.
            return;
        }
        let error = shell_url("https://example.com/shell").expect_err("remote shell");
        let message = error.to_string();
        assert!(message.contains("VIEWPORT_ALLOW_REMOTE_SHELL"), "{message}");
        assert!(message.contains("https://example.com/shell"), "{message}");
    }

    #[test]
    fn an_unknown_tiling_mode_is_refused_rather_than_passed_on() {
        // The compositor has no layout, so an unknown name would reach the
        // shell, match no arrangement, and leave the tree manual with nothing
        // anywhere saying why.
        let file: File = serde_json::from_str(r#"{"tiling_mode": "fibonacci"}"#).expect("parses");
        assert_eq!(file.tiling_mode.as_deref(), Some("fibonacci"));
        // Rejection happens in apply_config, which is what the log line is
        // attached to; the file itself carries whatever was written.
    }

    #[test]
    fn the_tiling_modes_round_trip() {
        for mode in ["manual", "master-stack", "spiral", "bsp", "grid"] {
            let file: File =
                serde_json::from_str(&format!(r#"{{"tiling_mode": "{mode}"}}"#)).expect("parses");
            assert_eq!(file.tiling_mode.as_deref(), Some(mode));
        }
    }

    #[test]
    fn an_xwayland_scale_is_off_auto_or_a_whole_number() {
        let name = |text: &str| XwaylandScaleSetting::Name(text.to_owned());
        assert_eq!(
            parse_xwayland_scale(&name("off")).unwrap(),
            XwaylandScale::Off
        );
        assert_eq!(
            parse_xwayland_scale(&name(" AUTO ")).unwrap(),
            XwaylandScale::Auto
        );
        // A file may spell the number as a string; both mean the same, and
        // one of the two working would be a bug report about JSON types.
        assert_eq!(
            parse_xwayland_scale(&name("1")).unwrap(),
            XwaylandScale::Off
        );
        assert_eq!(
            parse_xwayland_scale(&XwaylandScaleSetting::Factor(1.0)).unwrap(),
            XwaylandScale::Off
        );
        assert_eq!(
            parse_xwayland_scale(&XwaylandScaleSetting::Factor(2.0)).unwrap(),
            XwaylandScale::Fixed(2)
        );
        // Refused, not rounded: see parse_xwayland_scale.
        assert!(parse_xwayland_scale(&XwaylandScaleSetting::Factor(1.5)).is_err());
        assert!(parse_xwayland_scale(&XwaylandScaleSetting::Factor(0.0)).is_err());
        assert!(parse_xwayland_scale(&XwaylandScaleSetting::Factor(200.0)).is_err());
        assert!(parse_xwayland_scale(&name("2x")).is_err());
    }

    #[test]
    fn the_xwayland_block_parses_either_shape() {
        let file: File = serde_json::from_str(r#"{"xwayland": {"scale": 2}}"#).expect("parses");
        assert_eq!(file.xwayland.scale, Some(XwaylandScaleSetting::Factor(2.0)));
        let file: File =
            serde_json::from_str(r#"{"xwayland": {"scale": "auto"}}"#).expect("parses");
        assert_eq!(
            file.xwayland.scale,
            Some(XwaylandScaleSetting::Name("auto".to_owned()))
        );
        // Absent is absent, which is what keeps a file that says nothing
        // about X11 from changing what X11 clients see.
        let file: File = serde_json::from_str("{}").expect("parses");
        assert_eq!(file.xwayland.scale, None);
    }

    #[test]
    fn the_xwayland_scale_comes_from_the_sharpest_monitor() {
        // Off is off no matter what is plugged in.
        assert_eq!(pick_xwayland_scale(XwaylandScale::Off, [2.0, 3.0]), 1);
        // A fixed number ignores the monitors entirely — that is the point of
        // spelling one out rather than asking for auto.
        assert_eq!(pick_xwayland_scale(XwaylandScale::Fixed(3), [1.0]), 3);

        assert_eq!(pick_xwayland_scale(XwaylandScale::Auto, [1.0]), 1);
        assert_eq!(pick_xwayland_scale(XwaylandScale::Auto, [2.0]), 2);
        // The mixed-DPI desk, which is the case with no right answer: a 2x
        // laptop panel beside a 1x monitor picks 2, so the panel is sharp and
        // the monitor merely draws more pixels than it needs.
        assert_eq!(pick_xwayland_scale(XwaylandScale::Auto, [1.0, 2.0]), 2);
        assert_eq!(pick_xwayland_scale(XwaylandScale::Auto, [2.0, 1.0]), 2);
        assert_eq!(pick_xwayland_scale(XwaylandScale::Auto, [3.0, 1.0, 2.0]), 3);
        // Fractional scales round to the integer the toolkits can carry.
        assert_eq!(pick_xwayland_scale(XwaylandScale::Auto, [1.5]), 2);
        assert_eq!(pick_xwayland_scale(XwaylandScale::Auto, [1.25]), 1);
        assert_eq!(pick_xwayland_scale(XwaylandScale::Auto, [1.25, 1.75]), 2);
        // No monitors at all — headless, or a session started before any
        // connector came up — is 1 rather than a panic or a zero.
        assert_eq!(pick_xwayland_scale(XwaylandScale::Auto, []), 1);
        // Nonsense from a config file that got a scale of zero past the
        // output parser: never below 1, never above the cap.
        assert_eq!(pick_xwayland_scale(XwaylandScale::Auto, [0.0]), 1);
        assert_eq!(pick_xwayland_scale(XwaylandScale::Auto, [f64::NAN, 2.0]), 2);
        assert_eq!(pick_xwayland_scale(XwaylandScale::Auto, [1000.0]), 8);
    }

    #[test]
    fn the_layout_models_round_trip() {
        // The same five names `--layout` takes and apply_config checks
        // against. A model added to one and not the others is a config key
        // that parses, is rejected, and leaves the keymap built for something
        // else.
        for layout in ["tiling", "scrolling", "solar", "matrix", "canvas"] {
            let file: File =
                serde_json::from_str(&format!(r#"{{"layout": "{layout}"}}"#)).expect("parses");
            assert_eq!(file.layout.as_deref(), Some(layout));
        }
    }

    #[test]
    fn layout_extension_paths_resolve_beside_the_config() {
        let dir =
            std::env::temp_dir().join(format!("viewport-layout-extension-{}", std::process::id()));
        let scripts = dir.join("my layouts");
        std::fs::create_dir_all(&scripts).expect("mkdir");
        std::fs::write(scripts.join("monocle.js"), "registerLayout('monocle', {})")
            .expect("script");
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            r#"{"layout":"monocle","layout_extensions":{"monocle":"my layouts/monocle.js"}}"#,
        )
        .expect("config");

        let file = load(&path).expect("valid config").expect("present");
        let url = &file.layout_extensions.expect("manifest")["monocle"];
        assert!(url.starts_with("file:///"), "{url}");
        assert!(url.ends_with("/my%20layouts/monocle.js"), "{url}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn layout_extensions_cannot_replace_builtins() {
        let dir = std::env::temp_dir().join(format!(
            "viewport-layout-replacement-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("bad.js"), "").expect("script");
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{"layout_extensions":{"tiling":"bad.js"}}"#).expect("config");
        let error = load(&path).expect_err("built-in replacement").to_string();
        assert!(error.contains("cannot replace"), "{error}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_missing_layout_script_is_left_for_the_shell_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "viewport-missing-layout-extension-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            r#"{"layout":"gone","layout_extensions":{"gone":"gone.js"}}"#,
        )
        .expect("config");
        let file = load(&path)
            .expect("config remains usable")
            .expect("present");
        assert!(file.layout_extensions.expect("manifest")["gone"].ends_with("/gone.js"));
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn widget_extension_paths_resolve_beside_the_config() {
        let dir =
            std::env::temp_dir().join(format!("viewport-widget-extension-{}", std::process::id()));
        let scripts = dir.join("my widgets");
        std::fs::create_dir_all(&scripts).expect("mkdir");
        std::fs::write(
            scripts.join("battery.js"),
            "registerWidget('battery_graph', {})",
        )
        .expect("script");
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            r#"{"widget_extensions":{"battery_graph":"my widgets/battery.js"}}"#,
        )
        .expect("config");

        let file = load(&path).expect("valid config").expect("present");
        let url = &file.widget_extensions.expect("manifest")["battery_graph"];
        assert!(url.starts_with("file:///"), "{url}");
        assert!(url.ends_with("/my%20widgets/battery.js"), "{url}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn wallpaper_extension_paths_resolve_beside_the_config() {
        let dir = std::env::temp_dir().join(format!(
            "viewport-wallpaper-extension-{}",
            std::process::id()
        ));
        let scripts = dir.join("my wallpapers");
        std::fs::create_dir_all(&scripts).expect("mkdir");
        std::fs::write(
            scripts.join("gradient.js"),
            "registerWallpaper('gradient', { apply() {} })",
        )
        .expect("script");
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            r#"{"wallpaper_extensions":{"gradient":"my wallpapers/gradient.js"},"wallpaper_extension":"gradient","wallpaper_options":{"duration":24}}"#,
        )
        .expect("config");

        let file = load(&path).expect("valid config").expect("present");
        let url = &file.wallpaper_extensions.expect("manifest")["gradient"];
        assert!(url.starts_with("file:///"), "{url}");
        assert!(url.ends_with("/my%20wallpapers/gradient.js"), "{url}");
        assert_eq!(file.wallpaper_extension.as_deref(), Some("gradient"));
        assert_eq!(file.wallpaper_options.expect("options")["duration"], 24);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn notification_extension_paths_resolve_beside_the_config() {
        let dir = std::env::temp_dir().join(format!(
            "viewport-notification-extension-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(
            dir.join("badges.js"),
            "registerNotification('badges', { render() {} })",
        )
        .expect("script");
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            r#"{"notification_extensions":{"badges":"badges.js"},"notification_extension":"badges"}"#,
        )
        .expect("config");

        let file = load(&path).expect("valid config").expect("present");
        let url = &file.notification_extensions.expect("manifest")["badges"];
        assert!(url.starts_with("file:///"), "{url}");
        assert!(url.ends_with("/badges.js"), "{url}");
        assert_eq!(file.notification_extension.as_deref(), Some("badges"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_output_can_name_its_own_wallpaper_extension() {
        let file: File = serde_json::from_str(
            r#"{"outputs":{
                "DP-1":{"wallpaper_extension":"gradient","wallpaper_options":{"duration":12}},
                "DP-3":{"wallpaper_extension":""},
                "DP-5":{"mode":"2560x1440@120"}
            }}"#,
        )
        .expect("should parse");
        let dp1 = file.outputs.get("DP-1").expect("DP-1");
        assert_eq!(dp1.wallpaper_extension.as_deref(), Some("gradient"));
        assert_eq!(
            dp1.wallpaper_options.as_ref().expect("options")["duration"],
            12
        );
        // An empty string is a decision (no extension on this output), not absent.
        let dp3 = file.outputs.get("DP-3").expect("DP-3");
        assert_eq!(dp3.wallpaper_extension.as_deref(), Some(""));
        // An output that names none follows the page-level selection.
        let dp5 = file.outputs.get("DP-5").expect("DP-5");
        assert_eq!(dp5.wallpaper_extension, None);
    }

    #[test]
    fn the_wallpaper_oled_guard_mode_parses() {
        let file: File =
            serde_json::from_str(r#"{"wallpaper_oled_guard":"refuse"}"#).expect("should parse");
        assert_eq!(file.wallpaper_oled_guard.as_deref(), Some("refuse"));
        // Absent is the shell's default (warn), carried as absent.
        let absent: File = serde_json::from_str("{}").expect("should parse");
        assert_eq!(absent.wallpaper_oled_guard, None);
    }

    #[test]
    fn the_idle_dim_keys_parse() {
        let file: File =
            serde_json::from_str(r#"{"idle":{"blank_after":900,"dim_after":300,"dim_floor":0.1}}"#)
                .expect("should parse");
        assert_eq!(file.idle.dim_after, Some(300));
        assert_eq!(file.idle.dim_floor, Some(0.1));
        // Absent is no dim, distinct from a floor of 0.
        let absent: File =
            serde_json::from_str(r#"{"idle":{"blank_after":900}}"#).expect("should parse");
        assert_eq!(absent.idle.dim_after, None);
        assert_eq!(absent.idle.dim_floor, None);
    }

    #[test]
    fn the_game_mode_key_parses() {
        let file: File = serde_json::from_str(r#"{"game_mode":true}"#).expect("should parse");
        assert_eq!(file.game_mode, Some(true));
        let absent: File = serde_json::from_str("{}").expect("should parse");
        assert_eq!(absent.game_mode, None);
    }

    #[test]
    fn the_lock_transparent_key_parses() {
        let file: File =
            serde_json::from_str(r#"{"lock_transparent":true}"#).expect("should parse");
        assert_eq!(file.lock_transparent, Some(true));
        // Absent is the opaque, fail-closed cover.
        let absent: File = serde_json::from_str("{}").expect("should parse");
        assert_eq!(absent.lock_transparent, None);
    }

    #[test]
    fn widget_extensions_reject_remote_urls() {
        let dir =
            std::env::temp_dir().join(format!("viewport-widget-remote-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            r#"{"widget_extensions":{"battery_graph":"https://example.com/battery.js"}}"#,
        )
        .expect("config");
        let error = load(&path).expect_err("remote url").to_string();
        assert!(error.contains("only local script paths"), "{error}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn widget_extensions_cannot_replace_builtins() {
        let dir = std::env::temp_dir().join(format!(
            "viewport-widget-replacement-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("bad.js"), "").expect("script");
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{"widget_extensions":{"clock":"bad.js"}}"#).expect("config");
        let error = load(&path).expect_err("built-in replacement").to_string();
        assert!(error.contains("cannot replace"), "{error}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn widget_extensions_reject_invalid_names() {
        let dir = std::env::temp_dir().join(format!("viewport-widget-name-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("bad.js"), "").expect("script");
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{"widget_extensions":{"bad name":"bad.js"}}"#).expect("config");
        let error = load(&path).expect_err("invalid name").to_string();
        assert!(error.contains("invalid widget extension name"), "{error}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_custom_bar_widget_config_parses_with_and_without_options() {
        let with: File = serde_json::from_str(
            r#"{"bar_widgets":[{"type":"custom","name":"battery_graph","options":{"color":"red"}}]}"#,
        )
        .expect("parses");
        let widget = with.bar_widgets[0].clone();
        assert_eq!(
            widget,
            BarWidgetConfig::Custom {
                name: "battery_graph".into(),
                options: Some(serde_json::json!({ "color": "red" })),
            }
        );

        let without: File = serde_json::from_str(
            r#"{"bar_items":["clock",{"type":"custom","name":"battery_graph"}]}"#,
        )
        .expect("parses");
        let item = without.bar_items.expect("items")[1].clone();
        assert_eq!(
            item,
            BarItemConfig::Widget(BarWidgetConfig::Custom {
                name: "battery_graph".into(),
                options: None,
            })
        );
    }

    #[test]
    fn encode_path_and_percent_decode_preserve_slashes_and_handle_malformed_escapes() {
        let encoded = super::encode_path("/tmp/a b?c#d%e/ü-._~");
        assert_eq!(encoded, "/tmp/a%20b%3Fc%23d%25e/%C3%BC-._~");
        assert_eq!(super::percent_decode(&encoded), "/tmp/a b?c#d%e/ü-._~");
        // Malformed or truncated escapes pass through untouched rather than panicking.
        assert_eq!(super::percent_decode("/tmp/%ZZ/%2"), "/tmp/%ZZ/%2");
    }

    #[test]
    fn layout_extension_names_reject_empty_spaces_and_path_separators() {
        assert!(super::layout_extension_name_allowed("my-layout_2"));
        for bad in ["", "my layout", "a/b", "a.b", "a;b"] {
            assert!(
                !super::layout_extension_name_allowed(bad),
                "{bad:?} should be refused"
            );
        }
    }

    #[test]
    fn legacy_flat_rules_regex_flags_and_multi_rule_precedence_characterization() {
        let legacy = serde_json::json!([
            {"app_id": "keepass", "capture": false},
            {"title": "Bank", "capture": false},
        ]);
        assert!(!super::initially_allows_capture(
            Some(&legacy),
            "org.keepassxc.KeePassXC",
            "Main",
            None
        ));
        assert!(!super::initially_allows_capture(
            Some(&legacy),
            "firefox",
            "My bank login",
            None
        ));
        assert!(super::initially_allows_capture(
            Some(&legacy),
            "foot",
            "shell",
            None
        ));

        // JS flags (d/g/u/v/y) are accepted; unknown flag 'z' rejects the match;
        // an uncompilable JS lookbehind fails closed (treated as possible match).
        let js_flag = serde_json::json!([
            {"match": {"title": {"regex": "^secret$", "flags": "ig"}}, "capture": false}
        ]);
        assert!(!super::initially_allows_capture(
            Some(&js_flag),
            "foot",
            "SECRET",
            None
        ));
        let bad_flag = serde_json::json!([
            {"match": {"title": {"regex": "^secret$", "flags": "z"}}, "capture": false}
        ]);
        assert!(super::initially_allows_capture(
            Some(&bad_flag),
            "foot",
            "secret",
            None
        ));
        let lookbehind = serde_json::json!([
            {"match": {"title": {"regex": "(?<=foo)bar"}}, "capture": false}
        ]);
        assert!(!super::initially_allows_capture(
            Some(&lookbehind),
            "foot",
            "anything",
            None
        ));

        // rule_flag is sticky-true across matching rules; rule_text is first-match.
        let multi = serde_json::json!([
            {"match": {"app_id": "mpv"}, "no_auto_hdr": true, "tonemap": "clamp"},
            {"match": {"app_id": "mpv"}, "no_auto_hdr": false, "tonemap": "off"},
        ]);
        assert_eq!(
            super::rule_flag(Some(&multi), "no_auto_hdr", "mpv", "", None),
            Some(true)
        );
        assert_eq!(
            super::rule_text(Some(&multi), "tonemap", "mpv", "", None),
            Some("clamp")
        );
    }

    #[test]
    fn pick_mode_selects_exact_refresh_fastest_fallback_and_max_refresh() {
        let modes = [
            ((1920, 1080), 60),
            ((1920, 1080), 144),
            ((2560, 1440), 60),
            ((2560, 1440), 120),
            ((1280, 720), 360),
        ];

        // Exact size and refresh rate.
        let cfg = OutputConfig {
            mode: Some("1920x1080@60".into()),
            ..Default::default()
        };
        assert_eq!(super::pick_mode_index(&modes, &cfg), Some(0));

        // Size without refresh picks the fastest mode at that size.
        let cfg = OutputConfig {
            mode: Some("1920x1080".into()),
            ..Default::default()
        };
        assert_eq!(super::pick_mode_index(&modes, &cfg), Some(1));

        // Missing refresh falls back to the fastest matching size.
        let cfg = OutputConfig {
            mode: Some("2560x1440@240".into()),
            ..Default::default()
        };
        assert_eq!(super::pick_mode_index(&modes, &cfg), Some(3));

        // Malformed refresh rate refuses the whole spec.
        let cfg = OutputConfig {
            mode: Some("1920x1080@NaN".into()),
            ..Default::default()
        };
        assert_eq!(super::pick_mode_index(&modes, &cfg), None);

        // max_refresh picks the fastest mode at the largest resolution (not 720p@360).
        let cfg = OutputConfig {
            max_refresh: Some(true),
            ..Default::default()
        };
        assert_eq!(super::pick_mode_index(&modes, &cfg), Some(3));

        // No mode or max_refresh -> None (caller uses preferred mode).
        assert_eq!(
            super::pick_mode_index(&modes, &OutputConfig::default()),
            None
        );
    }

    #[test]
    fn extensions_config_resolves_relative_dirs_and_validates_ids() {
        let dir = std::env::temp_dir().join(format!("viewport-cfg-ext-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");

        std::fs::write(
            &path,
            r#"{
              "extensions": {
                "enabled": true,
                "hot_reload": false,
                "dirs": ["my-exts"],
                "enable": ["workspace-pill"],
                "disable": ["broken_ext"]
              }
            }"#,
        )
        .unwrap();
        let file = super::load(&path).unwrap().unwrap();
        assert_eq!(file.extensions.enabled, Some(true));
        assert_eq!(file.extensions.hot_reload, Some(false));
        assert_eq!(
            file.extensions.dirs.as_deref(),
            Some(&[dir.join("my-exts").to_string_lossy().into_owned()][..])
        );
        assert_eq!(
            file.extensions.enable.as_deref(),
            Some(&["workspace-pill".to_owned()][..])
        );
        assert_eq!(
            file.extensions.disable.as_deref(),
            Some(&["broken_ext".to_owned()][..])
        );

        // Remote URLs in extensions.dirs are refused.
        std::fs::write(
            &path,
            r#"{"extensions":{"dirs":["https://evil.test/ext"]}}"#,
        )
        .unwrap();
        assert!(super::load(&path).is_err());

        // Path traversal / invalid IDs in enable/disable are refused.
        std::fs::write(&path, r#"{"extensions":{"disable":["../evil"]}}"#).unwrap();
        assert!(super::load(&path).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
