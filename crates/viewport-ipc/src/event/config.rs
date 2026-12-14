// SPDX-License-Identifier: MIT
//
// Config payload types carried on `Event::Config`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    /// `"tiling"` when unset in the config file.
    pub layout: String,
    /// Explicit user scripts accepted by the compositor, with local paths
    /// resolved to URLs the shell can load directly.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layout_extensions: Vec<LayoutExtension>,
    /// Explicit user widget scripts accepted by the compositor, with local
    /// paths resolved to URLs the shell can load directly.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub widget_extensions: Vec<WidgetExtension>,
    /// Explicit user wallpaper scripts accepted by the compositor, with local
    /// paths resolved to URLs the shell can load directly. Same bargain as the
    /// widget and layout manifests: the compositor never parses the script, it
    /// only validates the name and resolves the path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wallpaper_extensions: Vec<WallpaperExtension>,
    /// User notification scripts, resolved to URLs the shell can load, the same
    /// shape as the wallpaper manifest. The selected one is named by
    /// `notification_extension`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notification_extensions: Vec<NotificationExtension>,
    /// The name of a `notification_extensions` script to draw or filter
    /// notification popups with. Absent means the shell's own popups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notification_extension: Option<String>,
    pub logo: bool,
    pub tutorial: bool,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bar: Option<String>,

    /// Whether the floating `auto` bar blurs the windows behind it. Always
    /// present rather than optional, like `dark_mode`: the compositor has an
    /// answer even when the config file says nothing, and a shell left to
    /// guess would either draw glass a desk asked it not to or an opaque bar
    /// where the desk wanted glass. False leaves the bar flat; the docked and
    /// hidden modes blur nothing either way.
    #[serde(default = "yes")]
    pub bar_blur: bool,

    /// The keymap as it actually stands, so the shell can show it.
    ///
    /// The bindings live here and nowhere else — a few chords exist only in one
    /// layout, a config file may add or shadow any of them — so a shell that
    /// listed them from a table of its own would be describing a keyboard
    /// nobody has. This is what the compositor will really act on, in the order
    /// it matches them.
    ///
    /// Empty for a shell that never asked, and omitted from the wire then, so
    /// nothing changes for one written before this existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub binds: Vec<Bind>,

    /// Window rules, handed over as parsed JSON rather than a string so the
    /// shell does not parse twice inside a message it already parsed. Omitted
    /// entirely when unset, and also when the stored text fails to parse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<serde_json::Value>,

    /// The window gap settings, carried from the config file to the shell,
    /// which lands them on the `--gap` (inner) and `--gap-outer` custom
    /// properties every layout reads through `gapPx()` / `gapOuterPx()`,
    /// plus the `smart` toggle that drops the inner gap on a single window.
    /// Absent means the shell keeps its own defaults (inner 8, outer 0, smart
    /// off), so a message that omits it from an older build behaves as it
    /// always did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gaps: Option<Gaps>,

    /// The window border settings, carried from the config file to the shell,
    /// which lands them on the `--window-radius` and `--window-border` custom
    /// properties `.window` draws its corners and its edge with.
    ///
    /// The compositor reads the same number: a rounded border with a
    /// square-cornered client drawn over it is a border that is not there, so
    /// the client is cropped to the corners the shell drew — see
    /// `render::RoundedRenderElement`. Absent means the shell's own default,
    /// which is `--radius`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border: Option<Border>,

    /// When the pointer image leaves the screen, as the `cursor` block in the
    /// config file. Carried so the settings panel can show the switch in the
    /// position it really is, and so `config.save` writes the same shape the
    /// config file reads — unlike `gaps` and `border` the shell draws nothing
    /// from it, the cursor is the compositor's to draw. Absent means the
    /// compositor keeps whatever it had — a message from a build that
    /// predates this key behaves as a desk that never hides the cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<Cursor>,

    /// Compositor-side opacity multipliers. Absent preserves the historical
    /// fully opaque policy; the shell's own per-frame opacity remains a
    /// separate input and is multiplied by this policy at render time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opacity: Option<Opacity>,

    /// How the shell animates, carried from the config file to the shell. The
    /// compositor draws none of its own transitions, so this is the pace and
    /// the curve the shell lands on `--anim`, `--anim-slow` and `--ease`, plus
    /// the switch the system's reduced-motion setting also throws. Absent
    /// leaves every one of them as the stylesheet wrote it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motion: Option<Motion>,

    /// How tabbed and stacked containers take new windows, carried to the
    /// shell, which owns the tree. Absent is the shell's own default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<Group>,

    /// The bar clock's locale and format, carried from the config file to the
    /// shell, which formats the module and the calendar under it from them.
    /// Absent means the shell decides for itself, which is the locale the
    /// engine runs under — the answer `LANG` already gives — so a message from
    /// a build that predates this key behaves as a desk with no `clock` block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock: Option<Clock>,

    /// Extra bar widgets, carried from the config file to the shell, which
    /// builds an element for each and fills it from the status sample (disk,
    /// volume) or a fetch of its own (weather). Absent or empty is the default
    /// bar, untouched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bar_widgets: Option<Vec<BarWidget>>,

    /// Override of the entire right side of the bar: an explicit, ordered list
    /// of built-in modules (`"net"`, `"clock"`, ...) and widgets. When present
    /// (even empty) it replaces the default modules and `bar_widgets`; absent
    /// means the default bar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bar_items: Option<Vec<BarItem>>,

    /// Whether directional focus may leave the monitor it is on.
    ///
    /// Both halves of the desktop need this and neither owns it. Tiling asks
    /// the compositor, which walks the windows on screen; the scrolling layout
    /// asks the shell, because the column being moved to is usually scrolled
    /// off screen and directional focus works from what is on it. So the
    /// answer travels with the rest of the config rather than living on one
    /// side, and `false` has to stop both or the same keypress crosses in one
    /// layout and not the other.
    ///
    /// Defaults to true, which is what it has always done — off the end of the
    /// strip carries on to the next monitor.
    #[serde(default = "yes")]
    pub focus_crosses_outputs: bool,

    /// How the tiling tree arranges itself: `"manual"`, `"master-stack"`,
    /// `"spiral"`, `"bsp"` or `"grid"`.
    ///
    /// The shell's business entirely — the compositor has no layout and only
    /// carries this across. Absent means `"manual"`, which is the tree of
    /// splits the shell has always built and the only one that does what the
    /// person at the keyboard said rather than what the mode says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tiling_mode: Option<String>,

    /// Validated policy for numbered workspaces. The browser shell owns applying
    /// it because the compositor does not own workspace layout or placement.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspaces: Vec<WorkspaceRule>,

    /// Whether something is being drawn *behind* the shell, so the page must
    /// stop painting a wallpaper of its own.
    ///
    /// The shell is the bottom layer of the desktop by default and its `body`
    /// gradient is what the wallpaper actually is. A terminal under it is
    /// invisible until the page gets out of the way, and only the compositor
    /// knows there is one — hence a flag rather than a theme key someone has
    /// to set twice.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background_terminal: bool,

    /// A picture or a video to draw as the desktop background, as a URL the
    /// page can load — `file://` for the ordinary case of a file on disk.
    ///
    /// The same reasoning as `background_terminal`, one step further: the
    /// shell's `body` *is* the wallpaper, so the only thing that can put an
    /// image there is the page itself. The compositor resolves the path,
    /// checks it exists and encodes it; what arrives here is ready to go
    /// inside a CSS `url()`, or to be played by the page when the URL names a
    /// video. Which of the two is the shell's decision, made from the
    /// extension.
    ///
    /// Absent is the shell's own gradient, which is what a desktop that has
    /// never been given a wallpaper shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wallpaper: Option<String>,

    /// How that wallpaper is fitted to the screen: `"fill"`, `"fit"`,
    /// `"stretch"`, `"center"` or `"tile"`. Absent means `"fill"`.
    ///
    /// Carried separately from the URL rather than folded into it because the
    /// two change independently — a mode is switched while trying a wallpaper
    /// out, and swapping the file keeps the mode. A video cannot repeat, so
    /// `"tile"` fills the screen when the shell is playing one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wallpaper_mode: Option<String>,

    /// The name of a `wallpaper_extensions` script to draw the wallpaper with,
    /// instead of a picture/film/colour. Absent means the ordinary wallpaper
    /// path. When set, the shell hands the desktop background to that script
    /// (for example an animated CSS gradient) and clears the picture wallpaper
    /// so the two are never both in force. A name nothing registered draws the
    /// shell's own gradient, the same fallback a missing layout script strikes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wallpaper_extension: Option<String>,

    /// Options handed to the selected wallpaper extension untouched, the same
    /// passthrough a custom widget's `options` is. The compositor never reads
    /// it; the script does. Absent is an empty object to the script.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wallpaper_options: Option<serde_json::Value>,

    /// Per-output wallpaper-extension overrides, one entry per output that
    /// names its own. An output absent from this list follows the page-level
    /// `wallpaper_extension`; an entry with an empty `extension` is no
    /// extension (the ordinary picture wallpaper shows on that output).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_wallpapers: Vec<OutputWallpaper>,

    /// The OLED drive-budget guard mode for wallpaper extensions: `off`,
    /// `warn` (the default) or `refuse`. The shell samples an applied extension
    /// and measures the panel-drive budgets; the compositor only carries the
    /// mode. Absent is `warn`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wallpaper_oled_guard: Option<String>,

    /// Whether the on-screen keyboard may raise itself, and whether
    /// `Mod4+Shift+k` still works if not: `"auto"`, `"manual"` or `"off"`.
    ///
    /// The compositor's own half of this — whether `osk.wanted` is ever sent
    /// true — is already handled before this arrives, in
    /// `ViewportState::sync_osk_wanted`. What only the shell can do is the
    /// other half: refuse the chord under `"off"`, and drop a keyboard that
    /// was pinned open by hand the moment a reload turns the setting off out
    /// from under it — see `osk.js`'s `applyOskMode`. Always present rather
    /// than optional, unlike most of this struct, because there is no config
    /// file this could be absent from the way `bar` or `theme` can: the
    /// compositor always has some answer, `"auto"` included, and sending
    /// nothing would leave an older shell's own default fighting the
    /// compositor's rather than agreeing with it.
    #[serde(default = "osk_auto")]
    pub osk: String,

    /// Whether applications are being told to draw themselves dark.
    ///
    /// The compositor answers `org.freedesktop.appearance` itself, so it has
    /// always known this and never said — which left the settings panel with
    /// a switch it could set and could not read, and a switch drawn from a
    /// guess is one that shows the wrong state until somebody presses it
    /// twice. The shell paints nothing from it: the colour scheme is the
    /// toolkits', not the page's.
    ///
    /// Always present rather than optional, for the reason `osk` is: there is
    /// no config file this can be absent from, since the compositor always
    /// has an answer, and sending nothing would leave a shell's own default
    /// arguing with it. Defaulted to true, which is what a session that has
    /// never been told starts on.
    #[serde(default = "yes")]
    pub dark_mode: bool,

    /// Game mode: the shell strips animations, hides the bar and pauses the
    /// wallpaper drift. Defaulted to false — a session that has never been told
    /// is not gaming.
    #[serde(default)]
    pub game_mode: bool,

    /// The built-in lock screen draws as a translucent scrim over the wallpaper
    /// (the shell hides the desktop furniture while locked so nothing sensitive
    /// shows through). Defaulted to false — the opaque, fail-closed cover.
    #[serde(default)]
    pub lock_transparent: bool,

    /// `"client"` means applications draw their own window frames; anything
    /// else, including absence, means the compositor draws them. Carried so
    /// the panel can show and `config.save` can write the policy the
    /// compositor is actually applying. Absent matches the compositor's own
    /// default, which is server decorations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decorations: Option<String>,

    /// Compositor-owned policy for wlr-layer-shell surfaces, as `layer_rules`
    /// in the config file and handed over as parsed JSON the same way `theme`
    /// is. Omitted entirely when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer_rules: Option<serde_json::Value>,

    /// Whether the compositor claims the system tray. Carried so the panel
    /// shows the switch where it really is; the tray itself is reported over
    /// `tray.update`. Absent is the compositor's answer, which is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tray: Option<bool>,

    /// How many clipboard entries the compositor keeps. Absent is 25, as
    /// `clipboard_history` in the config file says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clipboard_history: Option<usize>,

    /// Which icon theme tray and launcher icons resolve against. Absent is
    /// `hicolor`, which is what the compositor searches when nothing is named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_theme: Option<String>,

    /// When the session locks and when the outputs go dark, as the `idle`
    /// block in the config file. Carried so the panel can show what it is and
    /// `config.save` can write it back; the timers themselves are the
    /// compositor's. Absent means the compositor keeps whatever it had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle: Option<Idle>,

    /// What closing the laptop lid does: `"ignore"`, `"lock"`, `"blank"` or
    /// `"suspend"`, as `lid` in the config file. Absent means the compositor
    /// keeps whatever it had — a desktop has no lid, so the setting never
    /// fires there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lid: Option<String>,

    /// The seat's keymap, as the `keyboard` block in the config file. Carried
    /// so the panel can show what it is and `config.save` can write it back;
    /// the keymap itself is the compositor's to compile. Absent means the
    /// compositor keeps whatever it had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard: Option<Keyboard>,

    /// Per-device libinput settings, keyed the way the `input` block keys
    /// them (`vendor:product:name`, `*` for all devices). Carried so the panel
    /// can show what it is and `config.save` can write it back. Absent means
    /// the compositor keeps whatever it had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<std::collections::BTreeMap<String, Input>>,

    /// What a notification that names no sound of its own sounds like, and how
    /// many the centre keeps, as the `notifications` block in the config file.
    /// Carried so the panel can show what it is and `config.save` can write it
    /// back. Absent means the compositor keeps whatever it had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notifications: Option<Notifications>,

    /// The screen magnifier's step and ceiling, as the `magnify` block in the
    /// config file. Carried so the panel can show what it is and `config.save`
    /// can write it back. Absent means the compositor keeps whatever it had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub magnify: Option<Magnify>,

    /// The user shell-extension policy, as the `extensions` block in the
    /// config file. Carried so the panel can show what it is and `config.save`
    /// can write it back. Absent means the compositor keeps whatever it had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<Extensions>,
}

