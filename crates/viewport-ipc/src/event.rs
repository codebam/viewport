// SPDX-License-Identifier: MIT
//
// Outbound messages: compositor to shell. Ports the viewport_ipc_notify_*
// family in src/ipc.c.
//
// Key order does not matter here — the shell runs these through JSON.parse —
// but key names, types and the empty-string-for-null convention do. The C build
// never emits JSON null: an absent make/model/serial goes out as "" so the
// shell can concatenate without guarding (`src/ipc.c:704`).

use serde::{Deserialize, Serialize};

mod config;
mod snapshots;

pub use config::*;
pub use snapshots::*;

/// A touchpad gesture the compositor can route as one complete sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GestureKind {
    Swipe,
    Pinch,
}

/// A message from the compositor to the shell.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Event {
    /// A window appeared. Also re-sent for every mapped window in reply to
    /// `view.query`, with `replay` set — that is how a reloading shell rebuilds
    /// its tree without the windows appearing to be new.
    #[serde(rename = "view.added")]
    ViewAdded(ViewAdded),

    #[serde(rename = "view.removed")]
    ViewRemoved { id: u32 },

    /// A window has stopped responding to the compositor's ping, so the shell
    /// can ask whether to wait or force quit (`misc.enable_anr_dialog`).
    #[serde(rename = "view.anr")]
    ViewAnr {
        id: u32,
        #[serde(default)]
        app_id: String,
        #[serde(default)]
        title: String,
    },

    /// A window flagged as not responding has answered its ping again, so the
    /// shell can take its dialog down.
    #[serde(rename = "view.anr_resolved")]
    ViewAnrResolved { id: u32 },

    #[serde(rename = "view.props")]
    ViewProps {
        id: u32,
        title: String,
        app_id: String,
        /// Stable application-provided identity from xdg-toplevel-tag.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tag: Option<String>,
        /// What the window says it looks like in a list, from
        /// `xdg-toplevel-icon`: a name to look up in the icon theme. Absent
        /// when the client has not said, which is most of them — omitted from
        /// the wire entirely rather than sent as null, so a shell written
        /// against the older message sees exactly what it saw before.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        icon: Option<String>,
        /// What the client says it is showing, from `wp_content_type_v1`:
        /// `"game"`, `"video"`, `"photo"` or `"none"`. Hyprland's `content`
        /// matcher, and it changes while a window is open.
        #[serde(default = "content_none")]
        content: String,
    },

    /// The window this one is a dialog of has changed, or arrived late.
    ///
    /// `view.added` carries the parent when it is known by then, and for a
    /// dialog opened by the application itself it is. It is not for a dialog
    /// that comes from somewhere else — a file chooser is the portal's window,
    /// in another process, and the parent reaches the compositor over
    /// xdg-foreign after an export and an import have gone round. By then the
    /// window has mapped and been announced with no parent at all, which is a
    /// dialog the shell cannot place next to anything.
    ///
    /// `parent` is absent when the window has been unparented, which is the
    /// same message with the same meaning: this is who it belongs to now.
    #[serde(rename = "view.parent")]
    ViewParent {
        id: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent: Option<u32>,
    },

    /// The size the client was actually configured with, when it is not the
    /// size the shell asked for.
    ///
    /// A client configured below its minimum is entitled to ignore it and
    /// commit whatever size it likes, so the compositor raises the configure to
    /// that minimum rather than sending a request it knows will be refused.
    /// Silently, until now — which left the shell holding a rectangle for a
    /// window that is a different size, and every sum built on that rectangle
    /// wrong by the difference. Centring a dialog on its parent is one such
    /// sum, and is out by half of it.
    ///
    /// Sent only when the two disagree, and only when the answer changes, so a
    /// shell resending the same rectangle sixty times a second is told once.
    /// A minimum is not fixed for the life of a window: a client may raise it
    /// long after it mapped, which is why this cannot be answered from
    /// `view.added` alone.
    #[serde(rename = "view.configured")]
    ViewConfigured { id: u32, width: i32, height: i32 },

    #[serde(rename = "view.focused")]
    ViewFocused { id: u32 },

    /// The end of a `view.query` snapshot, carrying the snapshot's sequence
    /// number and which window holds focus.
    ///
    /// Namespaced like the CLI's `viewport.msg.barrier`, so a shell that
    /// dispatches on the `view.*` family does not take it for a window event;
    /// a shell that does not know it ignores it.
    #[serde(rename = "viewport.snapshot.complete")]
    SnapshotComplete(SnapshotComplete),

    /// A client outside the shell asked for something to happen to a
    /// workspace, through `ext-workspace-v1`.
    ///
    /// Forwarded rather than acted on: the workspaces are the shell's, so a
    /// request to switch to one is a request *of the shell*, which does it and
    /// says so with the next `workspace.list`. A shell that ignores these is a
    /// desktop where an external bar can list workspaces and not switch them,
    /// which is the honest result of ignoring them.
    ///
    /// `action` is one of `activate`, `deactivate`, `assign`, `remove` or
    /// `create`. `id` names the workspace for all but `create`, which carries
    /// `name` and the `output` to make it on.
    #[serde(rename = "workspace.request")]
    WorkspaceRequest {
        action: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
    },

    /// Boxed, and the only variant that is.
    ///
    /// `Config` is far the largest thing this enum carries — a keymap, the
    /// window rules, a theme, the whole right side of the bar — and it is sent
    /// twice a session, on connect and on reload. An enum is as big as its
    /// widest variant, so inline it would make every `view.geometry` in a
    /// resize gesture carry that much dead space around the event loop. The
    /// pointer costs one allocation on the rarest message here.
    #[serde(rename = "config")]
    Config(Box<Config>),

    /// The runtime settings were written down, and this is where.
    ///
    /// The answer to `config.save`, and the reason that request has one at
    /// all: a settings panel with a Save button has to be able to say whether
    /// the save happened, and the two outcomes are this and an `error`. The
    /// path is in it because the overlay file is a thing a person may want to
    /// go and look at — or delete, which is how the config file is put back in
    /// charge — and a panel that says "saved" without saying where has told
    /// them the less useful half.
    #[serde(rename = "config.saved")]
    ConfigSaved { path: String },

    /// The logo modifier went down or came up, so the shell can show its
    /// overlay while it is held.
    #[serde(rename = "modifiers")]
    Modifiers { logo: bool },

    /// The stored layout, handed back when the shell asks for it. Sent on
    /// request rather than on connect: a shell that has not finished loading
    /// cannot do anything with it.
    #[serde(rename = "session.restore")]
    SessionRestore { state: String },

    /// The compositor's authoritative answer to `session.lock.query`.
    ///
    /// `session.lock`/`session.unlock` tell subscribers when the lock state
    /// changes; a connection made after a lock has already started receives
    /// neither until it toggles. This carries the current state directly,
    /// answering the asker alone rather than broadcasting it.
    #[serde(rename = "session.lock.state")]
    SessionLockState { locked: bool },

    /// Draw the lock screen: the session is locked and nothing else is
    /// drawing one.
    ///
    /// Sent only when the compositor has decided the built-in lock screen is
    /// what locking means here — an `idle.lock_command` in the config file
    /// means somebody else's program draws it and this is never sent at all.
    /// While it is up the compositor draws the shell's buffer and nothing
    /// else: no windows, no layer surfaces, no wallpaper. So the page has to
    /// cover itself completely and opaquely, because whatever it leaves
    /// uncovered is its own desktop showing through.
    ///
    /// `generation` is which lock this is. It comes back on
    /// `session.lock.drawn` and on `session.unlock`, and a message carrying
    /// the wrong one is ignored — a shell that crashed and restarted must
    /// draw again and say so again before anything of its buffer reaches the
    /// screen, and a stale `drawn` from the process that died must not stand
    /// in for that.
    #[serde(rename = "session.lock")]
    SessionLock {
        generation: u64,
        /// Whether a password can be checked at all.
        ///
        /// False on a machine where libpam could not be loaded, which is a
        /// lock screen that will refuse every password there is. The page is
        /// told so it can say so, because the alternative is somebody typing
        /// the right password twenty times at a box that was never going to
        /// accept one. It is still a lock screen: locking with no way out is
        /// the safe direction, and the way out is another VT.
        can_authenticate: bool,
    },

    /// The password was wrong, or PAM would not answer.
    ///
    /// The text is PAM's own where there is one, because "your account has
    /// expired" and "wrong password" are different problems and only the
    /// first one is worth walking away from the machine over.
    #[serde(rename = "session.lock.error")]
    SessionLockError { generation: u64, message: String },

    /// The session is not locked any more; take the lock screen down.
    ///
    /// Sent on a correct password and also on an unlock this shell had no
    /// part in — an external locker taking the session over, or a
    /// `viewport msg` from a script. The page does not decide when it is over.
    #[serde(rename = "session.unlock")]
    SessionUnlock,

    #[serde(rename = "notification.add")]
    NotificationAdd(Notification),

    #[serde(rename = "notification.close")]
    NotificationClose { id: u32 },

    /// Everything the compositor is still keeping, newest first.
    ///
    /// A popup is a moment and this is the record of it. The same shape as
    /// `clipboard.history` and for the same reason: a notification centre is
    /// a list redrawn whole, so reconciling add and remove messages in the
    /// shell would be work spent to save a few hundred bytes on a message
    /// that arrives when something notifies.
    ///
    /// Sent whenever the history changes, and in answer to
    /// `notification.list`.
    #[serde(rename = "notification.history")]
    NotificationHistory { entries: Vec<Notification> },

    /// The system tray, whole, every time any part of it changes.
    ///
    /// Not a stream of add, change and remove messages. A tray is a handful of
    /// items and every one of them is redrawn from a snapshot in a single
    /// pass, so reconciling three message kinds in the shell would be work
    /// spent to save a few hundred bytes on a message that arrives when an
    /// application starts or its icon changes — not on a timer, and not per
    /// frame.
    #[serde(rename = "tray.update")]
    TrayUpdate { items: Vec<TrayItem> },

    /// A tray item's menu, fetched and ready to draw.
    ///
    /// Sent in answer to `tray.activate` with `button` of `menu` — but only
    /// for the items that publish a `com.canonical.dbusmenu` object. An item
    /// that implements `ContextMenu` instead draws its own window and nothing
    /// comes back here, which is why this is an event rather than a reply: the
    /// shell asks the same question for every item and draws a menu only when
    /// there is one to draw.
    #[serde(rename = "tray.menu")]
    TrayMenu {
        /// Which item's menu, as `tray.update` named it.
        id: String,
        /// Where the icon was, from the request — so the menu opens under the
        /// icon that was clicked rather than wherever the shell last saw one.
        x: i32,
        y: i32,
        items: Vec<TrayMenuItem>,
    },

    /// The menu the compositor took down itself, because Enter or Escape
    /// arrived over the control socket rather than from the page.
    ///
    /// The application has already been told through `com.canonical.dbusmenu`,
    /// so this is not a request to close anything: the menu is gone, and the
    /// shell takes it off the screen.
    #[serde(rename = "tray.menu.closed")]
    TrayMenuClosed { id: String },

    /// The clipboard history, whole, whenever it changes — and in answer to
    /// `clipboard.query`, which is what a picker asks when it opens.
    ///
    /// A snapshot for the same reason the tray is one: it is a short list the
    /// shell redraws in a single pass, and reconciling three message kinds
    /// would be work spent to save a few hundred bytes on a message sent when
    /// somebody presses copy. Each entry carries a preview of its text rather
    /// than all of it — see `ClipboardEntry::text`, and `clipboard.paste`,
    /// which names an entry and gets the text the compositor kept.
    #[serde(rename = "clipboard.history")]
    ClipboardHistory { entries: Vec<ClipboardEntry> },

    /// The applications the launcher can start, in answer to
    /// `launcher.query` — the whole filtered list, since that is what the
    /// shell draws and nothing else keeps it.
    ///
    /// The scan is the compositor's: the shell is a web page and a web page
    /// cannot read `XDG_DATA_DIRS` any more than it can read `/proc`. What the
    /// shell receives is the row's name, its icon already resolved to a
    /// `data:` URL, and what the entry says it is for — the command line
    /// itself never crosses the wire, because `launcher.launch` names an `id`
    /// and the compositor starts what it scanned.
    ///
    /// `generation` is the number of queries the compositor has answered,
    /// and `launcher.launch` carries it back: the picker sends a query on
    /// every keystroke and does not wait for the answer before it lets the
    /// user press Enter, so a launch that names a generation the compositor
    /// has moved past is a row from a list that is no longer the one on
    /// screen, and it is refused rather than guessed at.
    #[serde(rename = "launcher.list")]
    LauncherList {
        generation: u64,
        apps: Vec<LauncherApp>,
    },

    /// What is playing, for the bar's media widget.
    ///
    /// Sent when it changes rather than on the status tick: a track lasts
    /// minutes and a pause is instant, so a widget driven by the two-second
    /// sample would be both stale and a redraw of the desktop every two
    /// seconds. `player` is absent when nothing is running, which is what
    /// takes the widget off the bar.
    #[serde(rename = "mpris.update")]
    MprisUpdate {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        player: Option<MprisPlayer>,
    },

    /// Battery, lid and power profile, for the bar and for the session.
    ///
    /// Sent when it changes rather than on the status tick: a percentage
    /// moves slowly and a lid is instant, so a widget driven by the
    /// two-second sample would be both stale and a redraw of the desktop
    /// every two seconds. Empty `batteries` means UPower has nothing to
    /// show, which is what takes the widget off the bar.
    #[serde(rename = "power.update")]
    PowerUpdate(PowerSnapshot),

    /// The focused client just started or stopped wanting text typed into it.
    ///
    /// `zwp_text_input_v3`'s own way of saying so is `enable`/`disable`,
    /// committed — the protocol's words for "an input method would be useful
    /// here," which on this desktop is the on-screen keyboard rather than a
    /// process like fcitx. Sent only on the edge, not on every check: the
    /// compositor has no dedicated callback for the request in the smithay
    /// fork this is built against, so it is noticed the same places every
    /// other per-surface bookkeeping already runs — see `sync_osk_wanted` in
    /// `input.rs` for exactly where and why that is close enough.
    ///
    /// The shell decides what to do with it. Showing the keyboard is the
    /// obvious answer and is what the reference shell does, but `wanted` is a
    /// fact about the focused client, not an instruction — a shell running on
    /// a desk with a real keyboard attached is entitled to ignore it outright.
    #[serde(rename = "osk.wanted")]
    OskWanted {
        /// Whether the client with keyboard focus right now has an enabled
        /// text-input.
        wanted: bool,
    },

    /// What the wireless radio can see and what it is joined to.
    ///
    /// NetworkManager is on the system bus, which the page cannot reach, so
    /// the compositor reads it and the shell draws the list. Sent whenever it
    /// changes: an access point's strength moves as somebody walks around the
    /// house, and NetworkManager says so on a signal rather than on a poll.
    ///
    /// A snapshot rather than adds and removes, for the reason every other
    /// list here is one — the picker redraws in a single pass, and a scan
    /// replaces the whole list anyway. `available` false is the answer on a
    /// machine with no NetworkManager at all, which is a picker that says so
    /// rather than an empty one that looks broken.
    #[serde(rename = "network.update")]
    NetworkUpdate(NetworkSnapshot),

    /// The adapter, and the devices it can see or has already met.
    ///
    /// BlueZ, through `org.freedesktop.DBus.ObjectManager` — which is the only
    /// way to enumerate it: adapters and devices are objects under `/org/bluez`
    /// and there is no list property anywhere. The same snapshot rule as
    /// `network.update`, and for the same reasons.
    #[serde(rename = "bluetooth.update")]
    BluetoothUpdate(BluetoothSnapshot),

    /// System statistics for the bar.
    ///
    /// `cpu` and `memory` are `-1.0` when unavailable rather than absent: the
    /// shell tests `s.cpu >= 0` (`data/shell/bar.js:113`), and an absent field
    /// would read as `undefined >= 0`, which is false but for the wrong
    /// reason. `load` is the one minute average alone, which is the only one
    /// the bar shows.
    #[serde(rename = "status.update")]
    StatusUpdate {
        cpu: f64,
        memory: f64,
        load: f64,
        net_rx: f64,
        net_tx: f64,
        /// Free and total bytes on the root filesystem. `-1.0` for both when
        /// it could not be measured; `0.0` free is a full filesystem and is
        /// drawn, not hidden.
        disk_free: f64,
        disk_total: f64,
        /// Per-mount usage for the bar's disk widgets. Omitted when there are
        /// none, so a shell that never asked stays exactly as it was.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        mounts: Vec<MountUsage>,
        /// The default audio sink's volume in `0.0..=1.0`, or `-1.0` when the
        /// compositor could not say (no `wpctl`, no sink, no volume widget).
        #[serde(default)]
        volume: f64,
        /// Whether the default audio sink is muted. Meaningful only when a
        /// volume widget is present.
        #[serde(default)]
        muted: bool,
        /// The default audio source's (microphone) volume in `0.0..=1.0`, or
        /// `-1.0` when the compositor could not say (no `wpctl`, no source, no
        /// mic widget).
        #[serde(default)]
        mic_volume: f64,
        /// Whether the default audio source is muted. Meaningful only when a
        /// mic widget is present.
        #[serde(default)]
        mic_muted: bool,
        /// Resulting panel brightness in `0.0..=1.0`, or `-1.0` when it could
        /// not be read. Sampled after a built-in brightness binding changes it.
        #[serde(default)]
        brightness: f64,
        /// Which user-requested change this sample answers. Ordinary periodic
        /// samples omit it, so outside changes update widgets without raising
        /// an on-screen display.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        osd: Option<StatusOsd>,
    },

    /// Secret-free result of polling authenticated AI usage APIs. One entry
    /// per configured provider; failed providers are omitted.
    #[serde(rename = "ai.usage")]
    AiUsage { usage: Vec<AiUsage> },

    /// Progress of an interactive provider OAuth login. `pending` carries the
    /// one-time device code; `complete` and `error` finish it.
    #[serde(rename = "ai.auth")]
    AiAuth {
        provider: String,
        state: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },

    #[serde(rename = "output.layout")]
    OutputLayout { outputs: Vec<OutputInfo> },

    /// A keybinding fired. Split on whitespace so the shell does not have to
    /// parse a free-form string (`src/ipc.c:553`).
    #[serde(rename = "shell.command")]
    ShellCommand { command: String, args: Vec<String> },

    /// A live touchpad gesture captured for the shell rather than a client.
    #[serde(rename = "gesture.begin")]
    GestureBegin { kind: GestureKind, fingers: u32 },

    /// Cumulative movement since `gesture.begin`.
    ///
    /// Swipe uses `dx` and `dy`. Pinch additionally uses cumulative `scale`
    /// and `rotation`; absent values keep the swipe message small and clear.
    #[serde(rename = "gesture.update")]
    GestureUpdate {
        kind: GestureKind,
        dx: f64,
        dy: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scale: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rotation: Option<f64>,
    },

    #[serde(rename = "gesture.end")]
    GestureEnd { kind: GestureKind, cancelled: bool },

    /// An application asked to share the screen, and the user has to choose
    /// what.
    ///
    /// Re-sent, whole, every time the highlight moves. The shell draws this
    /// list and nothing else decides it: the compositor knows which windows and
    /// monitors exist and which of them the application will accept, and it
    /// routes the keys, because the shell receives no input of its own.
    #[serde(rename = "screencast.pick")]
    ScreencastPick {
        /// Which request this is, so an answer cannot land on a later one.
        id: u32,
        sources: Vec<CastSource>,
        /// Where the highlight is, as an index into `sources`.
        selected: u32,
        /// What the application is asking to be able to *drive*, when this is
        /// a RemoteDesktop request rather than a screen share: some of
        /// `keyboard`, `mouse` and `touchscreen`, in that order.
        ///
        /// Empty for an ordinary screen share, which is what a shell reads to
        /// tell the two apart. They are different questions — being watched
        /// and being typed into — and a chooser that asked the second one in
        /// the words of the first would be collecting consent for the wrong
        /// thing. Absent from the JSON when empty, so an older shell sees the
        /// message it has always seen.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        devices: Vec<String>,
        /// Explicit security purpose. Empty for ScreenCast and RemoteDesktop;
        /// `input-capture` means local events leave the compositor.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        purpose: String,
    },

    /// The choice was made, or it was abandoned. The shell takes its chooser
    /// down either way.
    #[serde(rename = "screencast.pick.done")]
    ScreencastPickDone { id: u32 },

    /// Whether at least one compositor-owned PipeWire stream is live.
    ///
    /// This is separate from the picker: a restored share may never show one,
    /// and the picker is already gone by the time sharing is active.
    #[serde(rename = "screencast.active")]
    ScreencastActive { active: bool },

    /// An application is asking to be told about a key chord it does not have
    /// focus for — push-to-talk, a recorder's start and stop.
    ///
    /// Its own message rather than a third shape of `screencast.pick` because
    /// it is a third question: not "what may this watch" or "may this drive
    /// the machine", but "may this hear these keys, and keep hearing them".
    /// There is nothing to highlight and nothing to step through — the answer
    /// is yes or no to the whole list — so there is no `selected` here.
    #[serde(rename = "shortcuts.pick")]
    ShortcutsPick {
        /// Which request this is, so an answer cannot land on a later one.
        id: u32,
        /// What the application calls itself, as the portal frontend reported
        /// it. Empty for an application the frontend could not identify, which
        /// a shell should say out loud rather than leave blank.
        app: String,
        shortcuts: Vec<ShortcutRow>,
    },

    /// The answer came, or nobody gave one. The shell takes the dialogue down.
    #[serde(rename = "shortcuts.pick.done")]
    ShortcutsPickDone { id: u32 },

    /// Throw the page away and load it again, ignoring the HTTP cache.
    ///
    /// For the shell process rather than for the page, and the only event that
    /// is. The keybinding behind it used to reach an engine the compositor
    /// owned; with the shell in a process of its own there is no such call to
    /// make, so the request travels the same way everything else does and the
    /// shell process acts on it instead of forwarding it.
    ///
    /// Harmless to a shell that does forward it: `data/shell/*.js` ignores an
    /// event type it does not know.
    #[serde(rename = "shell.reload")]
    ShellReload,

    /// The full list of active user shell extensions discovered on disk.
    ///
    /// Sent in answer to `extensions.query` and replayed alongside `config` on
    /// `view.query` so a freshly loaded shell mounts every enabled extension
    /// without waiting for a file change.
    #[serde(rename = "extensions.list")]
    ExtensionsList { extensions: Vec<ShellExtension> },

    /// User shell extensions were added, edited, removed, or reloaded on disk.
    ///
    /// Carries the full authoritative list plus the IDs that changed or were
    /// removed so the shell can surgically unmount, swap cache-busted assets,
    /// and remount only affected extensions without reloading the page.
    #[serde(rename = "extensions.changed")]
    ExtensionsChanged {
        extensions: Vec<ShellExtension>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        changed: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        removed: Vec<String>,
    },

    /// A rejected message. Delivered to the client that caused it where there
    /// is one, and broadcast otherwise — an error the shell caused is one it
    /// must see on the channel it already listens to.
    #[serde(rename = "error")]
    Error { context: String, message: String },
}

