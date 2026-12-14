// SPDX-License-Identifier: MIT
//
// Snapshot, status, and output payload types carried on outbound `Event`s.

use serde::{Deserialize, Serialize};

use crate::geometry::Transform;

/// A private payload as `Event`'s `Debug` prints it: serialised, with every key
/// in [`super::PRIVATE_PAYLOADS`] replaced by `<secret>`.
///
/// The structs below can be logged on their own — a notification while it is
/// taken off the bus, an AI usage row — and `Event`'s `Debug` cannot reach one
/// printed directly. Redacting them here against the same key list is what
/// keeps the two from drifting apart. `None` is the one way this can fail
/// (`ai.usage`'s floats are the wire's own numbers, but a NaN cannot be
/// serialised), and nothing is printed for it either way.
fn redacted<Value: Serialize>(value: &Value) -> Option<serde_json::Value> {
    let mut value = serde_json::to_value(value).ok()?;
    crate::request::redact_secrets(&mut value, super::PRIVATE_PAYLOADS);
    Some(value)
}

/// Normalized result from one AI provider's usage endpoint.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct AiUsage {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_reset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_reset: Option<String>,
}

/// Written by hand rather than derived: `is_private` keeps this row off the
/// broadcast channel, and the numbers and reset times are no more for the log
/// than they are for another process of this user. The provider stays — it
/// names the row — and everything the provider measured is redacted.
impl std::fmt::Debug for AiUsage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match redacted(self) {
            Some(value) => write!(f, "{value}"),
            None => f.write_str("<ai-usage>"),
        }
    }
}

/// One mount's usage, as `mounts` in a `status.update` sample.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MountUsage {
    pub path: String,
    pub free: f64,
    pub total: f64,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notification {
    pub id: u32,
    pub app_name: String,
    pub icon: String,
    pub summary: String,
    pub body: String,
    pub urgency: u8,

    /// Negative means "the server decides", zero means "never expire". Passed
    /// through as sent, because deciding is the shell's job.
    pub timeout: i32,

    pub actions: Vec<NotificationAction>,

    /// When it arrived, in seconds since the epoch.
    ///
    /// A popup does not need this — it is on screen now — but the centre
    /// does: a list of messages with no times on them is a list nobody can
    /// place. Stamped by the compositor when the notification is taken off
    /// the bus rather than by the shell when it draws it, because a shell
    /// that restarts redraws a history it did not witness arriving.
    ///
    /// Defaulted so that a shell or a test that builds a notification without
    /// one still deserialises; zero means "not stamped", which the shell
    /// draws as no time rather than as 1970.
    #[serde(default)]
    pub at: u64,
}

/// Written by hand for the same reason `ClipboardEntry`'s is: `summary` and
/// `body` are the whole of what the notification says, and a log that printed
/// them verbatim is a log of other people's messages. `Event`'s `Debug`
/// redacts them inside `notification.add` and `notification.history`, but it
/// cannot reach a notification logged directly, which is what the compositor's
/// own notification handling would do. `id`, `app_name` and the rest stay —
/// they say which application spoke, not what it said.
impl std::fmt::Debug for Notification {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match redacted(self) {
            Some(value) => write!(f, "{value}"),
            None => f.write_str("<notification>"),
        }
    }
}

/// One entry in the system tray.
///
/// Flattened from `org.kde.StatusNotifierItem`, which has thirteen properties
/// and four ways to say what an icon is. What a shell needs is a picture, a
/// label and something to send back, so that is what this carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrayItem {
    /// The bus name and object path, joined — what `tray.activate` names to
    /// say which item was clicked. Opaque to the shell: it is a key, not an
    /// address it can do anything with.
    pub id: String,

    /// What to draw under the icon, or in place of one. `Title` where the item
    /// set it, its `Id` otherwise, because an application that sets neither
    /// still has to be distinguishable from the one beside it.
    pub title: String,

    /// `"active"`, `"passive"` or `"needs-attention"`, lowercased from the
    /// item's `Status`. Passive means the application would rather not be
    /// shown; the shell decides whether that means hidden or dimmed, which is
    /// a styling question and so belongs in the stylesheet.
    pub status: String,

    /// The icon as a `data:` URL, or empty where the item offered none that
    /// could be resolved.
    ///
    /// A URL rather than a name or a path because the shell is a web page that
    /// may have been loaded over `http://`, where a `file://` image is refused
    /// — and because an icon name means nothing to a browser. The compositor
    /// resolves the name against the icon theme, or encodes the pixmap the
    /// item handed over, and what reaches here is something an `<img>` can
    /// show.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub icon: String,

    /// The tooltip's title and body, joined with a newline, or empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tooltip: String,

    /// Whether the item says its primary click should open its menu rather
    /// than activate it — `ItemIsMenu`. Passed on so the shell can style it,
    /// and acted on by the compositor, which turns that click into the menu.
    #[serde(default)]
    pub is_menu: bool,

    /// Whether the item publishes a menu this compositor can draw — a
    /// `com.canonical.dbusmenu` object it answered a layout for.
    ///
    /// The shell asks for a menu the same way either way; this only says
    /// whether asking will draw one here or hand the request to the
    /// application to draw its own window.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_menu: bool,
}