/// Global multipliers applied to the shell-owned per-window opacity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Opacity {
    pub active: f64,
    pub inactive: f64,
    pub fullscreen: f64,
}

impl Default for Opacity {
    fn default() -> Self {
        Self {
            active: 1.0,
            inactive: 1.0,
            fullscreen: 1.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutExtension {
    pub name: String,
    pub url: String,
}

/// A user widget script accepted by the compositor, with its local path
/// resolved to a URL the shell can load directly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WidgetExtension {
    pub name: String,
    pub url: String,
}

/// A user wallpaper script accepted by the compositor, with its local path
/// resolved to a URL the shell can load directly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WallpaperExtension {
    pub name: String,
    pub url: String,
}

/// One output's wallpaper-extension override. `extension` absent follows the
/// page-level selection; an empty string is no extension on this output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputWallpaper {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<serde_json::Value>,
}

/// A user notification script accepted by the compositor, with its local path
/// resolved to a URL the shell can load directly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationExtension {
    pub name: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRule {
    pub workspace: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tiling_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gaps: Option<Gaps>,
    /// Keep the workspace even when it is empty. Absent is off, which is what
    /// stops a session accumulating numbers nobody uses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persistent: Option<bool>,
    /// The name a freshly created workspace takes, unless something else has
    /// already named it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_name: Option<String>,
    /// A command to run when the workspace is created and empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_created_empty: Option<String>,
    /// Draw no border around this workspace's windows (Hyprland `no_border`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_border: Option<bool>,
    /// Draw this workspace's windows with square corners (Hyprland
    /// `no_rounding`). The shell squares the frame and reports `square` so the
    /// compositor does not crop the client either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_rounding: Option<bool>,
    /// Draw no decorations around this workspace's windows at all (Hyprland
    /// `decorate`). The umbrella over the border, the shadow and the groupbar:
    /// absent or true leaves each of those to its own setting, false turns
    /// them all off. Rounding is its own rule, as it is in Hyprland.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decorate: Option<bool>,
    /// Where floating windows on this workspace may be placed, as the space
    /// between them and the edges of the reserved area (Hyprland's
    /// `float_gaps`). Absent means no inset, which is what the tiling area
    /// already provides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub float_gaps: Option<CssGaps>,
    /// The named animation this workspace's switch runs (Hyprland's
    /// per-workspace `animation` rule): one of the `motion.workspaces` styles.
    /// Absent keeps that leaf's own style.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub animation: Option<String>,
    /// The layout's own options for this workspace (Hyprland's `layout_opts`).
    /// A string map the layout reads; the built-in layouts accept none yet,
    /// and a `layout_extensions` script is what this hook exists for. Absent
    /// means the layout's defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout_opts: Option<std::collections::HashMap<String, String>>,
}