impl Event {
    /// Whether this event carries data that is not every client's to see.
    ///
    /// The control socket is 0600, but 0600 is an owner check rather than an
    /// identity one: any process running as this user may open it. What the
    /// shell draws for that user — copied clipboard text, notification bodies,
    /// the saved session, an AI account's usage and one-time login codes — is
    /// personal even to another process of the same user, so it reaches only
    /// clients the compositor can classify as either its supervised shell or
    /// the compositor binary itself (see `ViewportState::client_is_trusted`).
    ///
    /// Everything else stays on the broadcast channel. Window titles and
    /// network names are visible to every process through the protocols that
    /// publish them, and making them private would break bars and scripts
    /// written against the existing stream for no privacy gain.
    pub fn is_private(&self) -> bool {
        matches!(
            self,
            Self::ClipboardHistory { .. }
                | Self::NotificationAdd(_)
                | Self::NotificationHistory { .. }
                | Self::SessionRestore { .. }
                | Self::AiAuth { .. }
                | Self::AiUsage { .. }
        )
    }
}

/// One event as the log may see it.
///
/// `Event` is printed whole at debug for everything posted to a shell
/// (`state/frame_clock.rs`) and at error whenever `to_string` fails, and the
/// derived `Debug` printed every field of it. Six of its variants are kept off
/// the broadcast channel because a process running as this user is not
/// entitled to their contents (see [`Event::is_private`]) — clipboard text,
/// notification summaries and bodies, the saved session, an AI login's
/// verification URL, one-time device code and failure message, and what an AI
/// account has left of its plan. A `tracing::debug!` put all of that into the
/// journal, which is a file every process on the machine can read.
///
/// This serialises the event and prints the wire message, so what a log line
/// shows is what the shell was sent, with the values under
/// [`PRIVATE_PAYLOADS`] replaced by `<secret>`. Walking the serialised
/// message rather than the struct covers a payload nested inside a list —
/// `clipboard.history`'s entries, `ai.usage`'s rows — and applies the same
/// rule to a variant added later. The payload structs that can also be logged
/// on their own redact themselves against the same key list
/// (`snapshots::AiUsage`, `snapshots::Notification`), because this `Debug`
/// cannot reach a notification printed directly.
impl std::fmt::Debug for Event {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match serde_json::to_value(self) {
            Ok(mut value) => {
                if self.is_private() {
                    // `session.restore` is one blob of window titles and
                    // layout, so the value itself goes; the others keep their
                    // shape and lose only the payload fields.
                    let secret: &[&str] = match self {
                        Self::SessionRestore { .. } => &["state"],
                        _ => PRIVATE_PAYLOADS,
                    };
                    crate::request::redact_secrets(&mut value, secret);
                }
                write!(f, "{value}")
            }
            // A float JSON cannot carry (a NaN in a status sample) is the one
            // way this can fail. Nothing is printed either way.
            Err(_) => f.write_str("<event>"),
        }
    }
}

