// SPDX-License-Identifier: GPL-3.0-or-later
//
// Supported `viewport msg -t <TYPE>` commands, fields, string overrides, and hints.

/// The fields whose values are always a list, so that one `--args right`
/// builds `["right"]` rather than `"right"`.
pub(super) const ARRAY_FIELDS: &[&str] = &[
    "args",
    "rects",
    "workspaces",
    "gestures",
    "enable",
    "disable",
    "extensions",
];

/// The fields the protocol types as a string, which are therefore never read
/// as JSON.
///
/// Without this, `--args 2` is the number 2 and the message is refused, and
/// `--state {}` — a saved session, which is a document inside a string — is an
/// object. Both are things somebody types on the first attempt.
///
/// This table must track what `viewport_ipc`'s request types say: a field
/// typed String there and missing here goes on the wire as whatever JSON the
/// text happens to parse as, and comes back as a refusal. The tray messages'
/// string-typed `id` is deliberately not in it — see [`Type::strings`] for
/// why one name could not be.
pub(super) const STRING_FIELDS: &[&str] = &[
    "args",
    "state",
    "name",
    "command",
    "chord",
    "action",
    "transform",
    // The wallpaper's own two. A picture called `2.png` is a name and not a
    // number, and `--mode fill` is a word — while `--mode.width 2560` on an
    // output is matched on its leaf, `width`, so naming this one here does not
    // reach that.
    "path",
    "mode",
    // `sink` and `source`, which are words.
    "target",
    // The axis a tray item's wheel turned, a word.
    //
    // The tray's `button` is a word too — `primary`, `secondary`, `menu` —
    // but `button` is also the evdev code `input.button` takes, a number, so
    // it cannot be named here: this table is name-only and would turn
    // `--button 272` into the string `"272"`. The tray entry carries its own
    // copy instead, the same way its `id` does.
    "orientation",
    // A network's name, which is whatever somebody called their router: `5`
    // and `true` are both names a person has given a network, and read as
    // JSON they would be a number and a boolean rather than the network.
    "ssid",
    // And the secret for it, which is a string of anything at all and is the
    // one field here where guessing at its type could change what is sent.
    "passphrase",
    // A Bluetooth address, which is hexadecimal separated by colons.
    "address",
    // The launcher's filter, which is whatever is currently typed — and
    // somebody filtering for the application called "3000" is not sending a
    // number.
    "filter",
    // A power profile, whose names are words with hyphens in them.
    "profile",
    // An AI provider name, which is a word and must not be read as anything
    // else a word could parse as.
    "provider",
    // The keyboard block's xkb names — `options` is not among them, because
    // the wallpaper extension's options are a document: it lives in
    // `config.keyboard`'s own `strings`, the per-type table a name collision
    // has to use. The lock command, the per-device input's device key and
    // libinput enums, and the notification sound hints follow — all words,
    // or in the sound file's case a path.
    "layout",
    "variant",
    "model",
    "lock_command",
    "device",
    "accel_profile",
    "click_method",
    "scroll_method",
    "sound_file",
    "sound_name",
];

pub(super) struct Type {
    pub(super) name: &'static str,
    /// Every field this message takes. A parent of nested fields is written
    /// `mode.*`, and matches `--mode.width`.
    pub(super) fields: &'static [&'static str],
    /// Fields of this one message that are strings despite sharing their
    /// leaf name with numbers elsewhere.
    ///
    /// The tray's ids are a bus name and an object path joined, but `id` is
    /// also the name of the window number half the other messages carry — so
    /// the global [`STRING_FIELDS`] cannot hold it. Putting it there turned
    /// every `--id 12` into the string `"12"`, and the compositor refused
    /// the most common message on the socket.
    pub(super) strings: &'static [&'static str],
    pub(super) hint: &'static str,
}