fn yes() -> bool {
    true
}

fn osk_auto() -> String {
    "auto".to_owned()
}

/// Window gap settings, as `gaps` in the config file, carried to the shell.
///
/// `inner` is the space between adjacent windows, `outer` the extra space
/// around the edge of the output (added on top of `inner`), and `smart` drops
/// the inner gap for a lone window. Every field is optional so an absent one
/// leaves the shell's default standing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Gaps {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inner: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outer: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smart: Option<bool>,
}

/// Gaps on each side, as Hyprland's `css_gaps` spells them.
///
/// One number for every side, two for vertical and horizontal, three for top,
/// horizontal and bottom, or four for top, right, bottom and left — the CSS
/// shorthand's own order. Always carried to the shell as the four sides,
/// because what the shell does with them is arithmetic rather than CSS.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct CssGaps {
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub left: i32,
}

impl<'de> Deserialize<'de> for CssGaps {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Sides {
            All(i32),
            Each(Vec<i32>),
            Box {
                top: i32,
                right: i32,
                bottom: i32,
                left: i32,
            },
        }

        match Sides::deserialize(deserializer)? {
            Sides::All(value) => Ok(CssGaps {
                top: value,
                right: value,
                bottom: value,
                left: value,
            }),
            Sides::Box {
                top,
                right,
                bottom,
                left,
            } => Ok(CssGaps {
                top,
                right,
                bottom,
                left,
            }),
            Sides::Each(values) => match values.as_slice() {
                [all] => Ok(CssGaps {
                    top: *all,
                    right: *all,
                    bottom: *all,
                    left: *all,
                }),
                [vertical, horizontal] => Ok(CssGaps {
                    top: *vertical,
                    right: *horizontal,
                    bottom: *vertical,
                    left: *horizontal,
                }),
                [top, horizontal, bottom] => Ok(CssGaps {
                    top: *top,
                    right: *horizontal,
                    bottom: *bottom,
                    left: *horizontal,
                }),
                [top, right, bottom, left] => Ok(CssGaps {
                    top: *top,
                    right: *right,
                    bottom: *bottom,
                    left: *left,
                }),
                _ => Err(D::Error::custom(
                    "gaps take one, two, three or four numbers",
                )),
            },
        }
    }
}