/// One thing that was copied.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardEntry {
    /// What `clipboard.paste` names. Never reused within a session, so a
    /// picker's answer cannot land on an entry that has moved since it was
    /// drawn.
    pub id: u32,
    /// The start of the text, as it was copied: a bounded preview of one row,
    /// not the whole entry.
    ///
    /// What a picker draws of an entry is one line, and a shell that was handed
    /// the whole of a long one would not draw any more of it. The rest of the
    /// text stays where it can still be pasted from: `clipboard.paste` names
    /// the `id`, and the compositor answers with the entry it kept. Sending it
    /// here instead cost 6.25 MiB of JSON for a default history at the
    /// reader's own cap, on a control socket that drops a client 1 MiB behind
    /// it for five seconds.
    pub text: String,
}

/// Written by hand rather than derived so the text is never what a log line
/// prints. `Event`'s `Debug` redacts the `clipboard.history` payload, but it
/// cannot reach an entry logged on its own — and the entry's text is the whole
/// of what could be leaked. The id is not a secret, and it is also what a
/// `clipboard.paste` names, so it stays.
impl std::fmt::Debug for ClipboardEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipboardEntry")
            .field("id", &self.id)
            .field("text", &"<secret>")
            .finish()
    }
}

/// One application the launcher can start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherApp {
    /// What `launcher.launch` names, with the list's `generation`. An index
    /// into the list it arrived in, not a stable identity: the list is
    /// re-scanned on every query, and an `id` from an older one is refused
    /// rather than guessed at.
    pub id: u32,
    /// What the row draws.
    pub name: String,
    /// The icon, already resolved to a `data:` URL — the themes are walked by
    /// the compositor, for the reason the event's own comment gives — or
    /// absent, in which case the row draws a letter.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub icon: String,
    /// What the entry says it is for: its keywords, or the main category
    /// where it has none. Absent where the entry says nothing, and a row
    /// with nothing to say is a row with one line.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

/// The media player the bar is showing.
///
/// Flattened from MPRIS, which every player on a Linux desktop publishes: a
/// bus name, an object, and metadata behind it. What a bar needs is what is
/// playing, whether it is playing, and which buttons are worth drawing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MprisPlayer {
    /// The player's bus name without the MPRIS prefix — `spotify`, `mpv`,
    /// `firefox.instance_1_15`. What it calls itself, and what the shell shows
    /// where a track has no title.
    pub id: String,

    pub title: String,
    /// Every artist the track names, joined — a track can have several and
    /// players send a list even for the one.
    pub artist: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub album: String,

    /// `"playing"`, `"paused"` or `"stopped"`, lowercased from MPRIS.
    pub status: String,

    /// Cover art the page can draw: a `data:` URL for a local file, the
    /// player's own `https://` URL where it gave one, or empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub art: String,

    /// Which buttons are worth drawing. A player answers all four and they are
    /// not decoration: `can_pause` is false for a live stream that can only be
    /// stopped, and a button that does nothing is worse than no button.
    #[serde(default)]
    pub can_go_next: bool,
    #[serde(default)]
    pub can_go_previous: bool,
    #[serde(default)]
    pub can_pause: bool,
    #[serde(default)]
    pub can_play: bool,
}

/// One battery, as UPower's DisplayDevice reports it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PowerBattery {
    /// 0–100. Absent or unknown is not sent; an empty `batteries` list is
    /// what takes the widget off the bar.
    pub percentage: f64,
    /// `"charging"`, `"discharging"`, `"full"`, `"empty"` or `"unknown"`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_to_empty: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_to_full: Option<i64>,
}

/// Battery, lid and power profile, as `power.update` carries them.
///
/// One snapshot for the same reason the tray is one: the bar redraws in a
/// single pass, and reconciling four message kinds would be work spent to
/// save a few dozen bytes on a message sent when the percentage ticks.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PowerSnapshot {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub batteries: Vec<PowerBattery>,
    #[serde(default)]
    pub on_battery: bool,
    #[serde(default)]
    pub lid_closed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<String>,
}