/// The keys under which a private event carries something that is not for
/// every process on the machine.
///
/// `text` is a clipboard entry, `summary` and `body` a notification, and
/// `url`, `code` and `message` an interactive AI login's verification address,
/// its one-time device code, and the provider's explanation of why the last
/// attempt failed — which can name the account it tried to log in. The code is
/// a bearer credential for the account until it is redeemed, so it is the
/// field that must not reach a log at all. `primary`, `secondary`, `remaining`,
/// `primary_seconds`, `secondary_seconds`, `primary_reset` and
/// `secondary_reset` are what an AI account has left of its plan and when the
/// window refills, which is the account's business rather than the machine's.
///
/// Named by key rather than by variant so a payload nested in a list is
/// covered by the same list, and shared with the payload structs that redact
/// themselves (`snapshots::AiUsage`, `snapshots::Notification`) so a log line
/// from `Event`'s `Debug` and one from a struct's say the same thing.
const PRIVATE_PAYLOADS: &[&str] = &[
    // A clipboard entry's text.
    "text",
    // A notification's summary and body.
    "summary",
    "body",
    // An interactive AI login's verification address, device code, and failure
    // text.
    "url",
    "code",
    "message",
    // What an AI account has left of its plan, in the provider's own units and
    // in seconds, and when each window resets.
    "primary",
    "secondary",
    "remaining",
    "primary_seconds",
    "secondary_seconds",
    "primary_reset",
    "secondary_reset",
];