/// Window border settings, as `border` in the config file, carried to the
/// shell.
///
/// `radius` is the corner of the frame the shell draws around a window and
/// `width` is how thick that frame is, both in logical pixels. Optional so an
/// absent field leaves the shell's default standing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Border {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub radius: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<i32>,
    /// Square the corners of a window that is alone on its workspace and
    /// fills it. Absent means "whatever `gaps.smart` says", which is the pair
    /// moving together: the same lone window is the one the gaps collapse
    /// around, and rounding it after it has been pushed against the screen
    /// edge is what leaves wallpaper showing in the corners of the monitor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smart: Option<bool>,
    /// Drift the focused border through dim, low-saturation hues (an OLED
    /// measure). Absent is off. The shell renders it; the compositor only
    /// carries the flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub animated: Option<bool>,
}

/// When the pointer image leaves the screen, as `cursor` in the config file,
/// carried so the panel can show and `config.save` can write the switch the
/// compositor actually has.
///
/// The whole `cursor` block, carried so the panel can show what it is and
/// `config.save` can write it back. `hide_after_ms` is the idle deadline:
/// zero or absent is off, which is the answer a remote-verification tool
/// wants when it needs the cursor drawn in every capture. The two
/// `hide_on_*` booleans are Hyprland's immediate triggers — while typing,
/// and while touched. `theme` and `size` name the cursor images the
/// compositor draws, and `follow_mouse` is whether keyboard focus follows
/// the pointer with `follow_mouse_threshold` the travel before it changes
/// and `follow_mouse_shrink` the inset the hover test keeps off each side
/// of a window's box. Every field optional so an absent one leaves what
/// the compositor had standing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Cursor {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hide_after_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hide_on_key_press: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hide_on_touch: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_mouse: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_mouse_threshold: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_mouse_shrink: Option<f64>,
    /// Whether the compositor keeps its hands off the pointer, Hyprland's
    /// `cursor:no_warps`. Absent is off. The one warp it gates today is the
    /// workspace-switch one below; a client moving its own pointer through
    /// `wp-pointer-warp-v1` is a protocol right, not a warp, and is untouched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_warps: Option<bool>,
    /// Whether switching workspaces moves the pointer to the window the shell
    /// focuses there, Hyprland's `cursor:warp_on_change_workspace`. Absent is
    /// 0. `1` warps unless `no_warps` is set; `2` forces the warp even then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warp_on_change_workspace: Option<u8>,
}