/// Every message the compositor accepts, from `viewport_ipc::Request`.
///
/// Here rather than derived from the enum because it is also the help text and
/// the spelling check: a field the compositor does not read is dropped in
/// silence by serde, so `--visable false` would otherwise send `view.visible`
/// with its default and report success.
pub(super) const TYPES: &[Type] = &[
    Type {
        name: "view.layout",
        fields: &[
            "id", "x", "y", "width", "height", "scale", "clip.*", "frame.*", "floating", "square",
        ],
        strings: &[],
        hint: "--id N [--x N --y N --width N --height N] [--scale F] [--floating]",
    },
    Type {
        name: "view.visible",
        fields: &["id", "visible"],
        strings: &[],
        hint: "--id N [--visible BOOL]",
    },
    Type {
        name: "view.fullscreen",
        fields: &["id", "fullscreen"],
        strings: &[],
        hint: "--id N [--fullscreen BOOL]",
    },
    Type {
        name: "view.maximized",
        fields: &["id", "maximized"],
        strings: &[],
        hint: "--id N [--maximized BOOL]",
    },
    Type {
        name: "view.minimized",
        fields: &["id", "minimized"],
        strings: &[],
        hint: "--id N [--minimized BOOL]",
    },
    Type {
        name: "view.focus",
        fields: &["id"],
        strings: &[],
        hint: "--id N",
    },
    Type {
        name: "view.close",
        fields: &["id"],
        strings: &[],
        hint: "--id N",
    },
    Type {
        name: "view.opacity",
        fields: &["id", "opacity"],
        strings: &[],
        hint: "--id N [--opacity 0..1]",
    },
    Type {
        name: "view.opacity_rule",
        fields: &["id", "opacity"],
        strings: &[],
        hint: "--id N [--opacity 0..1]   (the window-rule multiplier, not the animation)",
    },
    Type {
        name: "view.capture",
        fields: &["id", "capture"],
        strings: &[],
        hint: "--id N --capture BOOL",
    },
    Type {
        name: "view.tearing",
        fields: &["id", "tearing"],
        strings: &[],
        hint: "--id N --tearing BOOL",
    },
    Type {
        name: "view.blur",
        fields: &["id", "blur"],
        strings: &[],
        hint: "--id N --blur BOOL",
    },
    Type {
        name: "view.idle_inhibit",
        fields: &["id", "inhibit"],
        strings: &[],
        hint: "--id N --inhibit BOOL",
    },
    Type {
        name: "view.confine_pointer",
        fields: &["id", "confine"],
        strings: &[],
        hint: "--id N --confine BOOL",
    },
    Type {
        name: "view.anr_resolve",
        fields: &["id", "action"],
        strings: &["action"],
        hint: "--id N --action wait|quit",
    },
    Type {
        name: "view.decorations",
        fields: &["id", "decorate"],
        strings: &[],
        hint: "--id N --decorate BOOL   (null hands the decision back to the global policy)",
    },
    Type {
        name: "view.query",
        fields: &["since"],
        strings: &[],
        hint: "[--since SEQ]  (replies with config and every window; --since gives only what changed)",
    },
    Type {
        name: "background.focus",
        fields: &[],
        strings: &[],
        hint: "(toggles focus of the wallpaper terminal)",
    },
    Type {
        name: "shell.focus",
        fields: &[],
        strings: &[],
        hint: "",
    },
    Type {
        name: "shell.overview",
        fields: &["active"],
        strings: &[],
        hint: "[--active BOOL]",
    },
    Type {
        name: "shell.overlay",
        fields: &["rects"],
        strings: &[],
        hint: "--rects JSON",
    },
    Type {
        name: "screencast.rect",
        fields: &["x", "y", "width", "height"],
        strings: &[],
        hint: "--x N --y N --width N --height N",
    },
    Type {
        name: "session.save",
        fields: &["state"],
        strings: &[],
        hint: "--state TEXT",
    },
    Type {
        name: "session.query",
        fields: &[],
        strings: &[],
        hint: "(replies with the saved session)",
    },
    Type {
        name: "session.lock.query",
        fields: &[],
        strings: &[],
        hint: "(replies with the authoritative lock state)",
    },
    Type {
        name: "session.lock",
        fields: &[],
        strings: &[],
        hint: "(locks the screen, however this machine is configured to)",
    },
    Type {
        name: "session.lock.drawn",
        fields: &["generation"],
        strings: &[],
        hint: "--generation N   (the shell saying it has painted the lock screen)",
    },
    Type {
        name: "session.unlock",
        fields: &["generation", "password"],
        // A password of digits is a string and not a number, and a password of
        // `true` is a string too. Left to the general rule, `--password 1234`
        // would go out as the JSON number 1234 and be refused as a bad body —
        // which reads, at a prompt, exactly like the password being wrong.
        strings: &["password"],
        hint: "--generation N --password TEXT   (checked by PAM; nothing else unlocks)",
    },
    Type {
        name: "notification.action",
        fields: &["id", "action"],
        // An action key is whatever string the application published: `true`
        // and `42` are keys an application is entitled to have chosen, and
        // JSON would have turned both into something else.
        strings: &["action"],
        hint: "--id N [--action KEY]",
    },
    Type {
        name: "notification.dismiss",
        fields: &["id"],
        strings: &[],
        hint: "--id N",
    },
    Type {
        name: "notification.expire",
        fields: &["id"],
        strings: &[],
        hint: "--id N",
    },
    Type {
        name: "notification.list",
        fields: &[],
        strings: &[],
        hint: "(the history, as the shell's centre asks for it)",
    },
    Type {
        name: "notification.forget",
        fields: &["id"],
        strings: &[],
        hint: "[--id N] (no id forgets everything)",
    },
    Type {
        // The tray's ids are strings — a bus name and an object path joined —
        // rather than the numbers every other `--id` here takes, and its
        // `--button` names a button rather than the evdev code
        // `input.button`'s carries. Both live here because `id` and `button`
        // name numbers elsewhere.
        name: "tray.activate",
        fields: &["id", "button", "x", "y"],
        strings: &["id", "button"],
        hint: "--id KEY [--button primary|secondary|menu] [--x N --y N]",
    },
    Type {
        name: "clipboard.query",
        fields: &[],
        strings: &[],
        hint: "(the history, as the shell's picker asks for it)",
    },
    Type {
        name: "clipboard.paste",
        fields: &["id"],
        strings: &[],
        hint: "--id N",
    },
    Type {
        name: "clipboard.forget",
        fields: &["id"],
        strings: &[],
        hint: "[--id N] (no id forgets everything)",
    },
    Type {
        name: "launcher.query",
        fields: &["filter"],
        strings: &[],
        hint: "[--filter TEXT]   (the applications, as the shell's launcher asks for them)",
    },
    Type {
        name: "launcher.launch",
        fields: &["id", "generation"],
        strings: &[],
        hint: "--id N --generation N   (an id and its generation from the last launcher.list)",
    },
    Type {
        name: "mpris.control",
        fields: &["action"],
        // A verb with hyphens in it: `play-pause` parses as nothing, but the
        // hyphenless `stop` is a verb too and JSON would have left it alone
        // anyway — this one is about `play_pause`, which the D-Bus interface
        // spells with a hyphen, and any future verb that parses as something.
        strings: &["action"],
        hint: "--action play-pause|next|previous|stop",
    },
    Type {
        name: "ai.login",
        fields: &["provider"],
        strings: &[],
        hint: "--provider NAME   (openai; unknown providers are refused)",
    },
    Type {
        name: "power.profile",
        fields: &["profile"],
        strings: &[],
        hint: "--profile power-saver|balanced|performance",
    },
    Type {
        name: "power.action",
        fields: &["action"],
        strings: &["action"],
        hint: "--action suspend|reboot|poweroff   (quit is its own message)",
    },
    Type {
        name: "osk.key",
        fields: &["keysym", "pressed"],
        strings: &[],
        hint: "--keysym N --pressed BOOL   (an X11/XKB keysym, e.g. 65288 for Backspace)",
    },
    Type {
        name: "network.scan",
        fields: &["enabled"],
        strings: &[],
        hint: "[--enabled BOOL]   (absent means yes; false closes the picker)",
    },
    Type {
        name: "network.connect",
        fields: &["ssid", "passphrase"],
        strings: &[],
        hint: "--ssid NAME [--passphrase SECRET]   (no passphrase joins a known network)",
    },
    Type {
        name: "network.disconnect",
        fields: &[],
        strings: &[],
        hint: "(leave the wireless network in use)",
    },
    Type {
        name: "network.radio",
        fields: &["enabled"],
        strings: &[],
        hint: "[--enabled BOOL]   (absent toggles)",
    },
    Type {
        name: "bluetooth.power",
        fields: &["enabled"],
        strings: &[],
        hint: "[--enabled BOOL]   (absent toggles)",
    },
    Type {
        name: "bluetooth.scan",
        fields: &["enabled"],
        strings: &[],
        hint: "[--enabled BOOL]   (absent means yes; false closes the picker)",
    },
    Type {
        name: "bluetooth.device",
        fields: &["address", "action"],
        strings: &[],
        hint: "--address AA:BB:CC:DD:EE:FF --action pair|connect|disconnect|trust|untrust|forget",
    },
    Type {
        name: "tray.menu.click",
        fields: &["id", "item"],
        strings: &["id"],
        hint: "--id KEY --item N",
    },
    Type {
        name: "tray.menu.closed",
        fields: &["id"],
        strings: &["id"],
        hint: "--id KEY",
    },
    Type {
        name: "tray.menu.key",
        fields: &["id", "key", "item"],
        strings: &["id", "key"],
        hint: "--id KEY --key up|down|left|right|enter|escape [--item N]",
    },
    Type {
        name: "tray.scroll",
        fields: &["id", "delta", "orientation"],
        strings: &["id"],
        hint: "--id KEY --delta N [--orientation vertical|horizontal]",
    },
    Type {
        name: "workspace.list",
        fields: &["workspaces"],
        strings: &[],
        hint: "--workspaces JSON",
    },
    Type {
        name: "output.configure",
        fields: &[
            "name",
            "enabled",
            "mode.*",
            "scale",
            "transform",
            "adaptive_sync",
            "vrr",
            "mirror",
            "x",
            "y",
        ],
        // `mirror` names an output, and outputs called `1` and `true` exist:
        // read as JSON those become a number and a boolean, and the compositor
        // answers "no such output" for a name it was actually given. `vrr`
        // is the same shape: a mode word (`game-or-video`) that must stay a
        // string, so `--vrr 1` is refused as an unknown mode rather than
        // arriving as a JSON number the parser rejects without naming it.
        strings: &["mirror", "vrr"],
        hint: "--name NAME [--enabled BOOL] [--mode.width N --mode.height N --mode.refresh N] [--scale F] [--transform T] [--vrr MODE] [--mirror NAME] [--x N --y N]",
    },
    Type {
        name: "output.hdr",
        fields: &["name", "enabled"],
        strings: &[],
        hint: "[--name NAME] [--enabled BOOL]   (absent --enabled toggles)",
    },
    Type {
        name: "output.revert",
        fields: &[],
        strings: &[],
        hint: "(undo an unconfirmed output change now)",
    },
    Type {
        name: "output.confirm",
        fields: &[],
        strings: &[],
        hint: "",
    },
    Type {
        name: "output.active",
        fields: &["name"],
        strings: &[],
        hint: "--name NAME",
    },
    Type {
        name: "gesture.capture",
        fields: &["gestures"],
        strings: &[],
        hint: "--gestures JSON   (e.g. '[{\\\"kind\\\":\\\"swipe\\\",\\\"fingers\\\":3}]')",
    },
    Type {
        name: "output.query",
        fields: &[],
        strings: &[],
        hint: "(replies with the output layout)",
    },
    Type {
        name: "output.test_add",
        fields: &[],
        strings: &[],
        hint: "(headless only)",
    },
    Type {
        name: "output.test_remove",
        fields: &["name"],
        strings: &[],
        hint: "[--name NAME]   (headless only)",
    },
    Type {
        name: "bind.add",
        fields: &["chord", "action"],
        strings: &[],
        hint: "--chord Mod4+a --action focus.parent",
    },
    Type {
        name: "config.gaps",
        fields: &["inner", "outer", "smart"],
        strings: &[],
        hint: "[--inner N --outer N --smart BOOL]   (set window gaps; each is optional)",
    },
    Type {
        name: "config.border",
        fields: &["radius", "width", "smart", "animated"],
        strings: &[],
        hint: "[--radius N --width N --smart BOOL --animated BOOL]   (set the window border; each is optional)",
    },
    Type {
        name: "config.wallpaper",
        fields: &["path", "mode"],
        strings: &[],
        hint: "[--path FILE] [--mode fill|fit|stretch|center|tile]   (--path '' removes it)",
    },
    Type {
        name: "config.wallpaper_options",
        fields: &["options"],
        strings: &[],
        hint: "--options '{}'   (the wallpaper extension's options, as JSON)",
    },
    Type {
        name: "config.dark_mode",
        fields: &["enabled"],
        strings: &[],
        hint: "[--enabled BOOL]   (absent toggles)",
    },
    Type {
        name: "config.game_mode",
        fields: &["enabled"],
        strings: &[],
        hint: "[--enabled BOOL]   (absent toggles; strip animations, hide bar, pause wallpaper)",
    },
    Type {
        name: "config.cursor",
        fields: &[
            "hide_after_ms",
            "hide_on_key_press",
            "hide_on_touch",
            "theme",
            "size",
            "follow_mouse",
            "follow_mouse_threshold",
            "follow_mouse_shrink",
            "no_warps",
            "warp_on_change_workspace",
        ],
        strings: &["theme"],
        hint: "[--hide_after_ms N --theme NAME --size N --follow_mouse BOOL --follow_mouse_shrink N --no_warps BOOL --warp_on_change_workspace 0|1|2]   (bare toggles hide_after_ms 0 <-> 2000)",
    },
    Type {
        name: "config.motion",
        fields: &["enabled", "duration", "slow", "ease"],
        // A curve is a word: `linear`, `back-out`. `--ease true` is a name
        // somebody could have given a custom curve, and JSON would have made
        // it a boolean.
        strings: &["ease"],
        hint: "[--enabled BOOL --duration N --slow N --ease FUNCTION]   (set shell animation pace; each is optional)",
    },
    Type {
        name: "config.group",
        fields: &["auto_group"],
        strings: &[],
        hint: "[--auto_group BOOL]   (whether windows opened in a group join it)",
    },
    Type {
        name: "config.clock",
        fields: &["locale", "hour12", "format"],
        // A locale tag and a format template are words with hyphens and
        // percent signs in them, and a format template of `%s` parses as
        // nothing while `en-GB` parses as nothing either — but a numeric
        // locale or template is a name all the same.
        strings: &["locale", "format"],
        hint: "[--locale TAG --hour12 BOOL --format TEMPLATE]   (set the clock's locale and format; each is optional)",
    },
    Type {
        name: "config.bar",
        fields: &["mode"],
        strings: &[],
        hint: "--mode auto|docked|hidden   (set the top bar's mode)",
    },
    Type {
        name: "config.bar_blur",
        fields: &["enabled"],
        strings: &[],
        hint: "[--enabled BOOL]   (absent toggles; whether the floating bar blurs the windows behind it)",
    },
    Type {
        name: "config.bar_widgets",
        fields: &["widgets"],
        strings: &[],
        hint: "--widgets '[{\"type\":\"disk\"}]'   (replace the bar's extra widgets, as JSON)",
    },
    Type {
        name: "config.bar_items",
        fields: &["items"],
        strings: &[],
        hint: "--items '[\"clock\"]'   (replace the whole right side of the bar, as JSON)",
    },
    Type {
        name: "config.logo",
        fields: &["enabled"],
        strings: &[],
        hint: "[--enabled BOOL]   (absent toggles the welcome logo)",
    },
    Type {
        name: "config.tutorial",
        fields: &["enabled"],
        strings: &[],
        hint: "[--enabled BOOL]   (absent toggles the first-session tutorial)",
    },
    Type {
        name: "config.tiling_mode",
        fields: &["mode"],
        strings: &[],
        hint: "--mode manual|master-stack|spiral|bsp|grid   (set how the tiling tree arranges itself)",
    },
    Type {
        name: "config.layout",
        fields: &["layout"],
        strings: &[],
        hint: "--layout NAME   (set which layout the desktop uses)",
    },
    Type {
        name: "config.layout_extensions",
        fields: &["extensions"],
        strings: &[],
        hint: "--extensions '[{\"name\":\"mine\",\"url\":\"file:///mine.js\"}]'   (replace the user layout scripts, as JSON)",
    },
    Type {
        name: "config.focus_crosses_outputs",
        fields: &["enabled"],
        strings: &[],
        hint: "[--enabled BOOL]   (absent toggles whether directional focus may leave the monitor)",
    },
    Type {
        name: "config.osk",
        fields: &["mode"],
        strings: &[],
        hint: "--mode auto|manual|off   (set the on-screen keyboard's raising policy)",
    },
    Type {
        name: "config.tray",
        fields: &["enabled"],
        strings: &[],
        hint: "[--enabled BOOL]   (absent toggles whether the compositor claims the system tray)",
    },
    Type {
        name: "config.clipboard_history",
        fields: &["limit"],
        strings: &[],
        hint: "--limit N   (how many clipboard entries the compositor keeps)",
    },
    Type {
        name: "config.icon_theme",
        fields: &["theme"],
        strings: &["theme"],
        hint: "--theme NAME   (the icon theme tray and launcher icons resolve against)",
    },
    Type {
        name: "config.theme",
        fields: &["value"],
        strings: &[],
        hint: "--value '{}'   (replace the desktop theme, as JSON)",
    },
    Type {
        name: "config.rules",
        fields: &["value"],
        strings: &[],
        hint: "--value '[]'   (replace the window rules, as JSON)",
    },
    Type {
        name: "config.layer_rules",
        fields: &["rules"],
        strings: &[],
        hint: "--rules '[]'   (replace the layer-shell rules, as JSON)",
    },    Type {
        name: "config.decorations",
        fields: &["mode"],
        strings: &[],
        hint: "--mode client   (client-side frames; anything else keeps them server-side)",
    },
    Type {
        name: "config.workspaces",
        fields: &["rules"],
        strings: &[],
        hint: "--rules '{}'   (replace the numbered-workspace rules, as JSON)",
    },
    Type {
        name: "config.opacity",
        fields: &["active", "inactive", "fullscreen"],
        strings: &[],
        hint: "[--active N --inactive N --fullscreen N]   (set the compositor-side opacity multipliers; each is optional)",
    },
    Type {
        name: "config.idle",
        fields: &[
            "lock_after",
            "blank_after",
            "lock_delay",
            "lock_command",
            "dim_after",
            "dim_floor",
        ],
        strings: &[],
        hint: "[--lock_after SECONDS --blank_after SECONDS --lock_delay SECONDS --lock_command COMMAND --dim_after SECONDS --dim_floor FRACTION]   (set when the session locks, when the outputs go dark and when the panel starts to dim; each is optional)",
    },
    Type {
        name: "config.lid",
        fields: &["action"],
        strings: &[],
        hint: "--action ignore|lock|blank|suspend   (set what closing the laptop lid does)",
    },
    Type {
        name: "config.keyboard",
        fields: &[
            "layout",
            "variant",
            "options",
            "rules",
            "model",
            "repeat_rate",
            "repeat_delay",
        ],
        // xkb's rules are a *name* — `evdev`, `base` — and nothing else this
        // message takes would parse as JSON, so the override restores what
        // `--rules evdev` would have parsed into a boolean and lost. The two
        // rule setters keep `rules` out of the global table for the same
        // reason the other way: theirs is a document, and the tray's `id`
        // needed this same mechanism for the same shape of clash.
        //
        // `options` is here for the same clash from the other side: the
        // wallpaper extension's `config.wallpaper_options --options` carries
        // a JSON document, so `options` cannot sit in the global string
        // table — while xkb's own are comma-separated words a keymap is
        // written against, `ctrl:swapcaps`, which read as JSON would come
        // apart on the colon.
        strings: &["options", "rules"],
        hint: "[--layout NAME --variant NAME --options OPTS --rules NAME --model NAME --repeat_rate N --repeat_delay N]   (set the seat's keymap; each is optional)",
    },
    Type {
        name: "config.input",
        fields: &[
            "device",
            "tap",
            "tap_drag",
            "natural_scroll",
            "left_handed",
            "middle_emulation",
            "disable_while_typing",
            "accel_speed",
            "accel_profile",
            "click_method",
            "scroll_method",
            "scroll_factor",
            "emulate_discrete_scroll",
            "scroll_button",
            "scroll_button_lock",
            "drag_3fg",
        ],
        strings: &[],
        hint: "--device vendor:product:name [--tap BOOL --natural_scroll BOOL --accel_speed N --scroll_factor N]   (set libinput settings for one device)",
    },
    Type {
        name: "config.notifications",
        fields: &["sound_file", "sound_name", "history", "dnd"],
        strings: &[],
        hint: "[--sound_file FILE --sound_name NAME --history N --dnd BOOL]   (set the notification sound, how many the centre keeps, and whether popups are suppressed; each is optional)",
    },
    Type {
        name: "config.magnify",
        fields: &["step", "max"],
        strings: &[],
        hint: "[--step N --max N]   (set the screen magnifier's step and ceiling; each is optional)",
    },
    Type {
        name: "config.save",
        fields: &[],
        strings: &[],
        hint: "(write the runtime settings to settings.json beside the config file)",
    },
    Type {
        name: "extensions.query",
        fields: &[],
        strings: &[],
        hint: "(list active user shell extensions)",
    },
    Type {
        name: "extensions.reload",
        fields: &["id"],
        strings: &["id"],
        hint: "[--id NAME]   (rescan and hot-reload one or all user shell extensions)",
    },
    Type {
        name: "config.extensions",
        fields: &["enabled", "hot_reload", "enable", "disable"],
        strings: &["enable", "disable"],
        hint: "[--enabled BOOL --hot_reload BOOL --enable ID --disable ID]   (adjust user shell extension policy at runtime)",
    },
    Type {
        name: "shell.command",
        fields: &["command", "args"],
        strings: &[],
        hint: "--command VERB [--args ARG]...",
    },
    Type {
        name: "shell.exec",
        fields: &["command"],
        strings: &[],
        hint: "--command LINE   (run a shell command on the host)",
    },
    Type {
        name: "status.refresh",
        fields: &[],
        strings: &[],
        hint: "(re-sample the status bar now, not on the next tick)",
    },
    Type {
        name: "status.volume",
        fields: &["target", "delta", "mute"],
        strings: &[],
        hint: "--target sink|source [--delta 5] [--mute]   (changes it, then re-samples)",
    },
    Type {
        name: "input.pointer",
        fields: &["x", "y"],
        strings: &[],
        hint: "--x F --y F",
    },
    Type {
        name: "input.button",
        fields: &["button", "pressed"],
        strings: &[],
        hint: "--button 272 [--pressed BOOL]",
    },
    Type {
        name: "input.key",
        fields: &["keycode", "pressed"],
        strings: &[],
        hint: "--keycode 34 [--pressed BOOL]",
    },
    Type {
        name: "input.scroll",
        fields: &["dx", "dy"],
        strings: &[],
        hint: "[--dx N --dy N]   (turn the wheel; positive is right, or up; each is optional)",
    },
    Type {
        name: "quit",
        fields: &[],
        strings: &[],
        hint: "(stops the compositor)",
    },
];