/// Where a user shell extension mounts in the desktop shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExtensionSlot {
    BarLeft,
    BarCenter,
    BarRight,
    Desktop,
    Overlay,
}

/// One discovered, validated user shell extension.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShellExtension {
    pub id: String,
    pub name: String,
    pub slot: ExtensionSlot,
    /// Resolved local `file://` script URL carrying a cache-busting revision.
    pub script: String,
    /// Optional resolved local `file://` stylesheet URL carrying a cache-busting revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
    /// Revision token that changes whenever the extension's manifest or assets change.
    pub revision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<serde_json::Value>,
}

/// Transient feedback a shell should draw for a user-requested status change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StatusOsd {
    Volume,
    Microphone,
    Brightness,
}

/// One shortcut an application is asking to be told about.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShortcutRow {
    /// The application's own name for it, which comes back on every activation
    /// so it knows which of its shortcuts fired.
    pub id: String,
    /// What the application says the shortcut is for, in words meant for the
    /// person answering. This is the only thing in the dialogue that explains
    /// *why*, so a shell should draw it even when it is empty — an application
    /// asking for a key and declining to say what for is worth seeing.
    pub description: String,
    /// The chord, spelled the way `binds` in the config file spells it —
    /// `Mod4+Shift+s` — rather than the way the portal spelled it. The person
    /// answering has to compare it against the keyboard they already have, and
    /// a second spelling of the same chord makes that harder for no gain.
    pub trigger: String,
}