/// When the session locks and when the outputs go dark, as `idle` in the
/// config file, carried so the panel can show what it is and `config.save`
/// can write it back.
///
/// Every field optional so an absent one leaves what the compositor had
/// standing. The deadlines are seconds; zero or absent is off. `lock_delay`
/// is how long the outputs stand black after a lock is asked for before it
/// locks. `lock_command` is the locker to run, or absent for the lock screen
/// the shell draws — the empty string is that same "no command" spelled out.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Idle {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_after: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blank_after: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_delay: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dim_after: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dim_floor: Option<f64>,
}

/// The seat's keymap, as `keyboard` in the config file, carried so the panel
/// can show what it is and `config.save` can write it back.
///
/// Every field optional so an absent one leaves what the compositor had
/// standing. `layout`, `variant`, `options`, `rules` and `model` are xkb's;
/// an empty string is the default xkb picks, which is also how a sender
/// takes one back. `repeat_rate` is presses a second and `repeat_delay` the
/// milliseconds before the first repeat; neither may be zero or below.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Keyboard {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat_rate: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat_delay: Option<i32>,
}

/// Settings libinput applies to one device, as one entry of the `input` block
/// in the config file.
///
/// Every field optional so an absent one leaves what the compositor had
/// standing: the `*` entry applies first and an exact entry overrides only
/// the fields it names. `accel_speed` is libinput's normalized range, -1 to
/// 1; `accel_profile` is `adaptive` or `flat`; `click_method` is
/// `button_areas` or `clickfinger`; `scroll_method` is `none`, `two_finger`,
/// `edge` or `on_button_down`; `scroll_factor` multiplies scroll distance
/// and may be negative to reverse it, but not zero.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Input {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tap: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tap_drag: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub natural_scroll: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_handed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub middle_emulation: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_while_typing: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accel_speed: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accel_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub click_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll_factor: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emulate_discrete_scroll: Option<bool>,
    /// An evdev button code, not an X11 one — the middle button is 274 here
    /// and 2 on the X11 side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll_button: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll_button_lock: Option<bool>,
    /// The same device setting `tap_drag` programs, so the two share one
    /// state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drag_3fg: Option<bool>,
}