/// One wireless network the radio can see, as `network.update` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessPoint {
    /// The network's name. Non-UTF-8 SSIDs exist and are not offered: the
    /// protocol is JSON, the picker draws text, and a name that cannot be
    /// written down cannot be shown or typed back.
    pub ssid: String,

    /// Signal strength, 0–100, as NetworkManager reports it.
    pub strength: u8,

    /// `""` for an open network, otherwise `"wep"`, `"wpa"`, `"wpa2"`,
    /// `"wpa3"`, `"owe"` or `"enterprise"`.
    ///
    /// What the picker needs it for is whether to ask for a passphrase and
    /// what to draw beside the row. Enterprise is named separately because a
    /// passphrase is not what it wants — a certificate and an identity are —
    /// and a picker that asked for one would be offering a box that cannot
    /// work. Enhanced Open (`"owe"`) is the same distinction for the other
    /// reason: it is encrypted, and keyed by nothing, so the row carries a
    /// lock and the click carries no question.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub security: String,

    /// Whether NetworkManager already has a saved connection for this network,
    /// which is the difference between joining it and being asked for a
    /// passphrase first.
    #[serde(default)]
    pub known: bool,

    /// Whether this is the one in use.
    #[serde(default)]
    pub active: bool,
}

/// The wireless radio and what it can see, as `network.update` carries it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NetworkSnapshot {
    /// Whether NetworkManager answered at all. False on a machine that runs
    /// systemd-networkd, iwd on its own, or nothing — where the honest thing
    /// for a picker to say is that there is nobody to ask, rather than to
    /// draw an empty list of networks.
    #[serde(default)]
    pub available: bool,

    /// Whether there is a wireless device. False on a desktop with one
    /// Ethernet port, which is a picker with nothing to offer but the wired
    /// state.
    #[serde(default)]
    pub wireless: bool,

    /// Whether the wireless radio is switched on. A rfkill switch and
    /// NetworkManager's own `WirelessEnabled` are the same bit here.
    #[serde(default)]
    pub enabled: bool,

    /// Whether a scan is running, so the picker can say so rather than look
    /// empty for the two seconds one takes.
    #[serde(default)]
    pub scanning: bool,

    /// `"connected"`, `"connecting"`, `"disconnected"` or `"unknown"` — the
    /// whole machine's state, not one device's.
    #[serde(default)]
    pub state: String,

    /// Whether a wired connection is up. Not a list of interfaces: what a
    /// picker does with this is explain why the machine is online while no
    /// network is joined.
    #[serde(default)]
    pub wired: bool,

    /// The network in use, when one is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssid: Option<String>,

    /// Everything the radio can see, strongest first, one row per name. Two
    /// access points with the same SSID are one row: a house with a mesh has
    /// three of them and joining is joining the network, not the radio.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub access_points: Vec<AccessPoint>,

    /// Why the last attempt failed, if it did. Cleared by the next one.
    ///
    /// Carried on the snapshot rather than sent as an `error` event because it
    /// belongs on the picker, next to the network that refused: a wrong
    /// passphrase is not a protocol error and the shell's error handler logs
    /// to a console nobody is looking at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One Bluetooth device, as `bluetooth.update` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BluetoothDevice {
    /// `AA:BB:CC:DD:EE:FF`. What every request names a device by, because it
    /// is the one property that does not change: a name is whatever the
    /// device advertises and two headsets ship with the same one.
    pub address: String,

    /// What to call it. BlueZ's `Alias`, which is the name the device gave
    /// unless somebody renamed it; empty for a device that has not said.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,

    /// BlueZ's `Icon` — `"audio-headset"`, `"input-keyboard"`, `"phone"` and
    /// so on. A freedesktop icon name, which the shell uses to pick a glyph
    /// rather than to load a file: the page has no icon theme.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub icon: String,

    #[serde(default)]
    pub paired: bool,

    /// Whether BlueZ may reconnect this device on its own. The bit that makes
    /// a headset come back when it is switched on, rather than needing the
    /// picker opened again.
    #[serde(default)]
    pub trusted: bool,

    #[serde(default)]
    pub connected: bool,

    /// Signal strength in dBm while a scan is running; absent for a device
    /// that is remembered rather than in front of the machine right now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rssi: Option<i16>,
}