/// Something an application could be given a picture of.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CastSource {
    /// One of `output`, `window`, `all-outputs`, `follow-window` or
    /// `follow-output`.
    ///
    /// The first two name a particular thing and never change. The last three
    /// name whatever is in front at the time: every monitor at once, whichever
    /// window has the keyboard, whichever monitor is being worked on. A shell
    /// that does not know a kind should still draw the row — `label` and
    /// `detail` carry what it is — and the kind is there to mark it.
    pub kind: String,
    /// What to show the user: a monitor's name, a window's title, or the
    /// compositor's own name for a source that points at nothing in
    /// particular.
    pub label: String,
    /// The line under it — the make and model of a monitor, the application of
    /// a window, or what a following source will follow. Empty string, never
    /// null.
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewAdded {
    pub id: u32,
    pub title: String,
    pub app_id: String,
    /// Stable application-provided identity from xdg-toplevel-tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    pub output: String,

    /// So the shell can refuse to shrink a window past what its client accepts.
    /// Zero on an axis when the client has no opinion, which is most X11
    /// windows and many xdg ones.
    pub min_width: i32,
    pub min_height: i32,

    /// True when this is a replay in answer to `view.query` rather than a
    /// window that just mapped.
    pub replay: bool,

    /// True for an X11 client under Xwayland.
    ///
    /// A window rule can match on it — Hyprland's `xwayland` matcher — and the
    /// shell cannot work it out: both an X11 window and a Wayland one arrive
    /// as a toplevel with an app_id and a title, and the only difference is
    /// which protocol surface is behind them.
    #[serde(default)]
    pub xwayland: bool,

    /// What the client says it is showing, from `wp_content_type_v1`:
    /// `"game"`, `"video"`, `"photo"` or `"none"`. Hyprland's `content`
    /// matcher. Updated later through `view.props` when it changes.
    #[serde(default = "content_none")]
    pub content: String,

    /// Dialogs and fixed-size windows want floating rather than tiling. The
    /// compositor can see the signals — a parent toplevel, an X11 window type —
    /// and the shell cannot.
    pub floating: bool,

    /// Whether the compositor currently keeps this window minimized.
    #[serde(default)]
    pub minimized: bool,

    /// The window this one is a dialog *of*, when it is one.
    ///
    /// The same parent link `floating` is partly inferred from, named rather
    /// than reduced to a boolean. A layout that places windows by hand needs
    /// it: a dialog belongs next to the window it came from, and putting it in
    /// the middle of the screen puts it in the middle of nothing in particular
    /// when its parent is somewhere else entirely.
    ///
    /// Absent when the window is not a dialog, and also when its parent is a
    /// surface that was never announced as a view. Omitted from the wire
    /// rather than sent as null, so a shell written against the older message
    /// sees exactly what it saw before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<u32>,

    /// Mapped views whose verified processes are ancestors of this view's
    /// process, nearest first. Process ids never cross the shell protocol.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ancestors: Vec<u32>,

    /// The window's natural size, which is what a floating window opens at.
    pub width: i32,
    pub height: i32,

    /// Where the shell last placed this window, in layout pixels: the latest
    /// `view.layout` resolved rectangle.
    ///
    /// Carried only in a trusted client's `view.query` reply. Absent on a live
    /// `view.added`, on an untrusted query, and for a window the shell has not
    /// laid out yet — so an untrusted read is byte-identical to the message
    /// before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rect: Option<crate::geometry::Box>,

    /// The application process the kernel reported for the client's Wayland
    /// connection, from the peer credentials of its `wl_client`.
    ///
    /// Carried only in a trusted client's `view.query` reply. Absent
    /// otherwise, and absent for an X11 window under Xwayland: the pid
    /// available there belongs to the Xwayland server, not the application,
    /// and `_NET_WM_PID` is client-supplied, so it is not proof of ownership.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

/// The terminator of a `view.query` reply.
///
/// Every window event belonging to the snapshot has been sent by the time
/// this arrives, including when zero windows are mapped. `seq` names the
/// snapshot for a later `view.query` sent with `since`, which replies with
/// only the windows added, removed or changed since; `focused` carries the
/// focused view id (absent from the old wire otherwise, where focus only
/// arrived as separate `view.focused` events).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotComplete {
    /// Process-monotonic snapshot identifier; pass this to a later
    /// `view.query` as `since` to receive only deltas.
    pub seq: u64,
    /// The focused view id at the moment of the snapshot; `0` means no window
    /// holds focus (the shell itself does).
    pub focused: u32,
    /// True when the reply was a complete snapshot: `view.added` carried every
    /// mapped window. False when it was a delta against the requested `since`.
    /// A `since` that is unknown, expired, or from another trust scope falls
    /// back to a full snapshot with this true.
    #[serde(default)]
    pub full: bool,
}

/// A message from before `content` existed means the client declared nothing.
fn content_none() -> String {
    "none".to_owned()
}

#[cfg(test)]
mod tests;