/// What a notification that names no sound of its own sounds like, and how
/// many the centre keeps, as `notifications` in the config file, carried so
/// the panel can show what it is and `config.save` can write it back.
///
/// Every field optional so an absent one leaves what the compositor had
/// standing. `sound_file` is a path played as given; `sound_name` is a name
/// from the sound naming specification, resolved against the installed sound
/// theme and ignored when `sound_file` is set; either blank is silence.
/// `history` is how many notifications the centre keeps after their popups
/// have gone — zero keeps nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Notifications {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<usize>,
    /// Whether notification popups are kept off the screen by hand, as
    /// `notifications.dnd`. The shell draws the popups and owns the choice;
    /// the compositor carries it here so it survives a restart and so the
    /// settings panel and `config.save` can see it. Fullscreen windows and
    /// screencasts suppress popups of their own accord and never change this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dnd: Option<bool>,
}

/// The screen magnifier's step and ceiling, as `magnify` in the config file,
/// carried so the panel can show what it is and `config.save` can write it
/// back.
///
/// Both fields are always present, like `Opacity`'s: the compositor always
/// has an answer once it has been configured, and the effective values are
/// what the magnifier actually uses — a `step` below the smallest worth
/// having is already clamped to it, and a `max` is already inside the zoom
/// ceiling. `step` is what one press of zoom-in adds; `max` is the largest
/// zoom the chords will reach.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Magnify {
    pub step: f64,
    pub max: f64,
}