/// The adapter and its devices, as `bluetooth.update` carries it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BluetoothSnapshot {
    /// Whether there is a BlueZ adapter at all. False on a desktop with no
    /// radio and on a session with no bluetoothd, which a picker says rather
    /// than drawing an empty list.
    #[serde(default)]
    pub available: bool,

    #[serde(default)]
    pub powered: bool,

    /// Whether a discovery is running. The picker starts one when it opens and
    /// stops it when it closes — a scan is a radio transmitting, and one left
    /// running is a battery cost nothing on screen accounts for.
    #[serde(default)]
    pub discovering: bool,

    /// The adapter's own name, as the machine advertises itself.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub adapter: String,

    /// Paired devices first, then whatever the scan found, each group by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<BluetoothDevice>,

    /// Why the last request failed, if it did. On the snapshot for the same
    /// reason the network's is: a pairing that was refused belongs beside the
    /// device that refused it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One row of a tray item's menu.
///
/// Flattened from `com.canonical.dbusmenu`, whose properties are an open map
/// of anything an application cares to put in it. What a shell needs to draw a
/// menu is a label, whether the row can be chosen, whether it is ticked, and
/// what is under it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrayMenuItem {
    /// The item's own id, as `tray.menu.click` names it. Assigned by the
    /// application, unique within its menu, and meaningless anywhere else.
    pub id: i32,

    pub label: String,

    /// `"standard"` or `"separator"`. A separator has no label and cannot be
    /// chosen; it is a line.
    pub kind: String,

    /// False for a row that is shown greyed out rather than hidden — an
    /// application says which, and a shell that drew a disabled row as a live
    /// one would send clicks nothing acts on.
    pub enabled: bool,

    /// `""`, `"checkmark"` or `"radio"`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub toggle: String,

    /// Whether that tick or dot is on. Meaningless without `toggle`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checked: bool,

    /// The row's icon as a `data:` URL, resolved the same way an item's own
    /// icon is, or empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub icon: String,

    /// A submenu, already fetched. The whole tree arrives at once rather than
    /// a level at a time: a menu is small, the shell draws it in one pass, and
    /// a second round trip per submenu would be a menu that opens in stages
    /// over a compositor that is trying to hold a frame.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<TrayMenuItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationAction {
    /// What comes back on `notification.action`.
    pub key: String,
    /// What the shell draws on the button.
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputInfo {
    pub name: String,
    /// Empty string, never null, when the display did not say.
    pub make: String,
    pub model: String,
    pub serial: String,

    /// Panel dimensions reported by EDID, in millimetres. Synthetic outputs
    /// and displays with no usable size omit both fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_width_mm: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_height_mm: Option<i32>,

    pub enabled: bool,

    /// Whether this physical head owns a desktop, supplies one to mirrors, or
    /// only scans out another head's desktop.
    #[serde(default)]
    pub role: OutputRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror_source: Option<String>,

    /// Policy requested for this head and what KMS is using for the current
    /// frame. They differ for conditional policies and unsupported displays.
    #[serde(default)]
    pub vrr: VrrMode,
    #[serde(default)]
    pub vrr_effective: bool,

    /// The output the shell last called active: where a new window opens, and
    /// what "the screen" means to anything outside the shell — a screenshot
    /// tool has no other way to ask, because `output.active` only ever went
    /// the other way.
    ///
    /// Worked out when the layout is built, so a `output.query` answers with
    /// the current one. A client that only listens to broadcasts sees the
    /// value from whenever the layout last changed.
    ///
    /// Defaulted: a session from before this field existed still parses, and
    /// says no output is active rather than refusing the whole event.
    #[serde(default)]
    pub active: bool,

    /// Position and size in the output layout.
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,

    /// The area panels have not reserved. The shell places windows inside this
    /// rather than the full box, which is what keeps a bar from overlapping
    /// them.
    pub usable_x: i32,
    pub usable_y: i32,
    pub usable_width: i32,
    pub usable_height: i32,

    /// Whether this output is in HDR now, and whether it could be — so the
    /// shell can offer the switch only where the display will take it.
    pub hdr: bool,
    pub hdr_capable: bool,

    pub scale: f64,
    pub transform: Transform,

    pub modes: Vec<Mode>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OutputRole {
    #[default]
    Desktop,
    MirrorSource,
    MirrorSink,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VrrMode {
    #[default]
    Off,
    Always,
    Fullscreen,
    GameOrVideo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mode {
    pub width: i32,
    pub height: i32,
    /// In mHz, as the kernel reports it.
    pub refresh: i32,
    pub preferred: bool,
    pub current: bool,
}