impl Default for Magnify {
    fn default() -> Self {
        Self {
            step: 0.5,
            max: 8.0,
        }
    }
}

/// The user shell-extension policy, as `extensions` in the config file,
/// carried so the panel can show what it is and `config.save` can write it
/// back.
///
/// Every field optional so an absent one leaves what the compositor had
/// standing — the same rule `configApply`'s extensions block states.
/// `enabled` is the master switch (absent is on); `hot_reload` is whether
/// edits under the scanned directories push `extensions.changed` (absent is
/// on); `enable`/`disable` are extension IDs the policy forces on or off,
/// `disable` winning, as the file spells them. `dirs` is deliberately not
/// carried: it names where extensions are found, not whether they run, and
/// `config.extensions` cannot change it — persisting a resolved absolute
/// scan path beside the file would freeze one machine's layout into the
/// overlay. The file's own `dirs` stands.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Extensions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hot_reload: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable: Option<Vec<String>>,
}

/// How the shell animates, as `motion` in the config file, carried to the
/// shell.
///
/// The shell owns every transition — the compositor draws none of its own — so
/// what travels is the pace and the curve, not a per-category tree. Absent
/// fields leave the shell's stylesheet values standing, and `enabled: false` is
/// the system's reduced-motion setting in another form.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Motion {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slow: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ease: Option<String>,
    /// The root curve as `x1, y1, x2, y2`, when the config wrote it that way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bezier: Option<[f64; 4]>,
    /// The motion tree's leaves, each already validated. A leaf only carries
    /// what it names; the shell inherits the rest, first from `windows` and
    /// then from this block's own pace and curve — see `applyMotion`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub windows: Option<MotionCategory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub windows_in: Option<MotionCategory>,
    /// Windows leaving (Hyprland's `windowsOut` leaf): the compositor fades
    /// out the last frame it drew of a closing window, the surface being gone
    /// before the shell hears of the close.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub windows_out: Option<MotionCategory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub windows_move: Option<MotionCategory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspaces: Option<MotionCategory>,
    /// The shell's own layers (Hyprland's `layers` leaf): the bar, a
    /// notification, a panel opening.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layers: Option<MotionCategory>,
    /// A window's frame changing colour (Hyprland's `border` leaf).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border: Option<MotionCategory>,
    /// Inactive-window dimming easing rather than snapping (Hyprland's
    /// `fadeDim` leaf).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fade_dim: Option<MotionCategory>,
    /// A popup fading in (Hyprland's `fadePopups` leaf).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fade_popups: Option<MotionCategory>,
}

/// One leaf of the motion tree, as the shell receives it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MotionCategory {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ease: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bezier: Option<[f64; 4]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spring: Option<MotionSpring>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

/// A spring with every number resolved, so the shell integrates one formula
/// and the compositor's defaults are the only ones there are.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MotionSpring {
    pub mass: f64,
    pub stiffness: f64,
    pub damping: f64,
}

/// How tabbed and stacked containers take new windows, as `group` in the
/// config file, carried to the shell.
///
/// The shell owns the tree, so this is carried rather than acted on. `None`
/// means the key was absent and the shell's own default stands.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Group {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_group: Option<bool>,
    /// Whether dragging a window onto an unlocked group joins it
    /// (Hyprland's `group:drag_into_group`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drag_into_group: Option<bool>,
    /// Whether dragging a group onto another group merges them
    /// (Hyprland's `group:merge_groups_on_drag`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_groups_on_drag: Option<bool>,
    /// Whether a window moved to another workspace joins that workspace's
    /// solitary unlocked group (Hyprland's `group:group_on_movetoworkspace`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_on_movetoworkspace: Option<bool>,
}

/// The bar clock's locale and format, as `clock` in the config file, carried
/// to the shell.
///
/// `locale` is a BCP 47 language tag the shell hands to `Intl`; `hour12`
/// chooses a twelve- or twenty-four-hour clock, and absent leaves that to the
/// locale; `format` is a strftime-style template for the whole module. Every
/// field optional, because the useful case is naming one of them — a desk that
/// only wants its own month names sends a locale and nothing else.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Clock {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hour12: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
}

/// One extra bar widget, as `bar_widgets` in the config file, carried to the
/// shell.
///
/// Tagged on `type` so it names its kind and then the options that kind takes,
/// matching `crate::config::BarWidgetConfig` from which it is copied.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum BarWidget {
    /// Free space on a particular mount; the compositor samples it with the
    /// status.
    #[serde(rename = "disk")]
    Disk {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    /// Current conditions for a location; the shell fetches them itself.
    #[serde(rename = "weather")]
    Weather {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        location: Option<String>,
    },
    /// The default audio sink's volume, sampled by the compositor.
    #[serde(rename = "volume")]
    Volume,
    /// The default audio source's (microphone) volume and mute state, sampled
    /// by the compositor. Mirrors `volume` but reads `@DEFAULT_AUDIO_SOURCE@`.
    #[serde(rename = "mic")]
    Mic,
    /// What is playing, over MPRIS, sampled by the compositor and sent as
    /// `mpris.update` rather than with the status tick.
    #[serde(rename = "mpris")]
    Mpris,
    /// Charge, charging state and the power-profile picker.
    ///
    /// Sampled by the compositor from UPower, and only when this widget is
    /// on the bar — a desktop with no battery widget does not follow the
    /// DisplayDevice. Lid policy can still talk to UPower without one.
    #[serde(rename = "battery")]
    Battery,
    /// Claude/OpenAI subscription windows or an OpenRouter credit balance.
    /// Credentials stay in the compositor; the shell only needs the provider
    /// to match this element with an `ai.usage` entry.
    #[serde(rename = "ai")]
    Ai { provider: String },
    /// A widget a user script draws, registered under this name; the
    /// compositor carries it through without knowing what it is. `options`
    /// reaches the script untouched.
    #[serde(rename = "custom")]
    Custom {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        options: Option<serde_json::Value>,
    },
}

/// One entry in a `bar_items` override, as `bar_items` in the config file,
/// carried to the shell.
///
/// Untagged: a bare string names a built-in module the bar already draws, and
/// an object names a widget. The shell draws the whole right side from the
/// list, in order. Mirrors `crate::config::BarItemConfig`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BarItem {
    /// A built-in module: `mode`, `clock`, `cpu`, `memory`, `load`, `disk` or
    /// `net`.
    Module(String),
    /// An extra widget, taking the same options as a `bar_widgets` entry.
    Widget(BarWidget),
}

/// One entry of the keymap, as the shell shows it.
///
/// Both fields are spelled the way a config file spells them, so a listing can
/// be read straight back into `binds` — someone looking at a chord they want to
/// change should not have to translate it first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bind {
    /// `"Mod4+Shift+q"`.
    pub chord: String,
    /// `"close"`, `"exec foot"`, `"shell canvas.pan left"`.
    pub action: String,
    /// The binding mode this belongs to, empty for the ordinary keymap.
    /// `"resize"` for the chords that only fire inside resize mode.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mode: String,
    /// What the binding is for, when the config file said. Hyprland's `bindd`,
    /// and shown in place of the action wherever bindings are listed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}
