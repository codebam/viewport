use crate::dbus::sync::connection::BuildBlocking as _;
// SPDX-License-Identifier: GPL-3.0-or-later
//
// The system tray.
//
// Nothing on a Linux desktop puts an icon in a tray. It registers itself with
// whichever program has claimed `org.kde.StatusNotifierWatcher` and waits to be
// asked what it looks like — the protocol KDE wrote, GNOME adopted through an
// extension, and every toolkit implements. There is no Wayland protocol for
// this and there is not going to be one.
//
// So the compositor claims the name and forwards the tray to the shell, for the
// same reason it claims `org.freedesktop.Notifications`: the shell is the
// desktop, and a tray drawn by a separate bar would be a second program with a
// second configuration language, floating over a compositor that already knows
// where everything is.
//
// Three names are involved and it is worth being clear about which does what.
// The *watcher* is the registry, and there is one per session — that is the
// name this claims. A *host* is something that draws the tray, and it registers
// itself with the watcher so that items know somebody is listening; a session
// with no host makes some applications fall back to a window of their own. This
// is both, so it claims a host name as well and registers it with itself.
//
// It runs on threads of its own, like notifications and for the same reason:
// zbus wants an async runtime, this loop is GLib with calloop inside it, and
// three schedulers agreeing is worse than one channel. Every D-Bus call an item
// answers — reading its properties, activating it — happens on the worker
// thread, because an application that has stopped answering the bus must not
// take the desktop's frame loop with it. And the calls that wait for an answer
// run under a deadline of their own, because a worker that can be parked for
// minutes by one wedged application is only a smaller version of the same
// problem.

use crate::dbus::sync::proxy::BuildBlocking as _;
use crate::dbus::sync::NameRequestExt as _;
use crate::dbus::sync::ProxyExt as _;
use crate::dbus_util::Deadline;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use viewport_ipc::event::TrayItem;

use crate::text::truncate;

/// What the tray thread sends the compositor: the whole tray, whenever any
/// part of it changes. See `Event::TrayUpdate` for why it is a snapshot.
#[derive(Debug)]
pub enum Message {
    Items(Vec<TrayItem>),
    /// One item's menu, fetched and ready for the shell to draw. Carries the
    /// position the click came with, so the menu opens under the icon.
    Menu {
        id: String,
        x: i32,
        y: i32,
        items: Vec<viewport_ipc::event::TrayMenuItem>,
    },
    /// An open menu that the compositor itself took down: Enter or Escape
    /// arrived over the control socket rather than from the shell, which
    /// would have closed it itself. The application has already been told,
    /// so the shell takes the menu away without sending anything back.
    MenuClosed {
        id: String,
    },
}

/// The interface every tray item implements, whichever toolkit wrote it.
///
/// Ayatana's fork of this specification kept the KDE interface name, so there
/// is only one to speak.
const ITEM: &str = "org.kde.StatusNotifierItem";
/// The menu interface an item points at with its `Menu` property.
///
/// Not part of the tray specification at all — it is Canonical's, written for
/// Unity, and it is what GTK and Qt both publish a menu through. An item that
/// implements neither this nor `ContextMenu` has no menu, which is allowed.
const MENU: &str = "com.canonical.dbusmenu";
/// The standard interface every object on the bus implements, and where the
/// one call that reads an item's whole property set at once lives.
///
/// A property may also be read one at a time through it, which is what this
/// used to do — once per property, sequentially, under one deadline.
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const WATCHER_NAME: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";

/// Where an item lives when it registered a bus name rather than a path.
const DEFAULT_PATH: &str = "/StatusNotifierItem";

/// The size the icon is chosen for. The bar is a web page and can scale
/// whatever it is given, so this only decides which of the sizes an
/// application offers is the one worth sending.
const ICON_SIZE: u32 = 22;

/// The most an item's `Title` — or the `Id` it falls back to — may
/// contribute. Generous next to a toolbar label, and far short of what a
/// bus message can carry.
const MAX_TITLE: usize = 1024;
/// The most a tooltip's title and body together may contribute.
const MAX_TOOLTIP: usize = 4 * 1024;
/// The most an `IconName` may contribute before it goes into a lookup.
/// Path-sized rather than name-sized, because an absolute path is what
/// several toolkits publish and a real one can be nearly `PATH_MAX` long.
const MAX_ICON_NAME: usize = 4096;
/// The most an `IconThemePath` may contribute. Sized like a path for the same
/// reason: an item that ships its icons deep in a private tree still has to
/// resolve.
const MAX_THEME_PATH: usize = 4096;
/// How many resolved icons are cached.
///
/// Both this and the byte cap below exist because neither is a bound alone:
/// a 512 KiB icon file becomes a ~683 KiB data URL, so 256 of the largest
/// ones would be some 170 MiB. The entry cap bounds churn; the byte cap is
/// the one that bounds memory.
const MAX_ICON_CACHE_ENTRIES: usize = 256;
/// The most the resolved-icon cache may hold, in bytes of data URLs.
const MAX_ICON_CACHE_BYTES: usize = 8 << 20;
/// The most every icon in one snapshot may contribute together.
///
/// [`MAX_ICON_CACHE_BYTES`] bounds what is cached, not what is sent: an item
/// keeps its own copy of its URL, so [`MAX_ITEMS`] items at the per-icon
/// budget would still be several megabytes serialised into a single
/// `tray.update`. Past this, an item is sent without its icon — the row keeps
/// its label, which is how an item that has no icon already looks — rather
/// than the message growing with the number of applications on the bus.
const MAX_SNAPSHOT_ICON_BYTES: usize = 4 << 20;

/// How many items the tray will hold.
///
/// A registration is a D-Bus method any session peer can call, and an item it
/// names costs a row here, a row in the watcher's registry and a row in every
/// snapshot the shell is sent. The specification has nothing like a ceiling, so
/// the ceiling is this process's: a desk with more than this many tray icons is
/// not a desk whose bar can draw them.
const MAX_ITEMS: usize = 256;

/// How deep a menu's tree may nest, and how many rows one layout may yield.
///
/// Every node examined is charged, visible or not, so the row cap bounds the
/// walk itself: a hostile or cyclic `com.canonical.dbusmenu` layout is
/// otherwise unbounded work on the worker that builds the rows.
const MAX_MENU_DEPTH: usize = 16;
const MAX_MENU_ITEMS: usize = 512;

/// The most icon bytes one `tray.menu` message may carry between its rows.
///
/// A row budget alone does not bound the message: 512 rows at one icon each —
/// each within [`crate::icon::MAX_MENU_ICON_URL`] — is still 16 MiB of base64
/// in a single line the shell parses on its main thread. Charging the rows'
/// URLs against one total, as the snapshot budget charges tray icons, keeps
/// one layout from growing the line past what the snapshot may carry. A row
/// past the budget is sent without its icon rather than being cut: the row
/// keeps its label, which is how an item that has no icon already looks.
const MAX_MENU_ICON_BYTES: usize = 4 << 20;

/// How long one item must sit between signal-driven refreshes.
///
/// Coalescing ends when the worker takes the pending slot, so a signal flood
/// — an item signalling in a tight loop, or an application that re-registers
/// on every wake — costs one full `GetAll` snapshot per signal after the
/// first, and each snapshot is published whole. The throttle is per item and
/// it defers rather than drops: a change that arrives inside the interval
/// is queued again, so the last change in a burst is what the next refresh
/// reads, and a quiet item is refreshed on its first signal after the
/// interval, exactly as before. A forced refresh (a registration) always
/// runs, because it is the one event that can revive an unresponsive item.
const MIN_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// How many of those [`MAX_ITEMS`] one connection may hold.
///
/// The ceiling above bounds the tray; it does not bound a peer. A connection
/// that registers distinct paths in a loop takes every slot, and the tray is
/// then closed to the rest of the session until that connection goes away —
/// a buggy program or a hostile one, indistinguishable from here, and the
/// remedy is a share rather than a global cap. An honest item is one per
/// connection; the widest exception, a process hosting several panels' items,
/// is in the single digits, so this refuses nothing an application does on
/// purpose while leaving the tray available to everyone else.
const MAX_ITEMS_PER_OWNER: usize = 16;

/// How many pixmaps one `IconPixmap`/`AttentionIconPixmap` may list, and how
/// many bytes of ARGB data they may carry between them.
///
/// The variant has already been deserialised when `pixmap_url` sees it, so a
/// cap here does not un-allocate what the bus handed over — but both are
/// decided off a borrow, so an oversized property is refused without a second
/// copy of it, and the caps still bound what gets materialised, scanned by
/// `icon::pixmap_url`'s filter, or encoded. They also refuse the shapes no
/// honest item sends: GNOME's items offer four sizes, and a 16 MiB ARGB
/// payload at 4 bytes a pixel is already a 2048x2048 picture. With both caps,
/// a hostile property costs the deserialisation the bus already paid for and
/// nothing beyond it.
const MAX_PIXMAPS: usize = 32;
const MAX_PIXMAP_TOTAL_BYTES: usize = 16 * 1024 * 1024;
/// The longest object path a path-form registration may name.
///
/// An object path is client-chosen, and the key built from it is stored in
/// `entries`, in the registry and in every published snapshot. A real
/// `StatusNotifierItem` path is a hundred bytes at the outside; refusing an
/// oversized one is both the memory bound and the shape check.
const MAX_PATH: usize = 1024;

/// The largest wheel step one `Scroll` call to a tray item may carry.
///
/// The `tray.scroll` request already clamps its delta to
/// `viewport_ipc::request::MAX_WHEEL_NOTCHES` at parse time, so this is the
/// same bound a second time, at the boundary that reaches the application:
/// a direct caller of [`Tray::scroll`] cannot spell a step no hand could
/// turn onto the item's bus interface either. The item reads the delta as
/// wheel steps — a volume applet steps once per notch — so an `i32::MAX`
/// here is a volume pegged, a playlist skipped to its end, in one call the
/// socket never vetted.
const MAX_SCROLL_DELTA: i32 = viewport_ipc::request::MAX_WHEEL_NOTCHES;

/// The identity of one resolved icon file: where it really is, its size and
/// its modification time. The strings an item published are deliberately not
/// part of it: they are app-controlled, and the same file can be named by a
/// different pair on every signal.
type IconCacheKey = (PathBuf, u64, u128);

/// What one icon lookup was asked for: the name, the item's own theme path
/// and the desktop theme it was resolved against.
///
/// This is the key the name cache is consulted by, before any theme
/// directory is walked. It is bounded with the strings it holds — truncated
/// past [`MAX_ICON_NAME`]/[`MAX_THEME_PATH`] before it is built — and capped
/// in entries like the cache it points into, because an application choosing
/// a fresh name per signal must not be able to grow it without bound merely
/// by never repeating itself.
type IconNameKey = (String, String, String);

/// How long one item gets to answer before the tray stops waiting.
///
/// Longer than any honest item needs and short enough that a wedged one is a
/// hiccup rather than a hang: the worker has clicks, scrolls and refreshes for
/// every *other* item queued behind it.
const ITEM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);
/// How long any single call on the connection may run.
///
/// This is what collects the threads [`crate::dbus_util::with_deadline`]
/// walks away from: the worker gives up at `ITEM_TIMEOUT`, but the thread it
/// handed the proxy to keeps trying until zbus itself gives up. Without this
/// bound an abandoned thread is abandoned forever, and a session that
/// accumulates wedged items accumulates threads to match. Generous next to
/// `ITEM_TIMEOUT` on purpose — the deadline that matters is the worker's, and
/// this one must never be what an honest item trips over.
const CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// The half of the tray the compositor keeps.
#[derive(Default)]
pub struct Tray {
    /// The worker, once it has been started. Absent means the tray has never
    /// been enabled in this session — not that it is off, which is
    /// `enabled` below.
    worker: Option<mpsc::Sender<Command>>,
    /// What the configuration last asked for. Kept so that a reload that does
    /// not mention the tray does not toggle it, and so a disabled tray does
    /// not start a bus connection it will not use.
    enabled: bool,
    /// Where a tray snapshot is sent. Absent until the event loop has a source
    /// to receive one — and absent for good in a run with no loop at all,
    /// which is what makes every method here safe to call from a test.
    events: Option<smithay::reexports::calloop::channel::Sender<Message>>,
    /// Whether this compositor is the session's own — the one on DRM. The
    /// wide names are asked for only by that one; see `crate::dbus::may_claim`.
    /// Set in `attach`, before anything can be enabled.
    session_compositor: bool,
    /// The icon theme last asked for, kept like `enabled` so one configured
    /// before the worker starts is replayed to it rather than dropped by
    /// `send` and silently replaced by the worker's default `hicolor`.
    icon_theme: Option<String>,
}

impl Tray {
    /// Where tray snapshots go. Called once, when the event loop has a source
    /// for them; nothing starts before this, because a tray with nowhere to
    /// send itself is a bus connection kept open for no reader.
    pub fn attach(
        &mut self,
        events: smithay::reexports::calloop::channel::Sender<Message>,
        enabled: bool,
        session_compositor: bool,
    ) {
        self.events = Some(events);
        self.session_compositor = session_compositor;
        self.set_enabled(enabled);
    }

    /// Turn the tray on or off, as the configuration says.
    ///
    /// Called on every configuration load, including reloads, so this is both
    /// how the tray starts and how it is taken away again. Turning it off
    /// releases the bus names rather than tearing the connection down:
    /// applications watch for the watcher's name appearing and disappearing,
    /// which is exactly the signal they should get, and the thread that would
    /// have to be killed to close the connection is blocked reading from the
    /// bus.
    ///
    /// A failure to start is not fatal. A session with no D-Bus, or one where
    /// a KDE tray or a GNOME extension already holds the watcher name, still
    /// has a working compositor and a tray drawn by whoever got there first.
    pub fn set_enabled(&mut self, enabled: bool) {
        let Some(events) = self.events.clone() else {
            // Not attached yet: remember what was asked for, and let `attach`
            // act on it.
            self.enabled = enabled;
            return;
        };
        if enabled == self.enabled && (self.worker.is_some() || !enabled) {
            return;
        }
        self.enabled = enabled;

        if self.worker.is_none() {
            if !enabled {
                // Never started and not wanted: nothing to do, and in
                // particular no bus connection to open.
                return;
            }
            // Starting no longer touches the bus on this thread — the
            // connection is made inside the worker — so there is nothing to
            // fail here, and a bus that never answers is reported through the
            // events channel like any other empty tray.
            self.worker = Some(start(events, self.session_compositor));
            // A theme configured before the worker existed was only being
            // remembered, so replay it now — ahead of the `Enable` below, so
            // the first fetch already resolves against it.
            self.send_stored_icon_theme();
        }
        self.send(Command::Enable(enabled));
    }

    /// Which icon theme names are resolved against, from the configuration.
    ///
    /// Remembered as well as sent, like `enabled` before `attach`: before
    /// the worker starts `send` has nowhere to put the command, and a theme
    /// configured in that window would otherwise be lost to the default.
    pub fn set_icon_theme(&mut self, theme: String) {
        self.icon_theme = Some(theme.clone());
        self.send(Command::IconTheme(theme));
    }

    /// Replay the remembered icon theme to a just-started worker.
    fn send_stored_icon_theme(&self) {
        if let Some(theme) = self.icon_theme.clone() {
            self.send(Command::IconTheme(theme));
        }
    }

    /// A click on an item, forwarded to whoever owns it.
    pub fn activate(&self, id: String, button: String, x: i32, y: i32) {
        self.send(Command::Activate { id, button, x, y });
    }

    /// A row of an open menu was chosen.
    pub fn menu_click(&self, id: String, item: i32) {
        self.send(Command::MenuClick { id, item });
    }

    /// A key pressed while an item's menu is open.
    ///
    /// The menu is drawn by the shell but navigated here: the rows, what is
    /// under each of them and what the application calls them are all things
    /// the compositor fetched, and Enter has to know which row it means. `key`
    /// is one of `up`, `down`, `left`, `right`, `enter` or `escape`; anything
    /// else does nothing rather than guessing.
    ///
    /// `item` names the row a pointer action applies to — a click on a row
    /// that has children opens or closes its submenu, and the application is
    /// told the same thing the keyboard would have told it. `None` is the
    /// keyboard moving from wherever it already is.
    pub fn menu_key(&self, id: String, key: String, item: Option<i32>) {
        self.send(Command::MenuKey { id, key, item });
    }

    /// An open menu was dismissed without a choice.
    pub fn menu_closed(&self, id: String) {
        self.send(Command::MenuClosed { id });
    }

    /// The wheel over an item.
    pub fn scroll(&self, id: String, delta: i32, orientation: String) {
        self.send(Command::Scroll {
            id,
            delta: delta.clamp(-MAX_SCROLL_DELTA, MAX_SCROLL_DELTA),
            orientation,
        });
    }

    fn send(&self, command: Command) {
        if let Some(worker) = self.worker.as_ref() {
            let _ = worker.send(command);
        }
    }
}

/// What the registry did with a registration.
#[derive(Debug, PartialEq, Eq)]
enum Admission {
    /// Already known: a re-registration, which is an item saying it is back.
    Known,
    /// Recorded for the first time.
    Added,
    /// This connection already holds its share; nothing was recorded.
    OwnerFull,
    /// The ceiling is reached; nothing was recorded.
    Full,
}

/// The typed identity of one tray item: the bus name it registered under
/// and the object path it published at.
///
/// This is the only form internal identity takes. The joined string the
/// shell sees (`<service><path>`, in `tray.update` ids and echoed back by
/// activate/menu/scroll commands) is an opaque boundary spelling, produced
/// by [`ItemKey::exposed`] and recovered only at that boundary by
/// [`ItemKey::decode_exposed`] — never by splitting an internally joined
/// string. The encoding is lossless because a bus name never contains `/`
/// and an object path always starts with one, so the first slash is the
/// boundary.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct ItemKey {
    /// The name the item registered under: a well-known bus name for a
    /// name-form registration, the sender's unique name (`:1.42`) for a
    /// path-form one.
    service: String,
    /// The validated object path the item lives at.
    path: String,
}

impl ItemKey {
    fn new(service: &str, path: &str) -> Self {
        Self {
            service: service.to_owned(),
            path: path.to_owned(),
        }
    }

    /// The shell/IPC spelling of this key, and the one
    /// `RegisteredStatusNotifierItems` answers with.
    fn exposed(&self) -> String {
        format!("{}{}", self.service, self.path)
    }

    /// Recover a key from its exposed spelling, at the shell boundary
    /// only — an id the shell sends back in an activate/menu/scroll
    /// command. Anything that is not `<bus name><object path>` is not a
    /// key this tray issued.
    fn decode_exposed(exposed: &str) -> Option<Self> {
        let (service, path) = exposed.split_once('/')?;
        if service.is_empty() || path.len() > MAX_PATH {
            return None;
        }
        // Rebuild the path with its leading slash for validation.
        let path = format!("/{path}");
        zbus::ObjectPath::try_from(path.as_str()).ok()?;
        Some(Self {
            service: service.to_owned(),
            path,
        })
    }
}

impl std::fmt::Display for ItemKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.exposed())
    }
}

/// One entry in the watcher's registry.
///
/// Tracks the typed item key alongside the registering connection's unique
/// D-Bus name (`owner`). D-Bus signals always carry the unique bus name in
/// `header.sender()`, never a well-known name such as
/// `org.kde.StatusNotifierItem-<pid>-<id>`, so matching signals against
/// `owner` + the key's path is what keeps well-known-name (Qt/KDE) tray
/// items updating after initial registration.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RegisteredItem {
    key: ItemKey,
    owner: String,
}

impl RegisteredItem {
    fn service(&self) -> &str {
        &self.key.service
    }
}

/// Add a key to the watcher's registry, within [`MAX_ITEMS`] and within the
/// registering connection's share of it ([`MAX_ITEMS_PER_OWNER`]).
///
/// A repeat of a key it already holds is admitted even at either bound: the
/// row is the connection's own, and refusing the repeat would leave a peer
/// that filled its share unable to refresh what it holds.
fn admit(items: &mut Vec<RegisteredItem>, key: &ItemKey, owner: &str) -> Admission {
    if let Some(existing) = items.iter_mut().find(|item| item.key == *key) {
        existing.owner.clear();
        existing.owner.push_str(owner);
        Admission::Known
    } else if items.iter().filter(|item| item.owner == owner).count() >= MAX_ITEMS_PER_OWNER {
        Admission::OwnerFull
    } else if items.len() >= MAX_ITEMS {
        Admission::Full
    } else {
        items.push(RegisteredItem {
            key: key.clone(),
            owner: owner.to_owned(),
        });
        Admission::Added
    }
}

/// Find every registered item key owned by `sender` at `path`.
fn matching_signal_keys(items: &[RegisteredItem], sender: &str, path: &str) -> Vec<ItemKey> {
    items
        .iter()
        .filter(|item| item.owner == sender && item.key.path == path)
        .map(|item| item.key.clone())
        .collect()
}

/// Remap a well-known item name to the unique name that now owns it.
///
/// A `NameOwnerChanged` with a non-empty new owner for a name an item
/// registered under is an owner transfer, not a disappearance: the item
/// lives on under its new connection, so signal matching must follow the
/// new unique name. Returns whether any row changed.
fn transfer_owner(items: &mut [RegisteredItem], name: &str, new_owner: &str) -> bool {
    if name.is_empty() || new_owner.is_empty() {
        return false;
    }
    let mut changed = false;
    for item in items.iter_mut().filter(|item| item.key.service == name) {
        if item.owner != new_owner {
            item.owner.clear();
            item.owner.push_str(new_owner);
            changed = true;
        }
    }
    changed
}

/// The path half of a registration: the sender's unique name and the object
/// path it named.
///
/// The bus-name half needs an async ownership check and is handled by the
/// caller. This is the pure part — the shape and the size — so a registration
/// whose argument is not an object path is refused before anything stores it.
fn path_registration(sender: &str, service: &str) -> Option<ItemKey> {
    if sender.is_empty() || service.len() > MAX_PATH {
        return None;
    }
    zbus::ObjectPath::try_from(service).ok()?;
    Some(ItemKey::new(sender, service))
}

/// One queued change for an item key: whether it must be forced, and when
/// a throttled refresh falls due.
///
/// `Register` forces a fetch because a fresh registration is the one event that
/// gives an unresponsive item another chance; a signal does not. When a
/// registration arrives behind a signal already waiting, the waiting entry is
/// upgraded rather than a second command queued.
///
/// `due` is the coalescing timer's half: `None` while a command for the
/// change is queued or in hand, `Some` once the worker has deferred the
/// refresh for falling inside [`MIN_REFRESH_INTERVAL`]. The worker loop
/// waits with `recv_timeout` until the earliest due instant and flushes
/// what is due then, so a deferred refresh never parks the only worker
/// thread — the sleep it replaced starved every click and menu queued
/// behind the remainder of one item's interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingChange {
    force: bool,
    due: Option<std::time::Instant>,
}

type PendingItems = std::sync::Arc<std::sync::Mutex<HashMap<ItemKey, PendingChange>>>;

/// One queued `Register` per item key, shared with the watcher so a
/// registration loop is one command rather than one per call.
type PendingRegisters = std::sync::Arc<std::sync::Mutex<HashSet<ItemKey>>>;

/// One queued `LayoutUpdated` per `(sender, menu_path)`, shared with the menu
/// signal feed. The rule that feeds this has no sender filter, so the set is
/// capped at [`MAX_PENDING_LAYOUTS`]: a peer that never repeats a path must
/// still not be able to grow either the set or the worker queue without bound.
type PendingLayouts = std::sync::Arc<std::sync::Mutex<HashSet<(String, String)>>>;

/// The ceiling on pending layout updates, the same as the item registry's.
/// Even an unfiltered peer can fill at most this many slots; the worker drains
/// each command when it reaches it.
const MAX_PENDING_LAYOUTS: usize = MAX_ITEMS;

/// The coalescing sets shared between the bus-facing threads and the worker.
#[derive(Clone, Default)]
struct PendingSets {
    items: PendingItems,
    registers: PendingRegisters,
    layouts: PendingLayouts,
}

/// The gate the watcher registration path consults before it records
/// anything: shared with the worker, which opens it in `claim` and closes
/// it in `release`. A registration that arrives while the tray is disabled
/// is refused without being recorded, so the registry can never hold a row
/// the worker then drops the registration for — the race that stranded
/// items permanently invisible.
type EnabledGate = std::sync::Arc<std::sync::atomic::AtomicBool>;

/// Whether a signal-driven refresh is still inside [`MIN_REFRESH_INTERVAL`]
/// of the last one. A pure decision over the stamp, so it can be pinned
/// without a bus or a clock that has to be waited out; `None` — never
/// refreshed — is never throttled, which is what lets a new item be read on
/// its first signal however soon it arrives.
fn refresh_throttled(last: &Option<std::time::Instant>) -> bool {
    last.is_some_and(|at| at.elapsed() < MIN_REFRESH_INTERVAL)
}

/// When a throttled refresh falls due: the last refresh plus the interval.
/// `None` — never refreshed — has nothing to
/// defer, which is the same shape as [`refresh_throttled`]'s answer.
fn refresh_due(last: &Option<std::time::Instant>) -> Option<std::time::Instant> {
    last.map(|at| at + MIN_REFRESH_INTERVAL)
}

/// Queue one item change, coalescing a burst for the same key into one command.
///
/// A change that finds its slot already holding a *deferred* refresh joins
/// that refresh without queueing anything — the timer will flush it — unless
/// it forces: a forced change bypasses the throttle, so an upgrade of a
/// deferred slot clears its due instant and queues a command at once rather
/// than making a registration wait out somebody else's interval.
fn queue_item_change(
    pending: &PendingItems,
    commands: &mpsc::Sender<Command>,
    key: ItemKey,
    force: bool,
) {
    let wake = {
        let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
        match pending.get_mut(&key) {
            Some(waiting) => {
                waiting.force |= force;
                // A forced change behind a deferred refresh wakes the
                // worker at once: the due instant comes out, so the
                // queued command is the only wake-up the change needs.
                force && waiting.due.take().is_some()
            }
            None => {
                // Also the ceiling on what a signal flood can hold: the worker
                // takes one key out before it looks at the item, so this is a
                // queue of at most one command per registered item.
                if pending.len() >= MAX_ITEMS {
                    return;
                }
                pending.insert(key.clone(), PendingChange { force, due: None });
                true
            }
        }
    };
    if wake {
        let _ = commands.send(Command::ItemChanged { key, force });
    }
}

/// Queue a `Register` for `key`, coalescing repeats.
///
/// A repeat (`Admission::Known`) for a key whose `Register` is already queued
/// coalesces into that one command: an item that calls
/// `RegisterStatusNotifierItem` in a loop can hold at most one queued command
/// per key (plus the one the worker may be handling), bounded by [`MAX_ITEMS`]
/// over all keys. A first admission (`Admission::Added`, `repeat == false`) is
/// always queued even if a slot is present — its registration is what makes
/// the item appear, and must not be lost behind an earlier command that a
/// `NameLost` may have overtaken.
fn queue_register(
    pending: &PendingRegisters,
    commands: &mpsc::Sender<Command>,
    key: ItemKey,
    repeat: bool,
) {
    {
        let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
        if repeat && pending.contains(&key) {
            return;
        }
        if !pending.contains(&key) {
            if pending.len() >= MAX_ITEMS {
                return;
            }
            pending.insert(key.clone());
        }
    }
    let _ = commands.send(Command::Register { key });
}

/// Take a key out of the pending-register set when the worker handles it.
fn take_pending_register(pending: &PendingRegisters, key: &ItemKey) -> bool {
    pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(key)
}

/// Queue one `LayoutUpdated`, coalescing repeats by `(sender, menu_path)`.
///
/// Only one command per pair is in the channel at a time: a menu that fires a
/// burst of layout signals costs the worker one re-fetch, and the worker takes
/// the pair back out when it handles the command so a later change queues
/// again. `MAX_PENDING_LAYOUTS` bounds the set and the queue together.
fn queue_layout_update(
    pending: &PendingLayouts,
    commands: &mpsc::Sender<Command>,
    sender: String,
    menu_path: String,
) {
    let key = (sender.clone(), menu_path.clone());
    {
        let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
        if pending.contains(&key) {
            return;
        }
        if pending.len() >= MAX_PENDING_LAYOUTS {
            return;
        }
        pending.insert(key);
    }
    let _ = commands.send(Command::LayoutUpdated { sender, menu_path });
}

/// Take one `(sender, menu_path)` out of the pending-layout set when the
/// worker handles it.
fn take_layout_update(pending: &PendingLayouts, sender: &str, menu_path: &str) -> bool {
    pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&(sender.to_owned(), menu_path.to_owned()))
}

/// Take a key out of the pending set. An absent key is an unforced change
/// with nothing deferred — the command that named it was the only copy, and
/// it has been taken already.
fn take_item_change(pending: &PendingItems, key: &ItemKey) -> PendingChange {
    pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(key)
        .unwrap_or(PendingChange {
            force: false,
            due: None,
        })
}

/// The worker's view of a change: the force the command carried, or the one a
/// later registration upgraded the waiting entry with.
fn take_item_force(pending: &PendingItems, key: &ItemKey, force: bool) -> bool {
    take_item_change(pending, key).force || force
}

/// Put a throttled change back with the instant it falls due, without
/// queueing a command: the worker's `recv_timeout` is the wake-up.
///
/// The slot was just taken by the caller, so this normally inserts. One can
/// have reappeared meanwhile — a signal that arrived while the worker was
/// looking at the item — and then the two coalesce into the one deferred
/// refresh, keeping the earlier due instant; a slot with no due instant
/// already has a command queued behind this one, so its due stays unset
/// and that command decides afresh when it is taken.
fn defer_item_change(pending: &PendingItems, key: &ItemKey, force: bool, due: std::time::Instant) {
    let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
    match pending.get_mut(key) {
        Some(waiting) => {
            waiting.force |= force;
            if let Some(existing) = waiting.due {
                waiting.due = Some(existing.min(due));
            }
        }
        None => {
            pending.insert(
                key.clone(),
                PendingChange {
                    force,
                    due: Some(due),
                },
            );
        }
    }
}

/// The earliest deferred refresh in the set, if any — how long the worker
/// loop may wait before it owes the tray a flush.
fn earliest_pending_due(pending: &PendingItems) -> Option<std::time::Instant> {
    pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .filter_map(|change| change.due)
        .min()
}

/// Take every deferred change that has fallen due by `now`, leaving the
/// rest — commands queued, refreshes not yet due — where they were.
fn take_due_changes(
    pending: &PendingItems,
    now: std::time::Instant,
) -> Vec<(ItemKey, PendingChange)> {
    let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
    let due: Vec<ItemKey> = pending
        .iter()
        .filter(|(_, change)| change.due.is_some_and(|at| at <= now))
        .map(|(key, _)| key.clone())
        .collect();
    due.iter()
        .filter_map(|key| pending.remove(key).map(|change| (key.clone(), change)))
        .collect()
}

/// What the worker thread is asked to do, by the compositor and by the bus.
enum Command {
    /// An application registered itself, or re-registered after a restart.
    Register {
        key: ItemKey,
    },
    /// One item changed: a signal saying so, or a re-registration. `force` is
    /// the re-registration, which is the one event that gives an item marked
    /// unresponsive another chance.
    ItemChanged {
        key: ItemKey,
        force: bool,
    },
    /// A bus name went away. Every item owned by it goes with it, which is the
    /// only removal notice a crashing application gives.
    NameLost(String),
    /// One of the signal feeds stopped: the bus connection went away under it,
    /// or the match rule was withdrawn. [`Worker::feed_lost`] is what the loss
    /// costs the tray, and why nothing here reconnects.
    SignalFeedLost {
        feed: Feed,
    },
    Activate {
        id: String,
        button: String,
        x: i32,
        y: i32,
    },
    Scroll {
        id: String,
        delta: i32,
        orientation: String,
    },
    MenuClick {
        id: String,
        item: i32,
    },
    /// A key pressed while a menu is open. See [`Tray::menu_key`].
    MenuKey {
        id: String,
        key: String,
        item: Option<i32>,
    },
    MenuClosed {
        id: String,
    },
    /// A `com.canonical.dbusmenu` layout changed under an open menu.
    ///
    /// The signal names the menu object that changed; the worker matches it
    /// against the menus it has open and re-fetches only those, so a layout
    /// change elsewhere on the bus costs nothing. See
    /// [`Worker::refresh_open_menu`].
    ///
    /// Which item's menu changed, as separate typed fields: the signal's
    /// sender (always a unique name such as `:1.42`) and the menu object
    /// path it carried. The worker resolves the pair against its registry
    /// and open menus — a well-known-name registration matches its
    /// unique-name signals through its recorded `owner` — rather than
    /// recovering identity from a joined string.
    LayoutUpdated {
        sender: String,
        menu_path: String,
    },
    Enable(bool),
    IconTheme(String),
}

/// The signal feeds the tray runs, named so that the rule a pump subscribes to
/// and the rule a failure is reported against cannot drift apart.
///
/// What a lost feed costs depends on which one it was, because they carry
/// different kinds of news: one is how an item says it changed, one is the only
/// notice a dying application gives, one is how an open menu says its rows
/// moved. [`Worker::feed_lost`] answers each with what the tray can still be
/// trusted to say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Feed {
    /// Every item's own signals.
    Items,
    /// `NameOwnerChanged`: the only notice a dying application gives.
    Owners,
    /// `LayoutUpdated`: the notice an open menu's rows moved.
    Menus,
}

impl Feed {
    /// The match rule this feed reads.
    ///
    /// One place, because the pump subscribes with it and the log line that
    /// reports the feed's end names it: a rule spelled twice is a rule that
    /// reports the end of a feed nobody was reading.
    fn rule(&self) -> String {
        match self {
            Self::Items => format!("type='signal',interface='{ITEM}'"),
            Self::Owners => "type='signal',sender='org.freedesktop.DBus',\
                             interface='org.freedesktop.DBus',member='NameOwnerChanged'"
                .to_owned(),
            Self::Menus => format!("type='signal',interface='{MENU}',member='LayoutUpdated'"),
        }
    }
}

/// Tell the worker that one of its feeds has stopped.
///
/// A plain function so the mapping is testable without a bus: the end of a
/// feed is a fact the pump discovers (`crate::dbus_util::drive`), and this is
/// the one thing the tray does with it before the worker gets to decide what
/// the loss costs — see [`Worker::feed_lost`].
fn note_feed_lost(commands: &mpsc::Sender<Command>, feed: Feed) {
    let _ = commands.send(Command::SignalFeedLost { feed });
}

/// One thread reading one match rule, turning messages into commands.
///
/// The shape of [`crate::dbus_util::pump`], except the handler is generic
/// rather than a plain `fn`: the signal feed needs the registry and the
/// coalescing map, and a function pointer cannot capture either. The
/// subscription is made here, on the caller's thread, before the reader starts
/// — the same order the shared helper uses.
fn pump_signals<F>(
    connection: crate::dbus::sync::Connection,
    commands: mpsc::Sender<Command>,
    feed: Feed,
    handle: F,
) -> anyhow::Result<()>
where
    F: Fn(&zbus::Message, &mpsc::Sender<Command>) + Send + 'static,
{
    let rule = feed.rule();
    let parsed = zbus::MatchRule::try_from(rule.as_str())?.to_owned();
    let messages = crate::dbus::sync::MessageIterator::for_match_rule(parsed, &connection, None)?;
    std::thread::Builder::new()
        .name("tray-signals".to_owned())
        .spawn(move || {
            // The feed's end is reported, not swallowed. This used to be a
            // `for message in messages.flatten()`, which dropped the error that
            // means the bus has gone away and ended on an exhausted stream
            // without a word either way: the tray went on drawing the last
            // picture anyone sent for the rest of the session, with every
            // click still reaching an application nothing was listening to.
            // `drive` logs the error — or the clean end, which is the common
            // way a bus goes away — and reports it once; the worker answers
            // with what it can still vouch for, and does not reconnect: see
            // [`Worker::feed_lost`].
            let named = format!("the system tray's {rule}");
            crate::dbus_util::drive(
                &named,
                messages,
                |message| handle(message, &commands),
                || note_feed_lost(&commands, feed),
            )
        })?;
    Ok(())
}

/// Claim the names, serve the watcher, and start the threads that feed it.
///
/// Connecting happens inside the thread this spawns, not on its caller — which
/// is the compositor's event loop, on the way out of a configuration reload.
/// A round trip to a wedged bus daemon must not stall a frame, and a session
/// with no bus at all is reported through the events channel as an empty tray,
/// the way an empty answer is. It is also not retried: a machine with no bus
/// does not grow one because the configuration was reloaded.
fn start(
    events: smithay::reexports::calloop::channel::Sender<Message>,
    session_compositor: bool,
) -> mpsc::Sender<Command> {
    let (commands, inbox) = mpsc::channel();

    // The registry of registered items, shared between the watcher and the
    // worker. The watcher needs it because `RegisteredStatusNotifierItems` is
    // a property an application may read at any moment; the worker needs it
    // because it is the one that learns when a name has died, and an answer
    // that lists the dead forever is worse than none. One list, two readers,
    // and the worker does the pruning.
    let items: std::sync::Arc<std::sync::Mutex<Vec<RegisteredItem>>> = std::sync::Arc::default();
    // One queued change per item key, shared with the signal feed so a burst
    // from one item is one command rather than one per message; with it the
    // pending-register and pending-layout sets that keep repeat registrations
    // and menu layout signals from growing the worker queue.
    let pending: PendingSets = PendingSets::default();
    // The enabled gate shared with the watcher: the watcher is served as
    // soon as the connection is built, before the worker has processed
    // `Enable`, so it must refuse — without recording — any registration
    // that arrives while the tray is off. The worker opens the gate in
    // `claim` and closes it in `release`.
    let enabled_gate: EnabledGate = std::sync::Arc::default();

    let (worker_events, worker_commands) = (events.clone(), commands.clone());
    let spawned = std::thread::Builder::new()
        .name("tray".to_owned())
        .spawn(move || {
            // The watcher object answers on zbus's own executor and does no
            // work: it records nothing, and hands every registration to the
            // worker, which is the one place the item list lives.
            let connection = match crate::dbus::sync::connection::Builder::session()
                .method_timeout(CALL_TIMEOUT)
                .serve_at(
                    WATCHER_PATH,
                    Watcher {
                        commands: worker_commands.clone(),
                        items: items.clone(),
                        registers: pending.registers.clone(),
                        enabled: enabled_gate.clone(),
                    },
                )
                .build_blocking()
            {
                Ok(connection) => connection,
                Err(e) => {
                    tracing::warn!("the system tray is unavailable: {e:#}");
                    let _ = worker_events.send(Message::Items(Vec::new()));
                    return;
                }
            };

            // Signals from every tray item on the bus, on one match rule rather
            // than a subscription per item: an item that changes its icon does
            // not send it, it says that it changed, and the answer is the same
            // refresh whichever item and whichever signal it was.
            {
                let items = items.clone();
                let pending = pending.items.clone();
                if let Err(e) = pump_signals(
                    connection.clone(),
                    worker_commands.clone(),
                    Feed::Items,
                    move |message, commands| {
                        let header = message.header();
                        let (Some(sender), Some(path)) = (header.sender(), header.path()) else {
                            return;
                        };
                        // Only registered items are worth a fetch, and that
                        // keeps the pending map bounded by the same cap the
                        // registry has rather than by whatever paths a peer
                        // feels like putting on the wire. Match by unique
                        // `owner` and `path` because D-Bus signals always carry
                        // the sender's unique name even for items registered
                        // under a well-known bus name.
                        let keys = items
                            .lock()
                            .map(|items| {
                                matching_signal_keys(&items, sender.as_str(), path.as_str())
                            })
                            .unwrap_or_default();
                        for key in keys {
                            queue_item_change(&pending, commands, key, false);
                        }
                    },
                ) {
                    tracing::warn!("the system tray: could not follow tray items: {e:#}");
                }
            }

            // And the only notice an application that dies gives.
            {
                let registry_items = items.clone();
                let pump_items = items.clone();
                if let Err(e) = pump_signals(
                    connection.clone(),
                    worker_commands.clone(),
                    Feed::Owners,
                    move |message, commands| {
                        let Ok((name, _old, new)) =
                            message.body().deserialize::<(String, String, String)>()
                        else {
                            return;
                        };
                        // An empty new owner is the name being given up, which
                        // for a unique name means the process is gone. A
                        // non-empty one is a transfer: the name an item
                        // registered under has a new connection behind it, so
                        // signal matching follows the new unique name instead
                        // of the row being dropped or left pointing at the
                        // dead owner.
                        if !new.is_empty() {
                            if let Ok(mut items) = pump_items.lock() {
                                transfer_owner(&mut items, &name, &new);
                            }
                            return;
                        }
                        // Only a name an item was actually registered under is
                        // worth a command: a peer that opens and closes
                        // connections in a loop otherwise puts one `NameLost`
                        // in the worker's channel per connection for as long
                        // as it cares to.
                        let known = pump_items
                            .lock()
                            .map(|items| items.iter().any(|item| item.service() == name.as_str()))
                            .unwrap_or(false);
                        if known {
                            let _ = commands.send(Command::NameLost(name));
                        }
                    },
                ) {
                    tracing::warn!("the system tray: could not follow the bus: {e:#}");
                    // Without this feed a death is never noticed: the item
                    // stays in the registry and on the bar for the whole
                    // session, answering nothing. Sweep what the bus can
                    // already say is gone — no owner for its name — rather
                    // than leaving the corpses to the user to spot.
                    for gone in sweep_orphans(&connection, &registry_items) {
                        let _ = worker_commands.send(Command::NameLost(gone));
                    }
                }
            }

            // And a menu whose layout changed under the shell. Without this
            // an open menu goes stale until it is reopened — the application
            // has said the rows are different and nobody is listening. The
            // match is on the menu interface alone, with no sender filter:
            // which menu changed is answered by the worker, which alone knows
            // which menus are open, and a signal from a menu that is not open
            // costs a key build and a miss.
            {
                let pending_layouts = pending.layouts.clone();
                if let Err(e) = pump_signals(
                    connection.clone(),
                    worker_commands.clone(),
                    Feed::Menus,
                    move |message, commands| {
                        let header = message.header();
                        let (Some(sender), Some(menu_path)) = (header.sender(), header.path())
                        else {
                            return;
                        };
                        // The path this signal carries is the menu object's,
                        // not the item's, and the sender is the item's unique
                        // name — which for a well-known-name registration is
                        // not the name the item was registered under. Neither
                        // half alone names the item, so both travel as
                        // separate typed fields and the worker resolves them
                        // against its registry and open menus. The pair is
                        // coalesced here: a menu firing a burst is one
                        // queued re-fetch, not one command per signal.
                        queue_layout_update(
                            &pending_layouts,
                            commands,
                            sender.as_str().to_owned(),
                            menu_path.as_str().to_owned(),
                        );
                    },
                ) {
                    tracing::warn!("the system tray: could not follow menu layouts: {e:#}");
                }
            }

            Worker::new(
                connection,
                worker_events,
                items,
                pending,
                session_compositor,
                enabled_gate,
            )
            .run(&inbox);
        });

    if spawned.is_err() {
        tracing::warn!("the system tray: the worker could not start");
        let _ = events.send(Message::Items(Vec::new()));
    }
    commands
}

/// Ask the bus which registered names it cannot find an owner for.
///
/// Called when the `NameOwnerChanged` feed could not be started, which is
/// the only notice an application that dies gives: without a sweep the dead
/// items stay in `RegisteredStatusNotifierItems` and — through the worker's
/// `drop_owner`, which this feeds — on the bar, for the whole session. A
/// name the bus cannot answer for at all (its proxy could not be built) is
/// left alone: only an ownerless answer counts as gone, because pruning on a
/// guess is how live items get lost. The names found ownerless are returned
/// for the caller — which holds the commands sender — to queue as
/// `NameLost`, so the registry and the bar are pruned by the one rule
/// `NameLost` already uses.
fn sweep_orphans(
    connection: &crate::dbus::sync::Connection,
    items: &std::sync::Arc<std::sync::Mutex<Vec<RegisteredItem>>>,
) -> Vec<String> {
    let Ok(bus) = crate::dbus::sync::bus_proxy(connection) else {
        return Vec::new();
    };
    let names: Vec<String> = {
        let Ok(items) = items.lock() else {
            return Vec::new();
        };
        items
            .iter()
            .map(|item| item.service().to_owned())
            .collect::<Vec<_>>()
    };
    let mut gone = Vec::new();
    for name in names {
        // Under the same deadline as every other call on the bus: this
        // runs on the startup thread before the worker exists, and a bus
        // that answers slowly must not hold the tray's start — let alone
        // the names it then claims — hostage to one dead item per name.
        // A deadline expiry is not an ownerless answer, so it is left
        // alone like a proxy that could not be built.
        let bus = bus.clone();
        let asked_name = name.clone();
        let asked = with_deadline(move || {
            let Ok(bus_name) = zbus::names::BusName::try_from(asked_name.as_str()) else {
                return None;
            };
            crate::dbus::sync::DBusProxyExt::get_name_owner(&bus, bus_name).ok()
        });
        match asked {
            Deadline::Answered(Some(_)) => {}
            Deadline::Answered(None) => gone.push(name),
            // Neither an expiry nor a thread this process could not start is
            // an ownerless answer, so both leave the item alone.
            Deadline::Expired | Deadline::Unspawned(_) => {}
        }
    }
    gone
}

/// The object on the bus. Every method here is answered on zbus's executor,
/// and none of them does anything but record or forward.
struct Watcher {
    commands: mpsc::Sender<Command>,
    /// What `RegisteredStatusNotifierItems` answers with. Kept here rather
    /// than read back from the worker because it is a property an application
    /// may ask for at any moment, and the worker may be waiting on one that
    /// has stopped answering. Shared with the worker — one list, not two — so
    /// that a name the worker watches die is pruned from it instead of being
    /// reported until the session ends.
    items: std::sync::Arc<std::sync::Mutex<Vec<RegisteredItem>>>,
    /// One queued `Register` per key, shared with the worker so a repeat
    /// registration while one is already waiting coalesces instead of queueing
    /// another full fetch.
    registers: PendingRegisters,
    /// The shared enabled gate: a registration is only recorded while the
    /// tray is on. See [`EnabledGate`].
    enabled: EnabledGate,
}

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl Watcher {
    /// An application announcing itself.
    ///
    /// The argument is either a bus name — in which case the item is at the
    /// well-known path — or an object path, in which case the item belongs to
    /// whoever sent the message. Both forms are in use: Qt sends the name,
    /// Ayatana's library sends the path, and an implementation that handles
    /// only one of them has a tray that works for half the desktop.
    async fn register_status_notifier_item(
        &self,
        service: String,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(signal_emitter)] emitter: zbus::object_server::SignalEmitter<'_>,
    ) {
        let sender = header.sender().map(|s| s.to_string()).unwrap_or_default();
        // Admission only while enabled, judged before anything is recorded:
        // the watcher is served before the worker processes `Enable`, and a
        // registration recorded in that window would race the worker's
        // disabled arm and strand the item in the registry with no entry.
        // Refused here means refused without recording, mimicking a tray
        // that is not there yet at all.
        if !self.enabled.load(std::sync::atomic::Ordering::SeqCst) {
            tracing::debug!("tray: refusing {sender}'s registration while disabled");
            return;
        }
        let key = if service.starts_with('/') {
            // The path form names an object the sender owns, so the argument
            // has to be an object path rather than any string starting with a
            // slash, and it has to be bounded before it becomes a registry row
            // and a row in every snapshot.
            let Some(registration) = path_registration(&sender, &service) else {
                tracing::debug!("tray: refusing a registration with an invalid object path");
                return;
            };
            registration
        } else {
            // A bus name, which the sender has to actually own. Without this
            // any session client could register another application's name —
            // or invent names that are never released — and fill the tray,
            // and the shell, with rows that never go away.
            // Awaited rather than blocked on: this is a method zbus is
            // dispatching, and the connection it asks only makes progress on
            // the thread that would be waiting. Bounded rather than
            // open-ended, all the same: an owner that answers inside
            // [`ITEM_TIMEOUT`] settles the registration, and one that does
            // not is refused exactly as a wrong owner is — a wedged bus
            // must not park a registration (or the dispatch behind it)
            // for as long as the connection's own timeout is.
            let Ok(proxy) = zbus::fdo::DBusProxy::new(emitter.connection()).await else {
                return;
            };
            let Ok(name) = zbus::names::BusName::try_from(service.as_str()) else {
                return;
            };
            match bounded_await(ITEM_TIMEOUT, proxy.get_name_owner(name)).await {
                Some(Ok(owner)) if owner.as_str() == sender => {}
                _ => {
                    tracing::debug!("tray: {service} is not owned by {sender}");
                    return;
                }
            }
            ItemKey::new(&service, DEFAULT_PATH)
        };
        if key.service.is_empty() {
            return;
        }

        let admission = match self.items.lock() {
            Ok(mut items) => admit(&mut items, &key, &sender),
            // A poisoned registry cannot answer `RegisteredStatusNotifierItems`
            // honestly; refusing the registration is the safe side of that.
            Err(_) => return,
        };
        match admission {
            // Both the first registration and a re-registration go through
            // `Register`, the full fetch: for a known item the worker
            // refreshes (forced, so an unresponsive item gets its second
            // chance), and for one recorded without an entry — the race
            // where the first `Register` was dropped while disabled — it
            // creates the missing entry instead of stranding the item on a
            // refresh that has nothing to refresh.
            //
            // A repeat coalesces when its key already has a `Register`
            // queued: an item calling this in a loop keeps at most one
            // command in flight rather than filling the worker channel.
            Admission::Added => {
                queue_register(&self.registers, &self.commands, key.clone(), false);
            }
            Admission::Known => {
                queue_register(&self.registers, &self.commands, key.clone(), true);
            }
            Admission::OwnerFull => {
                // Not an error on the peer's part that anything here can fix,
                // and not a reason to close the tray to anyone else either:
                // the connection keeps what it holds and the next one is
                // still admitted.
                tracing::warn!(
                    "tray: refusing {key}: {sender} already holds {MAX_ITEMS_PER_OWNER} items"
                );
                return;
            }
            Admission::Full => {
                tracing::warn!("tray: refusing {key}: {MAX_ITEMS} items is the ceiling");
                return;
            }
        }
        let exposed = key.exposed();
        let _ = Self::status_notifier_item_registered(&emitter, &exposed).await;
    }

    /// A host announcing itself. This compositor is the only host it needs,
    /// but the call is part of the interface and a program that gets an error
    /// from it may decide there is no tray at all.
    async fn register_status_notifier_host(
        &self,
        _service: String,
        #[zbus(signal_emitter)] emitter: zbus::object_server::SignalEmitter<'_>,
    ) {
        let _ = Self::status_notifier_host_registered(&emitter).await;
    }

    #[zbus(property)]
    fn registered_status_notifier_items(&self) -> Vec<String> {
        self.items
            .lock()
            .map(|items| items.iter().map(|item| item.key.exposed()).collect())
            .unwrap_or_default()
    }

    /// Always true while this is serving: the compositor draws the tray, so a
    /// host exists by construction. An item that reads false here draws a
    /// window of its own instead.
    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        0
    }

    #[zbus(signal)]
    async fn status_notifier_item_registered(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_item_unregistered(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_host_registered(
        emitter: &zbus::object_server::SignalEmitter<'_>,
    ) -> zbus::Result<()>;
}

/// One tray item, as the worker tracks it.
struct Entry {
    /// The typed identity of the item: the name it registered under and
    /// the path it published at. The exposed spelling in `item.id` is
    /// derived from this at the shell boundary.
    key: ItemKey,
    /// The `com.canonical.dbusmenu` object this item points at, where it has
    /// one that answered a layout. `None` for an item with no menu, and for
    /// one whose menu could not be read — both mean the same thing here:
    /// asking for the menu is the application's job.
    menu: Option<String>,
    /// Whether the item has stopped answering outright. A property that is
    /// merely missing is ordinary — items in the wild leave out half the
    /// specification — but a fetch that ran past [`ITEM_TIMEOUT`] means the
    /// application behind it is wedged, and asking it again on every signal
    /// would be paying its timeout over and over. It keeps whatever it last
    /// published until it speaks (`Register`) or dies (`NameLost`).
    unresponsive: bool,
    /// When this item was last refreshed by signal, for [`MIN_REFRESH_INTERVAL`].
    /// `None` until the first successful refresh, which is what lets a new
    /// item be read on its first signal however soon it arrives.
    last_refresh: Option<std::time::Instant>,
    item: TrayItem,
}

/// What one item said about itself, in its own words.
///
/// The raw answers, before the desktop resolves icons and picks defaults.
/// Kept as a value rather than applied in place so that the fetching of it can
/// happen somewhere with a deadline: nothing here touches worker state.
///
/// The pixmaps the one `GetAll` delivered are carried here rather than dropped:
/// a pixmap is only ever the fallback for a name that resolves to nothing, and
/// re-reading it then costs a second deadline thread and a second timeout for
/// the items least able to answer either. They stay as the variants they
/// arrived as — converting them is what [`pixmap_url`] does, and only once a
/// name has actually failed — so a refresh whose name resolves pays no copy of
/// either pixmap beyond what the answer already brought. See [`fetched_from`]
/// and [`Worker::icon_for`]. An over-cap list is not carried at all:
/// [`fetched_from`] decides the caps off the borrow and only clones a variant
/// that is within them, so a hostile property costs its deserialisation —
/// already paid by the bus — and no second copy on top.
struct Fetched {
    status: String,
    title: String,
    theme_path: String,
    icon_name: String,
    /// The plain icon *name* of an item in attention, which is what it falls
    /// back to when it publishes no attention icon of its own. Empty when it
    /// is not in attention at all.
    plain_icon_name: String,
    /// The tooltip's text, read off the variant in [`fetched_from`] and
    /// truncated there. The variant itself is never carried: between its two
    /// text fields sits a pixmap array nothing reads, and cloning the variant
    /// to store it would copy that array — app-controlled, unbounded — for
    /// text [`tooltip`] reads off a borrow.
    tooltip: String,
    is_menu: bool,
    menu: Option<String>,
    /// `IconPixmap` as the `GetAll` delivered it, for the fallback in
    /// [`Worker::icon_for`]. `None` where the item published none.
    icon_pixmap: Option<zbus::OwnedVariant>,
    /// `AttentionIconPixmap` likewise, for an item in attention.
    attention_icon_pixmap: Option<zbus::OwnedVariant>,
}

/// What one attempt to read an item's properties came back with.
///
/// Only [`Self::TimedOut`] is the item's own failure, and only it says the
/// application behind it has stopped answering the bus. A `GetAll` the item
/// answered with an error, a proxy this process could not even build, and a
/// read no deadline thread could be started for, all leave the question open:
/// the item keeps what it published and the next signal asks again. Freezing
/// it for the rest of the session is reserved for the case that actually means
/// it is wedged.
enum Answer {
    /// It answered with its whole property set.
    Published(Box<Fetched>),
    /// It answered the bus, with an error.
    Refused(String),
    /// Nothing was asked: the proxy could not be built, or no deadline thread
    /// could be started for the read.
    Unasked,
    /// It did not answer within [`ITEM_TIMEOUT`].
    TimedOut,
}

impl Answer {
    /// Whether this answer means the item has stopped answering the bus.
    fn wedged(&self) -> bool {
        matches!(self, Self::TimedOut)
    }
}

/// Run one piece of item I/O on a throwaway thread, and wait with a stopwatch.
///
/// zbus's blocking calls take no deadline, so the deadline is taken around
/// them — see [`crate::dbus_util::with_deadline`], which is this and which the
/// tray shares with the other bus services.
fn with_deadline<T: Send + 'static>(io: impl FnOnce() -> T + Send + 'static) -> Deadline<T> {
    crate::dbus_util::with_deadline(ITEM_TIMEOUT, "tray-item", io)
}

/// [`with_deadline`]'s async twin, for the one call made from zbus's own
/// executor: the watcher's ownership check. Blocking that thread on a
/// sync deadline would wait for a connection only that executor makes
/// progress on, so the deadline is taken around the future instead — the
/// shared timer wakes the poll at `timeout`, and an answer that arrives
/// after it is an answer not received, exactly as in [`with_deadline`].
/// The future is dropped at the deadline; the call it had in flight is
/// collected by the connection's own method timeout, as in
/// `crate::dbus_util::with_deadline`.
async fn bounded_await<Fut>(timeout: std::time::Duration, fut: Fut) -> Option<Fut::Output>
where
    Fut: std::future::Future,
{
    let mut fut = Box::pin(fut);
    let deadline = std::time::Instant::now() + timeout;
    let mut guard = DeadlineGuard {
        slot: std::sync::Arc::new(std::sync::Mutex::new(None)),
        timer: None,
        entry: None,
    };
    let mut fallback_spawned = false;
    std::future::poll_fn(|cx| {
        if let std::task::Poll::Ready(value) = fut.as_mut().poll(cx) {
            guard.cancel();
            return std::task::Poll::Ready(Some(value));
        }
        if std::time::Instant::now() >= deadline {
            guard.cancel();
            return std::task::Poll::Ready(None);
        }
        // The waker is refreshed on every poll so a task moved between
        // executors still wakes on the right one.
        *crate::dbus_util::lock_unpoisoned(&guard.slot) = Some(cx.waker().clone());
        if guard.entry.is_none() && !fallback_spawned {
            if let Some(timer) = deadline_timer() {
                let key = {
                    let mut wheel = crate::dbus_util::lock_unpoisoned(&timer.wheel);
                    wheel.next_id = wheel.next_id.wrapping_add(1);
                    let key = (deadline, wheel.next_id);
                    wheel.entries.insert(key, guard.slot.clone());
                    key
                };
                timer.wake.notify_one();
                guard.timer = Some(timer);
                guard.entry = Some(key);
            } else {
                // No timer thread could be started (thread exhaustion). Keep
                // the old per-call fallback so the await is still bounded;
                // only this failure path leaves a sleeping thread behind.
                fallback_spawned = true;
                let slot = guard.slot.clone();
                let _ = std::thread::Builder::new()
                    .name("tray-item-deadline".to_owned())
                    .spawn(move || {
                        std::thread::sleep(timeout);
                        if let Some(wake) = crate::dbus_util::lock_unpoisoned(&slot).take() {
                            wake.wake();
                        }
                    });
            }
        }
        std::task::Poll::Pending
    })
    .await
}

/// One pending deadline's wake slot: the shared timer takes the waker at the
/// deadline, and a settled future removes its entry before the timer sees it.
type DeadlineSlot = std::sync::Arc<std::sync::Mutex<Option<std::task::Waker>>>;

/// The entries the shared deadline timer waits on, keyed by `(deadline, id)` so
/// two awaits at the same instant stay apart.
struct DeadlineWheel {
    entries: BTreeMap<(std::time::Instant, u64), DeadlineSlot>,
    next_id: u64,
}

/// The process-wide timer behind [`bounded_await`].
struct DeadlineTimer {
    wheel: std::sync::Mutex<DeadlineWheel>,
    wake: std::sync::Condvar,
}

/// The one timer thread every [`bounded_await`] shares.
///
/// A thread per call slept the full [`ITEM_TIMEOUT`] even when the answer came
/// back in microseconds, so a registration loop accumulated sleeping threads.
/// Here a fast reply cancels its entry before the timer reaches it, and this
/// thread only wakes when the earliest remaining deadline is due.
fn deadline_timer() -> Option<&'static std::sync::Arc<DeadlineTimer>> {
    static TIMER: std::sync::OnceLock<Option<std::sync::Arc<DeadlineTimer>>> =
        std::sync::OnceLock::new();
    TIMER
        .get_or_init(|| {
            let timer = std::sync::Arc::new(DeadlineTimer {
                wheel: std::sync::Mutex::new(DeadlineWheel {
                    entries: BTreeMap::new(),
                    next_id: 0,
                }),
                wake: std::sync::Condvar::new(),
            });
            let running = timer.clone();
            std::thread::Builder::new()
                .name("tray-deadline".to_owned())
                .spawn(move || deadline_loop(running))
                .ok()
                .map(|_| timer)
        })
        .as_ref()
}

/// Wait on the earliest entry until it falls due, then take its waker and wake
/// it. The lock is dropped before waking so a woken future can cancel or arm
/// its next deadline without contending with the timer.
fn deadline_loop(timer: std::sync::Arc<DeadlineTimer>) {
    let mut wheel = crate::dbus_util::lock_unpoisoned(&timer.wheel);
    loop {
        let now = std::time::Instant::now();
        let mut due: Vec<DeadlineSlot> = Vec::new();
        while let Some((&(at, _), _)) = wheel.entries.iter().next() {
            if at > now {
                break;
            }
            let (_, slot) = wheel
                .entries
                .pop_first()
                .expect("the deadline entry just seen");
            due.push(slot);
        }
        if !due.is_empty() {
            drop(wheel);
            for slot in due {
                if let Some(wake) = crate::dbus_util::lock_unpoisoned(&slot).take() {
                    wake.wake();
                }
            }
            wheel = crate::dbus_util::lock_unpoisoned(&timer.wheel);
            continue;
        }
        match wheel.entries.iter().next().map(|(&(at, _), _)| at) {
            Some(at) => {
                let wait = at.saturating_duration_since(now);
                let (guard, _) = timer
                    .wake
                    .wait_timeout(wheel, wait)
                    .unwrap_or_else(|e| e.into_inner());
                wheel = guard;
            }
            None => {
                wheel = timer.wake.wait(wheel).unwrap_or_else(|e| e.into_inner());
            }
        }
    }
}

/// The deadline entry one [`bounded_await`] call owns.
///
/// Dropping the guard removes the entry: a future that settles quickly — or a
/// call whose own future is dropped at an await point — leaves nothing on the
/// wheel for the timer to wake later.
struct DeadlineGuard {
    slot: DeadlineSlot,
    timer: Option<&'static std::sync::Arc<DeadlineTimer>>,
    entry: Option<(std::time::Instant, u64)>,
}

impl DeadlineGuard {
    fn cancel(&mut self) {
        if let (Some(timer), Some(key)) = (self.timer, self.entry.take()) {
            crate::dbus_util::lock_unpoisoned(&timer.wheel)
                .entries
                .remove(&key);
        }
    }
}

impl Drop for DeadlineGuard {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Say, once, that an item stopped answering.
///
/// This is the one way an item runs past its deadline — a whole
/// [`Worker::fetch`] that never answered, or a menu build the same — and
/// it reads the same wherever it is said: the item keeps what it
/// published last and is not asked again until it registers anew.
fn note_unresponsive(key: &str) {
    tracing::warn!("tray item {key} stopped answering; leaving it be until it registers again");
}

/// Read one `GetAll` answer into the fields the tray draws from.
///
/// Everything is optional: a property the item did not publish is a property
/// it does not have, which is what a `Get` that answered an error used to
/// mean. The icon choice still follows the status — the attention one when
/// there is attention, the plain one otherwise, and the plain one kept
/// alongside it as the fallback only in the attention case.
///
/// Both pixmaps are carried out of the answer as the variants they arrived
/// as. `GetAll` has no way to ask for a subset of an item's properties, so
/// both `IconPixmap` and `AttentionIconPixmap` arrive and are deserialised
/// with the rest of the answer — that is the price of the one round trip, and
/// it is paid here. What this refuses to do is copy them: converting either is
/// [`pixmap_url`]'s work, done in [`Worker::icon_for`] only once every name
/// before it has failed, so a refresh whose name resolves never pays for a
/// conversion it does not draw with. Carrying them at all is what spares the
/// fallback the second deadline read it used to make for the pixmap the
/// answer had just thrown away.
fn fetched_from(values: &HashMap<String, zbus::OwnedVariant>) -> Fetched {
    let text = |name: &str| -> String {
        values
            .get(name)
            .and_then(|value| String::try_from(value.clone()).ok())
            .unwrap_or_default()
    };

    let status = match text("Status").to_lowercase().as_str() {
        "passive" => "passive".to_owned(),
        "needsattention" | "needs-attention" => "needs-attention".to_owned(),
        // Anything else, including an item that publishes no status at all,
        // is shown. An icon nobody asked to hide is better than a program
        // with no way to be reached.
        _ => "active".to_owned(),
    };
    let attention = status == "needs-attention";

    // `Id` is where an item with no `Title` falls back to, so both are capped
    // here, before either is stored or broadcast.
    let title = {
        let title = truncate(&text("Title"), MAX_TITLE, "tray title/Id");
        if title.is_empty() {
            truncate(&text("Id"), MAX_TITLE, "tray title/Id")
        } else {
            title
        }
    };

    // Where the item keeps its menu, if it keeps one here at all. The
    // property is an object path and "/" is what an item with no menu
    // publishes — a valid path pointing at nothing, which every toolkit sends
    // rather than leaving the property out.
    let menu = values
        .get("Menu")
        .and_then(|value| zbus::OwnedObjectPath::try_from(value.clone()).ok())
        .map(|path| path.as_str().to_owned())
        .filter(|path| path != "/");

    // Which icon is wanted depends on the status: the attention one when
    // there is attention, the plain one otherwise. The plain name is kept
    // *as well* only for an item in attention, where it is the fallback.
    let (icon_name, plain_icon_name) = if attention {
        (text("AttentionIconName"), text("IconName"))
    } else {
        (text("IconName"), String::new())
    };

    // Both pixmaps are carried out of the answer as
    // the variants they arrived as, but only within the caps. The caps are
    // decided off a borrow — the list's own length and each pixmap's `ay`
    // length — before anything is cloned into the `Fetched`, so an oversized
    // property is refused without the copy the caps exist to refuse; the
    // clone that does happen is of a payload already known to be bounded.
    // The tooltip is not carried as a variant at all, for the same reason:
    // only its text is drawn, read off a borrow by [`tooltip`].
    let capped_pixmap = |name: &str| -> Option<zbus::OwnedVariant> {
        values
            .get(name)
            .filter(|value| pixmap_list_within_caps(value))
            .cloned()
    };

    Fetched {
        status,
        title,
        theme_path: text("IconThemePath"),
        icon_name,
        plain_icon_name,
        tooltip: values.get("ToolTip").map(tooltip).unwrap_or_default(),
        is_menu: values
            .get("ItemIsMenu")
            .and_then(|value| bool::try_from(value.clone()).ok())
            .unwrap_or(false),
        menu,
        icon_pixmap: capped_pixmap("IconPixmap"),
        attention_icon_pixmap: capped_pixmap("AttentionIconPixmap"),
    }
}

/// One menu the shell has open: where it came from, the row the keyboard is
/// on, and the submenus that have been opened inside it.
///
/// The shell draws and steers the menu — it holds the rows and it has the
/// arrow keys — but `com.canonical.dbusmenu` asks the *host* to tell the
/// application what happened to it, and this is the host. What the shell
/// reports is therefore bookkeeping here: which row the highlight is on and
/// which submenus are open, so that every event names a row the application
/// knows and a menu that goes away closes every level it left open.
struct OpenMenu {
    /// The tray item the menu belongs to, as `tray.update` names it.
    id: String,
    /// The item's bus name and the `com.canonical.dbusmenu` object path, so
    /// that every event goes straight back to the application that published
    /// the menu.
    service: String,
    path: String,
    /// The row the keyboard last said it was on, where it said one.
    ///
    /// Only a move that changes it is passed on: a `hovered` event for every
    /// keypress that did not move would be noise for an application that
    /// shows help for the row under the pointer.
    highlight: Option<i32>,
    /// The rows whose submenus are open, outermost first.
    ///
    /// Tracked because a menu that is taken down owes the application a
    /// `closed` for every submenu it left open, and the shell's Escape closes
    /// the whole menu rather than one level of it.
    levels: Vec<i32>,
    /// Where the menu was opened from, so a layout change can be drawn in
    /// the same place without the shell having to be told where to put it.
    /// `0` until [`OpenMenu::at`] has had a position — a menu opened without
    /// one (a test fixture) simply redraws where it already is.
    x: i32,
    y: i32,
}

/// Where a menu's `Event` calls go.
///
/// The real one is a `com.canonical.dbusmenu` proxy; the tests' one records
/// what it was told. Split out so the bookkeeping can be exercised without a
/// bus, which is the only way to test what a key press tells an application.
trait MenuSink {
    fn event(&self, id: i32, name: &str);
}

impl OpenMenu {
    /// A menu with no recorded position, for the tests' fixtures. Production
    /// opens go through [`OpenMenu::at`], which knows where the menu was
    /// opened from so a layout change can redraw it there.
    #[cfg(test)]
    fn new(id: &str, service: String, path: String) -> Self {
        Self::at(id, service, path, 0, 0)
    }

    fn at(id: &str, service: String, path: String, x: i32, y: i32) -> Self {
        Self {
            id: id.to_owned(),
            service,
            path,
            highlight: None,
            levels: Vec::new(),
            x,
            y,
        }
    }

    /// What one key press means to the application, sent to `sink`.
    ///
    /// `key` is the shell's own name for what the keyboard did, and `item` is
    /// the row it happened to — the shell knows which one, because the menu it
    /// drew is the menu it steered. Returns true when the menu is over.
    fn key(&mut self, key: &str, item: Option<i32>, sink: &dyn MenuSink) -> bool {
        match key {
            // A move. Only the row the keyboard landed on matters, and the
            // application may want to say something about it.
            "up" | "down" | "hover" => {
                let Some(row) = item else { return false };
                if self.highlight != Some(row) {
                    self.highlight = Some(row);
                    sink.event(row, "hovered");
                }
                false
            }
            // A submenu opened on this row. Remembered so that the closes the
            // menu owes come back out in the order they went in.
            "right" | "open" => {
                let Some(row) = item else { return false };
                if !self.levels.contains(&row) {
                    self.levels.push(row);
                }
                sink.event(row, "opened");
                false
            }
            // A submenu closed. The shell can close one this never saw open —
            // a menu it rebuilt — so the event is sent regardless, and the
            // record is reconciled.
            "left" | "close" => {
                let Some(row) = item else { return false };
                self.levels.retain(|level| *level != row);
                sink.event(row, "closed");
                false
            }
            // A row was chosen. `tray.menu.click` is the shell's usual path
            // here; this is the same thing sent by a client driving the menu
            // over the control socket.
            "enter" | "clicked" => {
                if let Some(row) = item {
                    self.highlight = Some(row);
                    sink.event(row, "clicked");
                }
                true
            }
            // Escape: out of the menu, which is what the shell's own key
            // does, and every open level is told on the way out.
            "escape" => {
                self.close_levels(sink);
                true
            }
            // An unknown key is not a fault: a newer shell may send one, and
            // the pointer still works.
            _ => false,
        }
    }

    /// Tell the application that every submenu this menu left open is closed.
    ///
    /// Innermost first, the way they were opened, and before the root's own
    /// `closed`: an application that tracks its menus by hand is walked back
    /// out rather than told the whole thing vanished at once.
    fn close_levels(&mut self, sink: &dyn MenuSink) {
        while let Some(row) = self.levels.pop() {
            sink.event(row, "closed");
        }
        self.highlight = None;
    }
}

/// The thread that owns the item list and does every call an item answers.
struct Worker {
    connection: crate::dbus::sync::Connection,
    events: smithay::reexports::calloop::channel::Sender<Message>,
    entries: Vec<Entry>,
    /// The watcher's half of the registry, shared so that a name the worker
    /// watches die can be taken out of `RegisteredStatusNotifierItems` the
    /// moment it dies, rather than reported to the end of the session.
    registry: std::sync::Arc<std::sync::Mutex<Vec<RegisteredItem>>>,
    /// One queued change per item key, shared with the signal feed. Taken out
    /// when the command is handled so a later change queues again.
    pending: PendingItems,
    /// One queued `Register` per key, shared with the watcher. Taken out when
    /// the worker handles the command so a repeat that arrives while the fetch
    /// is running queues one more and the rest coalesce behind it.
    pending_registers: PendingRegisters,
    /// One queued `LayoutUpdated` per `(sender, menu_path)`, shared with the
    /// menu signal feed. Taken out when the command is handled.
    pending_layouts: PendingLayouts,
    /// Icon names already resolved to a data URL, because resolving one walks
    /// the icon theme directories and an item that says its icon changed
    /// usually means its *status* changed and the icon with it — between two
    /// names, back and forth, for as long as the application runs.
    icons: HashMap<IconCacheKey, String>,
    /// The sum of the data URLs in `icons`, so the byte cap does not have to
    /// be recomputed by walking the cache on every insert.
    icon_bytes: usize,
    /// Where an icon name resolved, keyed by the strings that named it.
    ///
    /// The map above is keyed by where the file is, so it can only be
    /// consulted after the walk that finds the file — which is the walk the
    /// cache exists to avoid. This one is consulted first: the name, theme
    /// path and theme that were asked for, mapped to the cache key of the
    /// file they resolved to. A hit there skips the walk entirely and goes
    /// straight to the resolved file's URL, once that file has been re-checked
    /// against the key (`revalidate`) — the name is what the item asked for,
    /// not a promise that the file behind it still holds the same bytes.
    /// Cleared with `icons` whenever the theme changes, which is the only
    /// thing that can make a name resolve elsewhere without an item having to
    /// say so.
    names: HashMap<IconNameKey, IconCacheKey>,
    theme: String,
    /// Whether the names are currently held.
    enabled: bool,
    /// The watcher's half of [`Self::enabled`]: opened in `claim`, closed
    /// in `release`, so a registration is only recorded while the tray is
    /// on. See [`EnabledGate`].
    enabled_gate: EnabledGate,
    /// The emitter for watcher signals on this connection, owned so the
    /// worker can announce unregistrations it initiates itself (an owner
    /// dying, the tray being released) — the genuine article, bound to
    /// this connection and the watcher's path, not a stand-in.
    watcher_emitter: zbus::object_server::SignalEmitter<'static>,
    /// Whether this compositor is the session's own, and so may hold the
    /// wide names at all. See `crate::dbus::may_claim`.
    session_compositor: bool,
    /// The menus the shell has open, each with the rows it was handed and the
    /// row the keyboard is on.
    ///
    /// The dbusmenu specification asks for an `Event` with `"closed"` when a
    /// menu goes away, and the shell normally sends one — but a shell that
    /// dies or reloads mid-menu never does, and an application never told
    /// serves the stale menu all session. What is open is tracked so that
    /// every way a menu can end without the shell saying so — the tray being
    /// disabled, the application dying, a fresh menu replacing the old one —
    /// still tells it. It is also where the keyboard lives: the rows are the
    /// application's, and Enter has to name one of them.
    open_menus: Vec<OpenMenu>,
}

impl Worker {
    fn new(
        connection: crate::dbus::sync::Connection,
        events: smithay::reexports::calloop::channel::Sender<Message>,
        registry: std::sync::Arc<std::sync::Mutex<Vec<RegisteredItem>>>,
        pending: PendingSets,
        session_compositor: bool,
        enabled_gate: EnabledGate,
    ) -> Self {
        // `WATCHER_PATH` is a constant valid object path, so this cannot
        // fail; the emitter is purely local — no round trip is made here.
        let watcher_emitter = zbus::object_server::SignalEmitter::new(&connection, WATCHER_PATH)
            .expect("the watcher path is a valid object path");
        Self {
            connection,
            events,
            entries: Vec::new(),
            registry,
            pending: pending.items,
            pending_registers: pending.registers,
            pending_layouts: pending.layouts,
            icons: HashMap::new(),
            icon_bytes: 0,
            names: HashMap::new(),
            // What the configuration has not overridden. hicolor is searched
            // in either case; this is the theme searched before it.
            theme: "hicolor".to_owned(),
            enabled: false,
            enabled_gate,
            watcher_emitter: watcher_emitter.to_owned(),
            session_compositor,
            open_menus: Vec::new(),
        }
    }

    fn run(mut self, inbox: &mpsc::Receiver<Command>) {
        // The wait is the coalescing timer: with a deferred refresh
        // outstanding the loop sleeps only until the earliest one falls
        // due, and the expiry flushes it from here — never from a sleep
        // inside a command, which is what used to park every click and
        // menu queued behind one item's throttle remainder. With nothing
        // deferred it blocks on the channel as it always has.
        loop {
            let command = match earliest_pending_due(&self.pending) {
                Some(due) => {
                    match inbox
                        .recv_timeout(due.saturating_duration_since(std::time::Instant::now()))
                    {
                        Ok(command) => command,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            self.flush_due_changes();
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                None => match inbox.recv() {
                    Ok(command) => command,
                    Err(_) => break,
                },
            };
            match command {
                Command::Enable(true) => self.claim(),
                Command::Enable(false) => self.release(),
                Command::IconTheme(theme) => {
                    if theme != self.theme {
                        self.theme = theme;
                        self.clear_icons();
                        for index in 0..self.entries.len() {
                            self.refresh_at(index, false);
                        }
                        self.publish();
                    }
                }
                // Before the disabled arm: the pending slot has to come back
                // out even while the tray is off, or the first signal after it
                // is enabled would be the last one ever queued.
                Command::ItemChanged { key, force } => self.item_changed(&key, force),
                // These two also have to clear their pending bits while the
                // tray is off: a command queued before it was disabled must
                // not leave a key that forever suppresses later ones. The work
                // itself stays gated on `enabled`.
                Command::Register { key } => {
                    let _ = take_pending_register(&self.pending_registers, &key);
                    if self.enabled {
                        self.register(key);
                    }
                }
                Command::LayoutUpdated { sender, menu_path } => {
                    let _ = take_layout_update(&self.pending_layouts, &sender, &menu_path);
                    if self.enabled {
                        self.refresh_open_menu(&sender, &menu_path);
                    }
                }
                // Everything below is a no-op while the tray is off. A
                // registration cannot arrive then — the name is not held — but
                // a signal from an item registered before it was turned off
                // can.
                _ if !self.enabled => {}
                Command::NameLost(name) => self.drop_owner(&name),
                Command::SignalFeedLost { feed } => self.feed_lost(feed),
                Command::Activate { id, button, x, y } => {
                    // What the specification calls the two clicks, plus the
                    // menu. An item that says it *is* a menu gets its menu
                    // from the primary click, which is what the property means
                    // and what every other tray does with it.
                    let Some(entry) = self.index_of(&id).map(|i| &self.entries[i]) else {
                        return_missing(&id);
                        continue;
                    };
                    let wants_menu = button == "menu" || entry.item.is_menu;
                    // A menu this compositor can draw is drawn here; anything
                    // else is the application's own job, which is what
                    // `ContextMenu` asks it to do. The shell asks the same
                    // question for both, because which it is depends on the
                    // toolkit the application was written with and is not
                    // something a desktop should have an opinion about.
                    if wants_menu && entry.menu.is_some() {
                        self.open_menu(&id, x, y);
                        continue;
                    }
                    let method = match button.as_str() {
                        "secondary" => "SecondaryActivate",
                        _ if wants_menu => "ContextMenu",
                        _ => "Activate",
                    };
                    self.call(&id, method, (x, y));
                }
                Command::MenuClick { id, item } => {
                    // `clicked` is the event a chosen row sends, and the
                    // timestamp is the specification's — zero where there is
                    // none to give, which is what a click routed through the
                    // shell has.
                    self.menu_event(&id, item, "clicked");
                    // The pointer chose a row, so this menu is over. The shell
                    // took it down itself — which is why it sent no
                    // `tray.menu.closed` — so what the application is owed is
                    // told from here: the levels the keyboard left open
                    // innermost first, then the root's own `closed`, the same
                    // pair of events Enter sends. A menu that ends without a
                    // `closed` leaves an application serving it until
                    // something else opens one.
                    self.forget_menu(&id);
                }
                Command::MenuKey { id, key, item } => self.menu_key(&id, &key, item),
                Command::MenuClosed { id } => {
                    // Closing is reported against the root, because that is
                    // what was opened, and every submenu still open is closed
                    // before it. Applications rebuild their menu on this: one
                    // that is never told keeps serving a stale one.
                    self.forget_menu(&id);
                }
                Command::Scroll {
                    id,
                    delta,
                    orientation,
                } => {
                    let orientation = if orientation == "horizontal" {
                        "horizontal"
                    } else {
                        "vertical"
                    };
                    self.call(&id, "Scroll", (delta, orientation));
                }
            }
        }
    }

    /// One item changed: a signal, or a forced re-registration behind a
    /// signal already waiting.
    ///
    /// The pending slot is taken out even while the tray is off (the call
    /// site is before the disabled arm), or the first signal after enabling
    /// would be the last one ever queued.
    ///
    /// A forced change for an item with no entry creates the entry — the
    /// belt to the watcher's braces: a re-registration that finds the
    /// registry row but no entry (the first `Register` dropped while
    /// disabled) must not be answered with a refresh of nothing. An
    /// unforced signal for a missing entry still creates nothing: only
    /// registered items queue signals, so a missing entry here is a race
    /// already handled, not a new item.
    fn item_changed(&mut self, key: &ItemKey, force: bool) {
        let force = take_item_force(&self.pending, key, force);
        if !self.enabled {
            return;
        }
        let Some(index) = self.index_of_key(key) else {
            if force {
                self.register(key.clone());
            }
            return;
        };
        // Forced only when a registration said so: a signal from an item is
        // not evidence it has recovered, and an unresponsive one would be
        // re-asked on every signal it fails to send — which is to say,
        // never.
        //
        // Inside [`MIN_REFRESH_INTERVAL`] of the last refresh the fetch is
        // deferred rather than dropped: put back in the pending slot with
        // the instant it falls due, so the last change in the burst is
        // read when the interval passes — one snapshot per burst, not per
        // signal. No command is queued for it and this thread does not
        // wait: the loop's `recv_timeout` until the due instant is the
        // wake-up, and clicks and menus queued meanwhile are handled
        // first. The flush re-checks existence and throttle, exactly as
        // the deferred path used to after its sleep.
        if !force && refresh_throttled(&self.entries[index].last_refresh) {
            if let Some(due) = refresh_due(&self.entries[index].last_refresh) {
                defer_item_change(&self.pending, key, force, due);
            }
        } else {
            self.refresh_at(index, force);
            self.publish();
        }
    }

    /// Flush every deferred refresh whose due instant has arrived — the
    /// timer expiry in [`Self::run`], and the only place a deferred change
    /// is taken without a command arriving for it. Slots come out of the
    /// pending set here whether or not the tray is on: a disabled tray
    /// drains them silently rather than holding a stale change for the
    /// next enabling, and `take_due_changes` has already taken them.
    fn flush_due_changes(&mut self) {
        for (key, change) in take_due_changes(&self.pending, std::time::Instant::now()) {
            self.flush_deferred(&key, change.force);
        }
    }

    /// One deferred change, at its due instant: read the item's last
    /// state, unless it is still throttled — a forced refresh landed
    /// meanwhile and restarted the interval — in which case it defers
    /// again to the new due instant instead of refreshing twice inside
    /// one interval. A missing entry is the race the command path
    /// handles the same way: only a forced change creates it.
    fn flush_deferred(&mut self, key: &ItemKey, force: bool) {
        if !self.enabled {
            return;
        }
        let Some(index) = self.index_of_key(key) else {
            if force {
                self.register(key.clone());
            }
            return;
        };
        if !force && refresh_throttled(&self.entries[index].last_refresh) {
            if let Some(due) = refresh_due(&self.entries[index].last_refresh) {
                defer_item_change(&self.pending, key, force, due);
            }
            return;
        }
        self.refresh_at(index, force);
        self.publish();
    }

    /// Ask for the names, and tell the session a host has appeared.
    ///
    /// Both names, and both matter. Applications look for the watcher; some of
    /// them then check that a host is registered before they will use it, and
    /// the host name is what that check reads. The name carries this process's
    /// id because the specification says a host names itself that way, and
    /// because two hosts on one session must not collide.
    fn claim(&mut self) {
        if self.enabled {
            return;
        }
        // Open the watcher's gate first: from here on a registration is
        // recorded, and its `Register` queues behind this `Enable` in the
        // same inbox, so it is handled with the tray on rather than dropped
        // or refused in the window while the names are being taken.
        self.enabled_gate
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let host = format!("org.kde.StatusNotifierHost-{}", std::process::id());
        for name in [WATCHER_NAME.to_owned(), host] {
            // Only the session's own compositor holds the wide names — see
            // `crate::dbus::may_claim`, the rule this obeys like every other
            // name here.
            if !crate::dbus::may_claim(self.session_compositor) {
                crate::dbus::log_name_skipped(&name);
                continue;
            }
            // The compositor's own flags: it queues for a name and never takes
            // one. A KDE session or a GNOME extension that already draws a
            // tray knows more about that desktop than this does — and when it
            // exits, this gets the name rather than the session losing its
            // tray. See `crate::dbus::name_flags`.
            //
            // Under the deadline like every other bus wait in here: the
            // claim runs on the worker, and a bus daemon slow to answer
            // `RequestName` must not park every click queued behind the
            // enable that asked for it. A claim that outlives the deadline
            // is abandoned to the connection's own method timeout, and
            // logged as the failure it is rather than applied blind.
            let connection = self.connection.clone();
            let asked = name.clone();
            let reply = with_deadline(move || {
                connection.take_name(asked.as_str(), crate::dbus::name_flags())
            });
            match reply {
                Deadline::Answered(reply) => crate::dbus::log_name_reply(&name, reply),
                Deadline::Expired => {
                    tracing::warn!("could not ask for {name}: past {ITEM_TIMEOUT:?}")
                }
                Deadline::Unspawned(error) => {
                    tracing::warn!("could not ask for {name}: no deadline thread: {error}")
                }
            }
        }
        self.enabled = true;
    }

    /// Give the names back, and take the tray off the bar.
    ///
    /// The connection stays open. Its threads are blocked reading from the bus
    /// and cannot be asked to stop; releasing the names is what an application
    /// watching for a tray actually reacts to, and re-claiming them is one
    /// call if the configuration turns it back on.
    fn release(&mut self) {
        if !self.enabled {
            return;
        }
        // Close the watcher's gate, and announce every item going, while
        // the watcher name is still held — an unregistered announced after
        // the name is given back would arrive from this connection's unique
        // name, which nobody watching the watcher is listening for.
        self.enabled_gate
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let dropped: Vec<ItemKey> = self.entries.iter().map(|entry| entry.key.clone()).collect();
        for key in &dropped {
            self.emit_item_unregistered(key);
        }
        let host = format!("org.kde.StatusNotifierHost-{}", std::process::id());
        for name in [WATCHER_NAME.to_owned(), host] {
            let connection = self.connection.clone();
            let asked = name.clone();
            let released = with_deadline(move || connection.drop_name(asked.as_str()));
            match released {
                Deadline::Answered(Ok(_)) => {}
                Deadline::Answered(Err(e)) => {
                    tracing::warn!("could not release {name}: {e}");
                }
                Deadline::Expired => {
                    tracing::warn!("could not release {name}: past {ITEM_TIMEOUT:?}");
                }
                Deadline::Unspawned(error) => {
                    tracing::warn!("could not release {name}: no deadline thread: {error}");
                }
            }
        }
        self.enabled = false;
        // Every open menu belongs to an item that is going, and the shell
        // reload that turned the tray off will never send the `MenuClosed` an
        // application would otherwise wait for. Told while the entries are
        // still here, because the entries are where the menu object's
        // location lives.
        self.close_all_menus();
        self.entries.clear();
        self.clear_icons();
        // The registry goes with them. The names are released, so whatever is
        // on the bus will re-register when the tray comes back; answering
        // `RegisteredStatusNotifierItems` with a list from the previous
        // incarnation is a tray full of ghosts.
        if let Ok(mut items) = self.registry.lock() {
            items.clear();
        }
        // An empty tray rather than a stale one: the shell draws what it was
        // last told, so a tray switched off in the configuration has to be
        // told it is empty or the icons stay on the bar until the shell
        // reloads.
        self.publish();
    }

    /// A signal feed has stopped: what the tray can still be trusted to say.
    ///
    /// The three feeds do not cost the same, so the answer is not the same.
    /// `NameOwnerChanged` is the only notice a dying application gives, and
    /// what replaces it is the same orphan sweep the tray runs when that feed
    /// cannot be started at all — ask the bus which registered names it has no
    /// owner for, and drop those. Everything left is an item the bus is still
    /// serving, so the bar keeps it: a tray that empties itself because one
    /// feed died would take working applets with it.
    ///
    /// The other two are different in kind: one is how an item says it
    /// changed, the other is how an open menu says its rows moved, and neither
    /// has a question to ask in place of the signal. Their absence means the
    /// drawn state can no longer be kept true, so the tray stops drawing it
    /// rather than serving a still picture nobody can update:
    ///
    /// - an item feed that is gone takes the tray with it — the names are
    ///   given back (which is what tells every application somebody who was
    ///   listening is gone) and the bar is told empty, the same way it is when
    ///   the tray is turned off;
    /// - a menu feed that is gone only costs the menus: every open one is
    ///   closed the way a dismissed one is, level by level and then the root,
    ///   and the items stay — they are still exactly what the applications
    ///   published.
    ///
    /// Nothing here reconnects. `start` does not retry a session with no bus,
    /// and this does not retry a connection whose feeds have stopped: a
    /// re-subscribe on a dead connection is a spin, and one on a live
    /// connection that withdrew a match rule is a match rule that will be
    /// withdrawn again. The way back is the configuration turning the tray off
    /// and on again, which re-runs `start` from the top.
    fn feed_lost(&mut self, feed: Feed) {
        match feed {
            Feed::Owners => {
                tracing::warn!(
                    "the system tray: no longer told when a bus name goes; \
                     sweeping the names the bus can still answer for"
                );
                for gone in sweep_orphans(&self.connection, &self.registry) {
                    self.drop_owner(&gone);
                }
            }
            Feed::Menus => {
                tracing::warn!(
                    "the system tray: no longer told when an open menu changes; \
                     closing the menus that were open"
                );
                self.close_all_menus();
            }
            Feed::Items => {
                tracing::warn!(
                    "the system tray: no longer told when an item changes; \
                     giving the names back and clearing the bar"
                );
                self.release();
            }
        }
    }

    /// Close every menu the shell has open, levels first and then the root.
    ///
    /// The application is owed an `Event` for each menu it believes is open,
    /// and the levels it left open are walked back out innermost first — the
    /// same order they were opened in. Used where the menus are going without
    /// the shell having said so: the tray being turned off, and the feed that
    /// would have told an open menu its rows changed stopping.
    fn close_all_menus(&mut self) {
        let open = std::mem::take(&mut self.open_menus);
        for mut menu in open {
            // Every level it left open is closed before the root, and while
            // the entries can still name the menu object.
            if let Some(proxy) = self.menu_proxy(&menu.service, &menu.path) {
                let sink = MenuObject {
                    proxy,
                    id: menu.id.clone(),
                };
                menu.close_levels(&sink);
            }
            self.menu_event(&menu.id, 0, "closed");
        }
    }

    /// The entry for a shell-facing id. This is the boundary decode: the
    /// shell sends back the exposed spelling in `tray.update`, and only
    /// here is it turned back into a typed key.
    fn index_of(&self, id: &str) -> Option<usize> {
        ItemKey::decode_exposed(id).and_then(|key| self.index_of_key(&key))
    }

    fn index_of_key(&self, key: &ItemKey) -> Option<usize> {
        self.entries.iter().position(|entry| entry.key == *key)
    }

    fn register(&mut self, key: ItemKey) {
        if let Some(index) = self.index_of_key(&key) {
            // A re-registration, which is what an application that restarted
            // its own item sends. Fetch what it looks like now rather than
            // adding it twice — and force it, because a fresh registration is
            // also the one piece of evidence that an item marked unresponsive
            // has come back.
            self.refresh_at(index, true);
        } else if self.entries.len() >= MAX_ITEMS {
            // The watcher caps the registry, so this is the safety net for a
            // race between its list and this one; refusing here rather than
            // growing past the ceiling keeps them from disagreeing.
            tracing::warn!("tray: refusing {key}: {MAX_ITEMS} items is the ceiling");
            return;
        } else {
            self.entries.push(Entry {
                key: key.clone(),
                menu: None,
                unresponsive: false,
                last_refresh: None,
                item: TrayItem {
                    id: key.exposed(),
                    title: String::new(),
                    status: "active".to_owned(),
                    icon: String::new(),
                    tooltip: String::new(),
                    is_menu: false,
                    has_menu: false,
                },
            });
            let index = self.entries.len() - 1;
            self.refresh_at(index, true);
        }
        self.publish();
    }

    /// Everything owned by a bus name that has gone.
    ///
    /// Matched on the item's own service, which is the unique name for an item
    /// registered by path and whatever the application asked for otherwise —
    /// so a well-known name being released removes the item registered under
    /// it, and the unique name vanishing removes the rest.
    ///
    /// The watcher's registry is pruned with the same rule — its rows carry
    /// the same typed key, whose service is the same field `entries` is
    /// matched on, which is what keeps the property an application reads
    /// and the tray the shell draws in agreement. Every item dropped this
    /// way is announced with `StatusNotifierItemUnregistered` once it is
    /// out of both lists, so a listener that re-reads the registry does
    /// not see it still listed.
    fn drop_owner(&mut self, name: &str) {
        // An application that dies mid-menu never gets to say its menu is
        // gone; told now, while the entry can still name the menu object,
        // rather than leaving it open on the application's books until it
        // comes back — if it ever does.
        let gone: Vec<String> = self
            .entries
            .iter()
            .filter(|entry| {
                entry.key.service == name
                    && self.open_menus.iter().any(|menu| menu.id == entry.item.id)
            })
            .map(|entry| entry.item.id.clone())
            .collect();
        for id in &gone {
            self.forget_menu(id);
        }

        // What is being dropped, from the entries and from any registry
        // row whose entry never existed (or already went): the watcher
        // owes its listeners one unregistered per item, whoever notices
        // the drop.
        let mut dropped: Vec<ItemKey> = self
            .entries
            .iter()
            .filter(|entry| entry.key.service == name)
            .map(|entry| entry.key.clone())
            .collect();
        if let Ok(items) = self.registry.lock() {
            for item in items.iter().filter(|item| item.service() == name) {
                if !dropped.contains(&item.key) {
                    dropped.push(item.key.clone());
                }
            }
        }

        let before = self.entries.len();
        self.entries.retain(|entry| entry.key.service != name);
        if let Ok(mut items) = self.registry.lock() {
            items.retain(|item| item.service() != name);
        }
        for key in &dropped {
            self.emit_item_unregistered(key);
        }
        if self.entries.len() != before {
            self.publish();
        }
    }

    /// Announce one item unregistered on the watcher interface, from the
    /// emitter this worker owns for its connection.
    fn emit_item_unregistered(&self, key: &ItemKey) {
        let exposed = key.exposed();
        // Under the deadline: this runs on the worker, in the middle of
        // dropping an owner or releasing the tray, and a signal emit is
        // a bus wait like any other — it must not park the handling of
        // every command queued behind it.
        let emitter = self.watcher_emitter.clone();
        let announced = exposed.clone();
        let sent = with_deadline(move || {
            crate::dbus::sync::block_on(Watcher::status_notifier_item_unregistered(
                &emitter, &announced,
            ))
        });
        match sent {
            Deadline::Answered(Ok(())) => {}
            Deadline::Answered(Err(e)) => {
                tracing::debug!("tray: could not announce {exposed} unregistered: {e}")
            }
            Deadline::Expired => {
                tracing::debug!("tray: announcing {exposed} unregistered ran past {ITEM_TIMEOUT:?}")
            }
            Deadline::Unspawned(error) => {
                tracing::debug!(
                    "tray: announcing {exposed} unregistered could not be asked: no deadline thread: {error}"
                )
            }
        }
    }

    /// Ask one item what it looks like now.
    ///
    /// Every property is optional here, including the ones the specification
    /// requires. Items in the wild leave out `Title`, `ToolTip` and
    /// `ItemIsMenu`, and answer errors for properties they do not implement; a
    /// fetch that gave up on the first error would drop icons that are
    /// perfectly well published.
    ///
    /// `force` is for re-registration: it is the one event that says an item
    /// marked unresponsive deserves another chance. Everything else — a
    /// signal, a theme change — leaves a wedged item alone rather than paying
    /// its timeout again.
    ///
    /// A signal-driven refresh inside [`MIN_REFRESH_INTERVAL`] of the last one
    /// is deferred, not dropped: the caller re-queues it, so the last change
    /// in a burst is what the next refresh reads. What it keeps the worker
    /// from paying for is a full `GetAll` snapshot per signal after the first,
    /// which is what a flood signalling as fast as it can was costing — the
    /// coalescing slot comes back out when a command is handled, so the next
    /// signal behind it queued a fresh fetch immediately.
    fn refresh_at(&mut self, index: usize, force: bool) {
        if !force && self.entries[index].unresponsive {
            return;
        }
        if !force && refresh_throttled(&self.entries[index].last_refresh) {
            return;
        }
        let key = self.entries[index].item.id.clone();
        let fetched = match self.fetch(index) {
            Answer::Published(fetched) => *fetched,
            answer => {
                if answer.wedged() {
                    // The only answer that says the application has stopped
                    // answering: it outlasted its deadline. What it published
                    // last is what the bar keeps — an icon that may be stale
                    // is still an icon, and a program with no way to be
                    // reached has not earned being hidden — but it is not
                    // asked again until it registers anew.
                    self.entries[index].unresponsive = true;
                    note_unresponsive(&key);
                } else if let Answer::Refused(why) = &answer {
                    // An error is not a timeout: an item can answer the bus
                    // perfectly well and still have nothing to publish this
                    // way. It keeps what it published and the next signal
                    // asks again, rather than being frozen for the session by
                    // a busy moment.
                    tracing::debug!("tray item {key} could not be read: {why}");
                }
                return;
            }
        };

        let icon = self.icon_for(&fetched).unwrap_or_default();
        // The tooltip text arrives ready: `fetched_from` took it off the
        // variant — pixmap array and all uncopied — and truncated it.
        let tooltip = truncate(&fetched.tooltip, MAX_TOOLTIP, "tray tooltip");

        let entry = &mut self.entries[index];
        // It answered, which is all the evidence of recovery needed.
        entry.unresponsive = false;
        entry.last_refresh = Some(std::time::Instant::now());
        entry.item.title = fetched.title;
        entry.item.status = fetched.status;
        entry.item.icon = icon;
        entry.item.tooltip = tooltip;
        entry.item.is_menu = fetched.is_menu;
        entry.item.has_menu = fetched.menu.is_some();
        entry.menu = fetched.menu;
    }

    /// Read one item's properties, in one call, off the worker's critical path.
    ///
    /// The asking happens on a throwaway thread under [`with_deadline`]; this
    /// thread only decides what to do with the answer. The whole property set
    /// is one `GetAll` round trip: this used to ask for each property in turn
    /// — eight to eleven of them, depending on whether the item was in
    /// attention — and every one of them was a chance to wait, so a healthy
    /// item on a loaded session could spend the entire aggregate deadline in
    /// the sum of the parts and be frozen for the session as if it had wedged.
    /// One call asks the same question of the item's own `Properties`
    /// implementation, which answers with every property it has — both pixmaps
    /// included, because the call names an interface rather than a list of
    /// properties. That is the trade the one round trip makes: an item that
    /// publishes a pixmap pays for it on every refresh even when its name is
    /// what the bar draws, and [`fetched_from`] carries it into the answer
    /// rather than throwing it away, so the fallback for a name that resolves
    /// to nothing is a conversion and not a second read.
    ///
    /// Every property is optional out of that answer, including the ones the
    /// specification requires: an item that publishes none of them answers
    /// with an empty dict, and each field defaults exactly as a per-property
    /// error used to leave it.
    fn fetch(&self, index: usize) -> Answer {
        let (service, path) = {
            let entry = &self.entries[index];
            (entry.key.service.clone(), entry.key.path.clone())
        };
        // Building a proxy is local — no round trip — so failing here says
        // nothing about whether the item is answering.
        let Some(properties) = self.properties_proxy(&service, &path) else {
            tracing::debug!(
                "{}: no properties proxy; leaving it as it was",
                self.entries[index].item.id
            );
            return Answer::Unasked;
        };
        let answered = with_deadline(move || {
            properties.method::<_, HashMap<String, zbus::OwnedVariant>>("GetAll", &(ITEM,))
        });
        match answered {
            // Outlasted the deadline: the one answer that means the item has
            // stopped answering the bus.
            Deadline::Expired => Answer::TimedOut,
            // No thread, so nothing was asked. The item is not marked wedged
            // over a deadline this process could not take: it keeps what it
            // published and the next signal asks again, exactly as it does
            // when a proxy could not be built.
            Deadline::Unspawned(error) => {
                tracing::debug!(
                    "{}: no deadline thread for a property read: {error}; leaving it as it was",
                    self.entries[index].item.id
                );
                Answer::Unasked
            }
            Deadline::Answered(Ok(values)) => Answer::Published(Box::new(fetched_from(&values))),
            Deadline::Answered(Err(e)) => Answer::Refused(e.to_string()),
        }
    }

    /// Fetch one item's menu and hand it to the shell.
    ///
    /// Two calls, in the order the specification wants them. `AboutToShow`
    /// first, because a menu is usually built when it is asked for — an
    /// application that populates lazily answers an empty layout to anything
    /// that skips it, which looks like a menu with nothing in it. Its answer
    /// says whether the layout changed and is ignored: the layout is fetched
    /// either way, and an item that does not implement the call answers an
    /// error that means nothing about whether it has a menu.
    ///
    /// The whole tree comes back in one call. A menu is small, the shell draws
    /// it in one pass, and a round trip per submenu would be a menu that opens
    /// in stages while the compositor is trying to hold a frame.
    ///
    /// Everything one click needs — both calls and the rows they describe — runs
    /// under one [`with_deadline`]: a click is the one thing a hung item is most
    /// able to park, and a menu that takes longer than an honest one falls back
    /// to letting the application draw its own window, exactly as a menu that
    /// answered an error does.
    ///
    /// The rows are built inside the deadline rather than after it because a
    /// row's icon is found by walking the icon theme directories, and a layout
    /// may carry [`MAX_MENU_ITEMS`] of them: resolving that after the stopwatch
    /// returned would put up to 512 directory walks back on the worker, in
    /// front of every other click and scroll queued behind the menu. The icon
    /// caches are the one piece of worker state the build touches, so they
    /// travel with it on the deadline thread; a build that outlives the
    /// deadline leaves its copy behind, and the worker starts with an empty
    /// cache instead of a map another thread is still writing.
    fn open_menu(&mut self, id: &str, x: i32, y: i32) {
        let Some(index) = self.index_of(id) else {
            return_missing(id);
            return;
        };
        if self.entries[index].unresponsive {
            // The menu object lives in the same wedged process as the
            // properties that stopped answering; asking it for a layout is
            // four seconds of waiting for a known answer.
            self.call(id, "ContextMenu", (x, y));
            return;
        }
        let (service, menu) = {
            let entry = &self.entries[index];
            (entry.key.service.clone(), entry.menu.clone())
        };
        let Some(menu) = menu else { return };
        let Some(proxy) = self.menu_proxy(&service, &menu) else {
            return;
        };

        // One deadline over both calls and the walk that turns them into
        // rows: AboutToShow is answered by the same process GetLayout is, so
        // two stopwatches would only double the worst case.
        let theme = self.theme.clone();
        let mut icons = std::mem::take(&mut self.icons);
        let mut icon_bytes = std::mem::take(&mut self.icon_bytes);
        let mut names = std::mem::take(&mut self.names);
        let (fetching, announcing) = (proxy.clone(), proxy);
        let built = with_deadline(move || {
            let _ = fetching.method::<_, bool>("AboutToShow", &(0i32));

            // Depth -1 is the whole tree, and the empty list of property
            // names means every property rather than none — both are the
            // specification's spelling, and both read backwards.
            let layout: zbus::Result<(u32, MenuNode)> =
                fetching.method("GetLayout", &(0i32, -1i32, Vec::<&str>::new()));
            let rows = match &layout {
                Ok((_revision, root)) => {
                    let mut walk = MenuWalk {
                        icons: &mut icons,
                        icon_bytes: &mut icon_bytes,
                        names: &mut names,
                        theme: &theme,
                        budget: MAX_MENU_ITEMS,
                        menu_icon_budget: MAX_MENU_ICON_BYTES,
                    };
                    Ok(menu_items_bounded(&root.2, &mut walk, 0, MAX_MENU_DEPTH))
                }
                // Only the text is needed: it is what the log line says, and
                // keeping the error would mean a type parameter the worker
                // does not use.
                Err(e) => Err(e.to_string()),
            };
            (rows, icons, icon_bytes, names)
        });
        let (rows, icons, icon_bytes, names) = match built {
            Deadline::Answered(built) => built,
            Deadline::Expired => {
                tracing::warn!(
                    "{id} took longer than {}s to build a menu; leaving it to its own window",
                    ITEM_TIMEOUT.as_secs()
                );
                // A menu fetch that ran past its deadline is the same evidence
                // a property fetch past its deadline is: the application
                // behind the menu object has stopped answering. Mark it, so
                // the next click does not repay the full menu timeout to
                // learn it again — the unresponsive arm above falls back to
                // the application's own window at once, and only a
                // re-registration revives the item, exactly as for a wedged
                // fetch. The icon caches taken for the build are left with
                // the thread that outlived them, as they were.
                self.entries[index].unresponsive = true;
                note_unresponsive(id);
                self.call(id, "ContextMenu", (x, y));
                return;
            }
            // No thread, so no menu was asked for and nothing was learned
            // about whether the item answers: it is not marked unresponsive,
            // and this click falls back to the application's own window.
            Deadline::Unspawned(error) => {
                tracing::warn!(
                    "{id}: no deadline thread for a menu build: {error}; leaving it to its own window"
                );
                self.call(id, "ContextMenu", (x, y));
                return;
            }
        };
        self.icons = icons;
        self.icon_bytes = icon_bytes;
        self.names = names;
        let items = match rows {
            Ok(items) => items,
            Err(e) => {
                // Falling back rather than showing nothing: an item whose menu
                // object does not answer may still draw its own window, which
                // is what every tray does with an item like that.
                tracing::debug!("{id}: no menu layout: {e}");
                self.call(id, "ContextMenu", (x, y));
                return;
            }
        };

        // Told it is open, as the specification asks, so an application that
        // tracks its own menu knows one is on screen. A menu already open for
        // this item is told closed first: a shell that died mid-menu never
        // said so itself, and an application handed a second "opened" without
        // the "closed" between them keeps serving a menu nobody is looking at.
        if self.open_menus.iter().any(|open| open.id == id) {
            self.forget_menu(id);
        }
        // Under the deadline too: `notify` is a send on the same
        // connection the build just proved slow, and a menu that answered
        // its layout but wedges on the way out must not park the worker
        // here, past the stopwatch that was the point of the build.
        let _ = with_deadline(move || {
            announcing.notify("Event", &(0i32, "opened", zbus::Variant::from(0i32), 0u32))
        });

        let _ = self.events.send(Message::Menu {
            id: id.to_owned(),
            x,
            y,
            items,
        });
        self.open_menus.push(OpenMenu::at(id, service, menu, x, y));
    }

    /// Re-fetch an open menu whose layout changed, and draw it again where
    /// it already is.
    ///
    /// `sender` is the signal's unique bus name and `menu_path` the menu
    /// object it named — neither is the item's identity on its own. A
    /// well-known-name registration's open menu is recorded under the
    /// well-known name, which `sender` never is, so the pair is resolved
    /// through the registry row whose `owner` is `sender` (its service is
    /// the name the menu was opened under) and the entry whose menu path
    /// is `menu_path` — see [`Self::layout_menu_id`]. A layout change for a
    /// menu that is not open is nothing, and costs only the match.
    ///
    /// The redraw replaces the rows in place, and the bookkeeping of the
    /// open menu — its highlight and levels — is kept across the redraw for
    /// the same reason it is kept everywhere else: the application has not
    /// been told the menu closed, so it must not be told its levels ended
    /// either. [`Self::open_menu`] forgets an already-open menu for the item
    /// before pushing the redrawn one, which would close those levels; the
    /// highlight and levels are therefore saved here and restored onto the
    /// redrawn menu.
    fn refresh_open_menu(&mut self, sender: &str, menu_path: &str) {
        let Some(id) = self.layout_menu_id(sender, menu_path) else {
            return;
        };
        let Some(menu) = self.open_menus.iter().find(|open| open.id == id) else {
            return;
        };
        let (x, y) = (menu.x, menu.y);
        let (highlight, levels) = (menu.highlight, menu.levels.clone());
        self.open_menu(&id, x, y);
        if let Some(redrawn) = self.open_menus.iter_mut().find(|open| open.id == id) {
            redrawn.highlight = highlight;
            redrawn.levels = levels;
        }
    }

    /// The open menu a layout signal belongs to, as the shell names it.
    ///
    /// The candidate services are those the registry records for `sender`
    /// as `owner`, plus `sender` itself — the last covers a path-form
    /// registration, whose service is the sender's unique name. Each
    /// candidate is matched against the entry that points at `menu_path`
    /// and that entry's open menu, so at most one menu is ever named.
    fn layout_menu_id(&self, sender: &str, menu_path: &str) -> Option<String> {
        let mut services: Vec<String> = Vec::new();
        if let Ok(items) = self.registry.lock() {
            for item in items.iter().filter(|item| item.owner == sender) {
                if !services.contains(&item.key.service) {
                    services.push(item.key.service.clone());
                }
            }
        }
        if !services.iter().any(|service| service == sender) {
            services.push(sender.to_owned());
        }
        for service in &services {
            let Some(entry) = self.entries.iter().find(|entry| {
                &entry.key.service == service && entry.menu.as_deref() == Some(menu_path)
            }) else {
                continue;
            };
            if let Some(open) = self
                .open_menus
                .iter()
                .find(|open| open.id == entry.item.id && open.path == menu_path)
            {
                return Some(open.id.clone());
            }
        }
        None
    }

    /// A key pressed while a menu is open.
    ///
    /// The shell steers the menu and names the row each key happened to; this
    /// passes that on as the `com.canonical.dbusmenu` events the application
    /// expects, and keeps the little state the events need — the row the
    /// highlight is on and the submenus left open. Enter and Escape end the
    /// menu (which the shell's own `tray.menu.click` and `tray.menu.closed`
    /// usually do first), and then the shell is told without sending
    /// anything back.
    fn menu_key(&mut self, id: &str, key: &str, item: Option<i32>) {
        let Some(index) = self.open_menus.iter().position(|open| open.id == id) else {
            // A menu the shell thinks is open and this never opened: the tray
            // was reloaded under it, and there is nothing to send a key to.
            return_missing(id);
            return;
        };
        let (service, path) = {
            let menu = &self.open_menus[index];
            (menu.service.clone(), menu.path.clone())
        };
        let Some(proxy) = self.menu_proxy(&service, &path) else {
            return;
        };
        let sink = MenuObject {
            proxy,
            id: id.to_owned(),
        };
        let ended = self.open_menus[index].key(key, item, &sink);
        if ended {
            // Whatever ended the menu, its open levels are closed before the
            // root's own `closed`: Escape already walked them back out inside
            // `key`, and Enter — which ends at the row it chose — used to skip
            // it, leaving the application serving submenus nothing was looking
            // at. Closing here for both is what makes "a menu that ended has no
            // open levels" true however it ended; on the Escape path this finds
            // nothing left to close.
            self.open_menus[index].close_levels(&sink);
            self.open_menus.remove(index);
            self.menu_event(id, 0, "closed");
            let _ = self.events.send(Message::MenuClosed { id: id.to_owned() });
        }
    }

    /// Take one menu out of the record, closing the submenus it left open.
    ///
    /// Only the levels are told from here; the root's own `closed` is sent by
    /// the caller afterwards, so a menu that goes is walked back out before it
    /// is told it is gone.
    fn close_open_menu(&mut self, index: usize) {
        let mut menu = self.open_menus.remove(index);
        let Some(proxy) = self.menu_proxy(&menu.service, &menu.path) else {
            return;
        };
        let sink = MenuObject {
            proxy,
            id: menu.id.clone(),
        };
        menu.close_levels(&sink);
    }

    /// Forget a menu and tell the application it closed, submenus first.
    fn forget_menu(&mut self, id: &str) {
        if let Some(index) = self.open_menus.iter().position(|menu| menu.id == id) {
            self.close_open_menu(index);
        }
        self.menu_event(id, 0, "closed");
    }

    /// Tell an application what happened to its menu.
    fn menu_event(&self, id: &str, item: i32, event: &str) {
        let Some(index) = self.index_of(id) else {
            return_missing(id);
            return;
        };
        let (service, menu) = {
            let entry = &self.entries[index];
            (entry.key.service.clone(), entry.menu.clone())
        };
        let Some(menu) = menu else { return };
        let Some(proxy) = self.menu_proxy(&service, &menu) else {
            return;
        };
        // Zero for the timestamp: the specification wants the moment the user
        // acted, and what this has is a message from a page that has no clock
        // the application shares. Every implementation sends zero here.
        //
        // Under the deadline, like the `call` this sits beside: a menu
        // event is a send to the same application that may have stopped
        // answering, and the worker closing menus behind it must not wait
        // on its pleasure to queue the message.
        let event_name = event.to_owned();
        match with_deadline(move || {
            proxy.notify(
                "Event",
                &(item, event_name, zbus::Variant::from(0i32), 0u32),
            )
        }) {
            Deadline::Answered(Ok(())) => {}
            Deadline::Answered(Err(e)) => {
                tracing::debug!("{id}: menu {event} on {item} failed: {e}");
            }
            Deadline::Expired => {
                tracing::debug!("{id}: menu {event} on {item} ran past {ITEM_TIMEOUT:?}");
            }
            Deadline::Unspawned(error) => {
                tracing::debug!(
                    "{id}: menu {event} on {item} could not be asked: no deadline thread: {error}"
                );
            }
        }
    }

    /// A proxy onto one item's menu object.
    fn menu_proxy(&self, service: &str, path: &str) -> Option<crate::dbus::sync::Proxy<'static>> {
        crate::dbus::sync::proxy::Builder::new(&self.connection)
            .destination(service.to_owned())
            .path(path.to_owned())
            .interface(MENU)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build_blocking()
            .ok()
    }

    /// Forget every icon resolved for the current theme.
    fn clear_icons(&mut self) {
        self.icons.clear();
        self.icon_bytes = 0;
        self.names.clear();
    }

    /// An icon name resolved through the themes, cached by where the name
    /// resolved to rather than by the strings that named it.
    ///
    /// The resolution — the theme-directory walk behind a cache miss, the
    /// file reads behind it — runs under [`with_deadline`], with the icon
    /// caches taken out and put back exactly as a menu build does: an
    /// `IconThemePath` is the item's own word for a directory tree, and
    /// walking an untrusted one on the worker unbounded is a park the
    /// deadline exists to refuse. A resolution that outlives it answers
    /// as no icon, and leaves its caches with the thread it outlived —
    /// the worker restarts with empty ones rather than maps another
    /// thread is still writing. A cache hit resolves in the same
    /// function, on the same thread, and returns as fast as it ever did.
    fn icon_by_name(&mut self, name: &str, theme_path: &str) -> Option<String> {
        if name.is_empty() {
            return None;
        }
        let mut icons = std::mem::take(&mut self.icons);
        let mut icon_bytes = std::mem::take(&mut self.icon_bytes);
        let mut names = std::mem::take(&mut self.names);
        let theme = self.theme.clone();
        let name = name.to_owned();
        let theme_path = theme_path.to_owned();
        let resolved = with_deadline(move || {
            let url = icon_by_name_cached(
                &mut icons,
                &mut icon_bytes,
                &mut names,
                &theme,
                &name,
                &theme_path,
            );
            (url, icons, icon_bytes, names)
        });
        match resolved {
            Deadline::Answered((url, icons, icon_bytes, names)) => {
                self.icons = icons;
                self.icon_bytes = icon_bytes;
                self.names = names;
                url
            }
            // Neither a resolution that outlived the stopwatch nor one whose
            // thread could not be started has an icon to answer with; the
            // caches went with the closure either way.
            Deadline::Expired | Deadline::Unspawned(_) => None,
        }
    }

    /// The icon one item's answers amount to.
    ///
    /// An item asking for attention says so with a second icon, and the whole
    /// point of the status is that this one is drawn instead — so the attention
    /// name comes first, then its pixmap, then the plain pair. A pixmap is
    /// *used* only once everything before it failed. Both pixmaps are the ones
    /// the refresh's one `GetAll` already delivered — [`fetched_from`] carries
    /// them — so the fallback is a conversion here, not a second deadline read
    /// for the pixmap the answer had just thrown away; an item whose names all
    /// fail, which is the item least likely to answer a fresh read quickly,
    /// pays for one round trip rather than two.
    ///
    /// An item in attention that publishes no attention icon of its own keeps
    /// the icon it had, rather than losing it at the moment it most wants to be
    /// seen, which is what the plain pair is for.
    fn icon_for(&mut self, fetched: &Fetched) -> Option<String> {
        let attention = fetched.status == "needs-attention";
        let mut icon = self.icon_by_name(&fetched.icon_name, &fetched.theme_path);
        if icon.is_none() {
            icon = pixmap_from_fetched(fetched, attention);
        }
        if icon.is_none() && attention {
            icon = self.icon_by_name(&fetched.plain_icon_name, &fetched.theme_path);
            if icon.is_none() {
                icon = pixmap_from_fetched(fetched, false);
            }
        }
        icon
    }

    /// Call a method on an item, ignoring what it answers.
    ///
    /// A tray item's methods return nothing, and an application that has
    /// stopped answering the bus must not stall the tray: the reply is not
    /// waited for at all, and the send itself runs under
    /// [`with_deadline`] — `notify` is a no-reply call, but it is still a
    /// send on a connection a wedged peer can fill, and the worker is the
    /// only thread there is. The body is taken by value so the deadline
    /// thread owns it outright.
    fn call<B>(&self, id: &str, method: &str, body: B)
    where
        B: serde::Serialize + zbus::DynamicType + Send + 'static,
    {
        let Some(index) = self.index_of(id) else {
            return_missing(id);
            return;
        };
        let entry = &self.entries[index];
        let Some(proxy) = self.proxy(&entry.key.service.clone(), &entry.key.path.clone()) else {
            return;
        };
        let asked_method = method.to_owned();
        match with_deadline(move || proxy.notify(&asked_method, &body)) {
            Deadline::Answered(Ok(())) => {}
            // Not a warning. Items answer `UnknownMethod` for the calls they
            // do not implement — `SecondaryActivate` especially — and a middle
            // click on one of those is not a fault.
            Deadline::Answered(Err(e)) => {
                tracing::debug!("{id}: {method} failed: {e}");
            }
            Deadline::Expired => {
                tracing::debug!("{id}: {method} ran past {ITEM_TIMEOUT:?}");
            }
            Deadline::Unspawned(error) => {
                tracing::debug!("{id}: {method} could not be asked: no deadline thread: {error}");
            }
        }
    }

    /// A proxy onto one item, with property caching off.
    ///
    /// Caching would mean a subscription per item and a `PropertiesChanged`
    /// that most items never send: this specification has its own signals for
    /// what changed, which is what the pump above listens to. A cached proxy
    /// here would be a tray that updates only for the toolkits that send both.
    fn proxy(&self, service: &str, path: &str) -> Option<crate::dbus::sync::Proxy<'static>> {
        crate::dbus::sync::proxy::Builder::new(&self.connection)
            .destination(service.to_owned())
            .path(path.to_owned())
            .interface(ITEM)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build_blocking()
            .ok()
    }

    /// A proxy onto one item's standard `Properties` interface.
    ///
    /// A different interface from the item's own because that is where the
    /// call lives: `GetAll` is announced on `org.freedesktop.DBus.Properties`
    /// and names the item's interface as its argument, and a proxy's method
    /// calls carry the proxy's interface. Caching stays off for the same
    /// reason it does on [`Self::proxy`].
    fn properties_proxy(
        &self,
        service: &str,
        path: &str,
    ) -> Option<crate::dbus::sync::Proxy<'static>> {
        crate::dbus::sync::proxy::Builder::new(&self.connection)
            .destination(service.to_owned())
            .path(path.to_owned())
            .interface(PROPERTIES)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build_blocking()
            .ok()
    }

    fn publish(&self) {
        let items = snapshot(self.entries.iter().map(|entry| entry.item.clone()));
        let _ = self.events.send(Message::Items(items));
    }
}

/// One snapshot: every item, with its icon charged against
/// [`MAX_SNAPSHOT_ICON_BYTES`].
///
/// Icons are taken in registration order and an item past the budget is sent
/// with no icon rather than left out: the rows are the applications that
/// registered, and the picture is the part of a row a bounded message can
/// afford to lose.
fn snapshot(items: impl IntoIterator<Item = TrayItem>) -> Vec<TrayItem> {
    let mut budget = MAX_SNAPSHOT_ICON_BYTES;
    items
        .into_iter()
        .map(|mut item| {
            if item.icon.len() > budget {
                item.icon.clear();
            } else {
                budget -= item.icon.len();
            }
            item
        })
        .collect()
}

/// One item's pixel icon out of the answer its refresh already brought.
///
/// `attention` picks the property the way [`Worker::icon_for`] picks the
/// name: `AttentionIconPixmap` for an item asking for attention, and
/// `IconPixmap` otherwise — which is also what the plain fallback of an
/// item in attention asks for. The variant is the one `GetAll` delivered;
/// converting it is [`pixmap_url`]'s work and happens only here, once every
/// name before it has failed. There is no second read: an item whose names
/// all fail is the item least likely to answer a fresh one quickly, and the
/// answer is already carrying the pixmap.
fn pixmap_from_fetched(fetched: &Fetched, attention: bool) -> Option<String> {
    let variant = if attention {
        fetched.attention_icon_pixmap.as_ref()
    } else {
        fetched.icon_pixmap.as_ref()
    }?;
    // Within caps on the borrow first — `fetched_from` already refused an
    // over-cap list without cloning it in, and this is the same refusal a
    // second time for any `Fetched` built another way — so the clone the
    // conversion takes is of a bounded payload. The conversion and the
    // downscale inside it then run under the deadline like every other
    // wait the worker makes on an item's word: a 16 MiB ARGB payload is
    // bounded in size, but scaling it is work an untrusted item chooses
    // the size of.
    if !pixmap_list_within_caps(variant) {
        return None;
    }
    let variant = variant.clone();
    with_deadline(move || pixmap_url(variant))
        .answered()
        .flatten()
}

/// Remember one resolved icon in `icons`, evicting when either cap is
/// reached, with `bytes` kept as the sum of the cached URLs.
///
/// Which entry goes is arbitrary: every value is a cache of what the file
/// on disk already says, so eviction only decides what is read again.
fn cache_icon(
    icons: &mut HashMap<IconCacheKey, String>,
    bytes: &mut usize,
    key: IconCacheKey,
    url: String,
) {
    if url.len() > MAX_ICON_CACHE_BYTES {
        return;
    }
    // Re-inserting the same key replaces its value: credit the old bytes
    // first, or the running total double-counts the entry and evicts live
    // icons early (and the cap stops meaning what it says).
    if let Some(old) = icons.remove(&key) {
        *bytes = bytes.saturating_sub(old.len());
    }
    while !icons.is_empty()
        && (icons.len() >= MAX_ICON_CACHE_ENTRIES
            || bytes.saturating_add(url.len()) > MAX_ICON_CACHE_BYTES)
    {
        let Some(evicted) = icons.keys().next().cloned() else {
            break;
        };
        if let Some(old) = icons.remove(&evicted) {
            *bytes = bytes.saturating_sub(old.len());
        }
    }
    *bytes = bytes.saturating_add(url.len());
    icons.insert(key, url);
}

/// An icon name resolved through the themes, cached by where the name
/// resolved to rather than by the strings that named it.
///
/// The name cache is consulted first: `names` maps the strings that were
/// asked for to the cache key of the file they resolved to last time, so a
/// repeat lookup — the common case, an item flipping its status back and
/// forth between two names for as long as it runs — never walks the theme
/// directories at all. A hit is re-checked against the file it names before it
/// is answered: the key carries the file's length and modification time, and
/// an in-place update — a theme regenerating an icon, a package installing
/// over one — leaves the path alone and changes what is at it, so a cache
/// keyed on names alone served the old bytes for the rest of the session. A
/// hit whose file was evicted from `icons` in the meantime falls through to a
/// fresh walk, which re-reads the file and re-caches it.
fn icon_by_name_cached(
    icons: &mut HashMap<IconCacheKey, String>,
    bytes: &mut usize,
    names: &mut HashMap<IconNameKey, IconCacheKey>,
    theme: &str,
    name: &str,
    theme_path: &str,
) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    // Both strings are the item's own, and both are joined into paths this
    // process walks. Bound them before that, not after a lookup — and before
    // either is used as a cache key.
    let name = truncate(name, MAX_ICON_NAME, "tray icon name");
    let theme_path = truncate(theme_path, MAX_THEME_PATH, "tray icon theme path");
    let asked = (name.clone(), theme_path.clone(), theme.to_owned());
    if let Some(key) = names.get(&asked).cloned() {
        match revalidate(&key) {
            // The file is still the one this name resolved to.
            Validation::Same => {
                if let Some(url) = icons.get(&key) {
                    return Some(url.clone());
                }
                // Evicted from `icons` since this name resolved to it: walk
                // again below and let the answer re-cache it.
            }
            // Something else is at that path now. Both halves of the record
            // go: the name so this lookup walks again, and the URL under the
            // identity that no longer describes any file, so a name that still
            // points at it is not handed the old picture.
            Validation::Changed => {
                names.remove(&asked);
                if let Some(old) = icons.remove(&key) {
                    *bytes = bytes.saturating_sub(old.len());
                }
            }
            // The file could not be asked — gone, or unreadable by this
            // process. That is not evidence the icon that was drawn is wrong,
            // and walking again would answer nothing where the cache answers
            // the picture already on the bar, so the cached URL stands.
            Validation::Unknown => {
                if let Some(url) = icons.get(&key) {
                    return Some(url.clone());
                }
            }
        }
    }
    // Through the candidate list, not just the best one: the best-scored
    // candidate is the theme's scalable icon at every size, and one SVG is
    // tens of kilobytes of base64 in the message the bar is drawn from where
    // the size-matched PNG behind it is a couple. The first candidate that
    // fits the message budget is the icon; nothing that fits means no icon.
    let (path, url) = crate::icon::lookup_url(
        &name,
        (!theme_path.is_empty()).then_some(theme_path.as_str()),
        theme,
        ICON_SIZE,
        crate::icon::MAX_ICON_URL,
    )?;
    let Some(key) = icon_cache_key(&path) else {
        // No stable key means no cache entry, not no icon: a lookup that
        // cannot be named is still worth answering.
        return Some(url);
    };
    if let Some(url) = icons.get(&key) {
        // Already cached under this file (perhaps by another name): pointing
        // this name at it as well is what lets the next lookup skip the walk.
        remember_name(names, asked, key);
        return Some(url.clone());
    }
    cache_icon(icons, bytes, key.clone(), url.clone());
    remember_name(names, asked, key);
    Some(url)
}

/// Point one asked-for name at the file it resolved to, within the same
/// entry cap the URL cache is held to.
///
/// The cap is on entries, not bytes: a name key is three bounded strings and
/// the URL it points at is charged in `icons` already. Eviction is arbitrary
/// for the same reason: a forgotten name is a walk, not a wrong icon.
fn remember_name(
    names: &mut HashMap<IconNameKey, IconCacheKey>,
    asked: IconNameKey,
    key: IconCacheKey,
) {
    if names.len() >= MAX_ICON_CACHE_ENTRIES && !names.contains_key(&asked) {
        if let Some(evicted) = names.keys().next().cloned() {
            names.remove(&evicted);
        }
    }
    names.insert(asked, key);
}

/// Everything [`menu_items_bounded`] charges against while it walks one
/// layout: the icon caches the worker keeps, the theme they were resolved
/// against, and the two budgets.
///
/// Bundled because the walk has more inputs than the argument ceiling
/// allows, and because the three cache pieces belong together — they are
/// taken out of the worker together when a menu is built on the deadline
/// thread, and put back together when it returns.
struct MenuWalk<'a> {
    icons: &'a mut HashMap<IconCacheKey, String>,
    icon_bytes: &'a mut usize,
    names: &'a mut HashMap<IconNameKey, IconCacheKey>,
    theme: &'a str,
    /// Rows still to come, charged per node examined.
    budget: usize,
    /// Icon URL bytes still to come, charged per row as taken.
    menu_icon_budget: usize,
}

/// One level of a menu, and everything under it, bounded in depth and total
/// row count so a hostile or cyclic D-Bus menu cannot overflow the worker
/// stack or balloon IPC memory. Every node examined — visible or not — is
/// charged against the row budget, so an invisible subtree cannot hide
/// unbounded rows from the cap.
fn menu_items_bounded(
    children: &[zbus::OwnedVariant],
    walk: &mut MenuWalk<'_>,
    depth: usize,
    max_depth: usize,
) -> Vec<viewport_ipc::event::TrayMenuItem> {
    if depth >= max_depth || walk.budget == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for child in children {
        if walk.budget == 0 {
            break;
        }
        let Ok(node) = MenuNode::try_from(child.clone()) else {
            // A malformed node is still a row the application sent: charge
            // it, so a layout of nothing but junk cannot walk the whole
            // tree uncharged and push the visible rows past the cap.
            walk.budget = walk.budget.saturating_sub(1);
            continue;
        };
        if let Some(item) = menu_item_bounded(&node, walk, depth, max_depth) {
            out.push(item);
        }
    }
    out
}

/// One row, or nothing where the application asked for it not to be shown.
/// The row's own budget is charged before the visibility check: an invisible
/// row is still a row the application sent, and its children are still work.
fn menu_item_bounded(
    node: &MenuNode,
    walk: &mut MenuWalk<'_>,
    depth: usize,
    max_depth: usize,
) -> Option<viewport_ipc::event::TrayMenuItem> {
    if walk.budget == 0 {
        return None;
    }
    walk.budget = walk.budget.saturating_sub(1);
    let props = &node.1;
    let text = |name: &str| -> String {
        props
            .get(name)
            .and_then(|value| <&str>::try_from(value).ok())
            .unwrap_or_default()
            .to_owned()
    };
    let flag = |name: &str, default: bool| -> bool {
        props
            .get(name)
            .and_then(|value| bool::try_from(value).ok())
            .unwrap_or(default)
    };

    // Both default to true, which is the specification's way of saying
    // that the common row carries no properties at all.
    if !flag("visible", true) {
        return None;
    }

    let kind = match text("type").as_str() {
        "separator" => "separator".to_owned(),
        _ => "standard".to_owned(),
    };

    // The icon: a theme name, or a PNG the row carries itself. Menus use
    // the second far more than tray items do, because a row's icon is
    // usually part of the application rather than part of the desktop.
    //
    // Charged against the walk's icon budget as it is taken: the row cap bounds
    // how many rows a layout yields, not how many bytes they carry between
    // them, and a row of `icon-data` at the per-icon URL budget times 512
    // rows is 16 MiB in one `tray.menu` line. A row past the total is sent
    // without its icon rather than being cut — the label is the part the
    // menu is for.
    let found = icon_by_name_cached(
        walk.icons,
        walk.icon_bytes,
        walk.names,
        walk.theme,
        &text("icon-name"),
        "",
    )
    .or_else(|| {
        // The length is decided off the borrow before anything is
        // materialised: a PNG whose bytes alone exceed the menu icon
        // URL budget cannot produce a URL within it, so collecting them
        // would copy an application-controlled payload only for
        // `png_data_url` to refuse it — and cloning the variant to own
        // them first would make the peak twice that payload. Within the
        // bound the bytes are read element by element off the same
        // borrow, and `png_data_url` applies its own caps to them.
        props.get("icon-data").and_then(|value| {
            let array = <&zbus::Array>::try_from(value).ok()?;
            if array.len() > crate::icon::MAX_MENU_ICON_URL {
                return None;
            }
            let mut bytes = Vec::with_capacity(array.len());
            for element in array.inner() {
                bytes.push(u8::try_from(element).ok()?);
            }
            crate::icon::png_data_url(&bytes)
        })
    });
    let icon = match found {
        Some(url) if url.len() <= walk.menu_icon_budget => {
            walk.menu_icon_budget -= url.len();
            url
        }
        _ => String::new(),
    };

    let toggle = match text("toggle-type").as_str() {
        "checkmark" => "checkmark".to_owned(),
        "radio" => "radio".to_owned(),
        _ => String::new(),
    };
    // Three states, not two: 1 is on, 0 is off and -1 is "this row does
    // not say", which is drawn as off.
    let checked = props
        .get("toggle-state")
        .and_then(|value| i32::try_from(value).ok())
        .is_some_and(|state| state == 1);

    let raw_label = text("label");
    let label = strip_mnemonics(&crate::text::truncate(
        &raw_label,
        MAX_TITLE,
        "tray menu label",
    ));

    Some(viewport_ipc::event::TrayMenuItem {
        id: node.0,
        label,
        kind,
        enabled: flag("enabled", true),
        toggle,
        checked,
        icon,
        children: menu_items_bounded(&node.2, walk, depth.saturating_add(1), max_depth),
    })
}

/// A menu built from `children` with the production caps, and with the same
/// icon caches the worker keeps. Icon names in the test trees are empty, so
/// no theme resolution happens.
#[cfg(test)]
fn menu_items_from(children: &[zbus::OwnedVariant]) -> Vec<viewport_ipc::event::TrayMenuItem> {
    let mut icons: HashMap<IconCacheKey, String> = HashMap::new();
    let mut bytes = 0usize;
    let mut names: HashMap<IconNameKey, IconCacheKey> = HashMap::new();
    let mut walk = MenuWalk {
        icons: &mut icons,
        icon_bytes: &mut bytes,
        names: &mut names,
        theme: "hicolor",
        budget: MAX_MENU_ITEMS,
        menu_icon_budget: MAX_MENU_ICON_BYTES,
    };
    menu_items_bounded(children, &mut walk, 0, MAX_MENU_DEPTH)
}

/// The real [`MenuSink`]: one `com.canonical.dbusmenu` object.
struct MenuObject {
    proxy: crate::dbus::sync::Proxy<'static>,
    /// The tray item, for the log line when an event does not land.
    id: String,
}

impl MenuSink for MenuObject {
    fn event(&self, item: i32, name: &str) {
        // Zero for the timestamp, the same as `menu_event`: the specification
        // wants the moment the user acted, and what this has is a message from
        // a page that has no clock the application shares.
        //
        // Under the deadline for the same reason `menu_event` is: closing
        // levels walks innermost-first through here, and an application
        // that stopped answering must not park the walk — or the menu
        // close it is part of — on its first wedged send.
        let proxy = self.proxy.clone();
        let name = name.to_owned();
        let id = self.id.clone();
        match with_deadline(move || {
            proxy.notify("Event", &(item, name, zbus::Variant::from(0i32), 0u32))
        }) {
            Deadline::Answered(Ok(())) => {}
            Deadline::Answered(Err(e)) => {
                tracing::debug!("{id}: menu event failed: {e}");
            }
            Deadline::Expired => {
                tracing::debug!("{id}: menu event ran past {ITEM_TIMEOUT:?}");
            }
            Deadline::Unspawned(error) => {
                tracing::debug!("{id}: menu event could not be asked: no deadline thread: {error}");
            }
        }
    }
}

/// The cache key for an icon that resolved to `path`.
///
/// The `IconName`/`IconThemePath` pair an item publishes is app-controlled
/// and may name the same file in a different way on every signal; keying the
/// cache on the pair, as this once did, let one item insert a fresh entry —
/// and a fresh value of up to ~683 KiB — per signal. The resolved path is
/// what the item actually got, and the size and mtime make a file replaced in
/// place a new entry rather than a permanently stale icon.
fn icon_cache_key(path: &Path) -> Option<IconCacheKey> {
    let canonical = std::fs::canonicalize(path).ok()?;
    let meta = std::fs::metadata(&canonical).ok()?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since_epoch| since_epoch.as_nanos());
    Some((canonical, meta.len(), modified))
}

/// Whether the file behind a cache key is still the file the key describes.
#[derive(Debug, PartialEq, Eq)]
enum Validation {
    /// Same path, same length, same modification time: the cached answer is
    /// the file's answer.
    Same,
    /// Something else is at that path now.
    Changed,
    /// The file could not be asked — it is gone, or this process may not read
    /// it. Not a verdict: it says nothing about whether the cached picture is
    /// wrong, so the caller keeps what it has rather than losing the icon.
    Unknown,
}

/// Re-check one cached icon against the file it was read from.
///
/// The key carries the canonical path, the length and the modification time,
/// so this is one `metadata` call against the theme walk the cache saves — and
/// the walk is the expensive half: a directory listing per theme, per size.
///
/// Both halves of the identity are compared because either alone misses the
/// update that matters: a rewrite that keeps the length still moves the mtime,
/// and a filesystem with coarse timestamps still moves the length. A file that
/// is replaced by an atomic rename (the way package managers install) is caught
/// by both.
fn revalidate(key: &IconCacheKey) -> Validation {
    let Ok(meta) = std::fs::metadata(&key.0) else {
        return Validation::Unknown;
    };
    let modified = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since_epoch| since_epoch.as_nanos());
    if meta.len() == key.1 && modified == key.2 {
        Validation::Same
    } else {
        Validation::Changed
    }
}

/// One node of a menu layout: an id, its properties, and its children.
///
/// `GetLayout` answers `(ia{sv}av)` — and the children are variants, which is
/// what makes the recursion fall out: every level below the root converts from
/// an `OwnedVariant` into this same type. Only the root arrives as a bare
/// structure, which is why it is named here at all.
type MenuNode = (
    i32,
    HashMap<String, zbus::OwnedVariant>,
    Vec<zbus::OwnedVariant>,
);

/// A label with its keyboard mnemonic taken out.
///
/// Menu labels carry the underline marker the toolkit would have drawn —
/// `_Quit`, or `&Quit` in the Qt spelling — and a shell that draws the string
/// as it arrives shows the underscore. Doubled means a literal one, which is
/// how a program with an underscore in a filename spells it.
fn strip_mnemonics(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    let mut chars = label.chars().peekable();
    while let Some(c) = chars.next() {
        if (c == '_' || c == '&') && chars.peek() == Some(&c) {
            out.push(c);
            chars.next();
        } else if c == '_' || c == '&' {
            // The marker itself: dropped, and the letter after it kept.
        } else {
            out.push(c);
        }
    }
    out
}

/// A click on an item that has already gone is a race, not a fault: the shell
/// draws what it was last told and an application may exit between the paint
/// and the press.
fn return_missing(id: &str) {
    tracing::debug!("tray item {id} is gone");
}

/// The tooltip, which is a struct of four fields and whose middle two nobody
/// uses.
///
/// `(icon name, icon pixmaps, title, body)`. The title and the body are joined
/// with a newline because that is what they are: a heading and the text under
/// it, and a shell that gets one string can style the two halves apart if it
/// wants to.
///
/// The two strings are read straight off the value and the pixmap array
/// between them is never looked at: a tooltip is drawn as its text, so
/// deserialising the array would copy an application-controlled payload only
/// to throw it away. Each string is truncated as it is taken, off the
/// borrow, so neither the join below nor the value carried out of
/// [`fetched_from`] ever holds more than [`MAX_TOOLTIP`] of either — the
/// variant stays where the bus put it, and nothing in it is copied at
/// its published size.
fn tooltip(value: &zbus::OwnedVariant) -> String {
    let Ok(message) = <&zbus::Structure>::try_from(value) else {
        return String::new();
    };
    let fields = message.fields();
    let text = |index: usize| {
        let raw = fields
            .get(index)
            .and_then(|field| field.downcast_ref::<&str>().ok())
            .unwrap_or_default();
        truncate(raw, MAX_TOOLTIP, "tray tooltip")
    };
    let (title, body) = (text(2), text(3));
    match (title.is_empty(), body.is_empty()) {
        (true, true) => String::new(),
        (false, true) => title,
        (true, false) => body,
        (false, false) => format!("{title}\n{body}"),
    }
}

/// Whether a pixmap list, as it arrived, is within both caps — decided off
/// a borrow, copying nothing: the count is the array's own length and the
/// bytes are each pixmap's `ay`.
///
/// This is the check everything that clones or materialises a pixmap
/// variant runs first: [`fetched_from`] before carrying one into a
/// `Fetched`, [`pixmap_from_fetched`] before handing one to conversion,
/// and [`pixmap_url`] before materialising the list it was given. An
/// oversized list is refused here, on the borrow the bus already paid
/// for, so the copy that follows is always of a bounded payload.
fn pixmap_list_within_caps(value: &zbus::OwnedVariant) -> bool {
    let Ok(list) = <&zbus::Array>::try_from(value) else {
        return false;
    };
    if list.len() > MAX_PIXMAPS {
        return false;
    }
    let mut total = 0usize;
    for index in 0..list.len() {
        let argb: Option<&zbus::Array> = list
            .get::<&zbus::Structure>(index)
            .ok()
            .flatten()
            .and_then(|pixmap| pixmap.fields().get(2))
            .and_then(|argb| argb.downcast_ref().ok());
        if let Some(argb) = argb {
            total = total.saturating_add(argb.len());
        }
    }
    total <= MAX_PIXMAP_TOTAL_BYTES
}

/// The pixmaps an item published, as a data URL.
///
/// The caps are decided off a borrow of the value — the count is the array's
/// own length and the bytes are each pixmap's `ay` — so a list longer than
/// [`MAX_PIXMAPS`] or carrying more than [`MAX_PIXMAP_TOTAL_BYTES`] of ARGB
/// between them is refused having copied nothing. Only a list that passes is
/// materialised, which is why the value is taken by move: that copy is the one
/// a payload within the caps is allowed, and cloning the variant first would
/// make the peak twice a payload the caps exist to refuse.
///
/// A pixmap whose byte count is not exactly `width * height * 4` is skipped:
/// neither short (read past the end) nor long (trailing bytes claiming a
/// different picture than the dimensions describe). Dimension caps and the
/// downscale itself live in [`crate::icon::pixmap_url`].
fn pixmap_url(value: zbus::OwnedVariant) -> Option<String> {
    if !pixmap_list_within_caps(&value) {
        return None;
    }
    let raw = <Vec<(i32, i32, Vec<u8>)>>::try_from(value).ok()?;
    let mut pixmaps = Vec::with_capacity(raw.len());
    for (width, height, argb) in raw {
        let Some(expected) = (width > 0 && height > 0)
            .then(|| {
                (width as usize)
                    .checked_mul(height as usize)
                    .and_then(|pixels| pixels.checked_mul(4))
            })
            .flatten()
        else {
            continue;
        };
        if argb.len() != expected {
            continue;
        }
        pixmaps.push(crate::icon::Pixmap {
            width,
            height,
            argb,
        });
    }
    crate::icon::pixmap_url(&pixmaps, ICON_SIZE)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A wheel step past what a hand could turn is clamped before it is
    /// queued, so the item is told a step it could have been handed by the
    /// shell rather than an `i32` whole. The parse-time clamp on
    /// `tray.scroll` is the first bound; this is the one that holds for a
    /// direct caller of [`Tray::scroll`].
    #[test]
    fn a_scroll_past_a_hand_is_clamped_before_it_is_queued() {
        assert_eq!(MAX_SCROLL_DELTA, viewport_ipc::request::MAX_WHEEL_NOTCHES);
        let (tx, rx) = mpsc::channel();
        let tray = Tray {
            worker: Some(tx),
            ..Tray::default()
        };
        tray.scroll("a/b".to_owned(), i32::MAX, "vertical".to_owned());
        tray.scroll("a/b".to_owned(), i32::MIN, "vertical".to_owned());
        tray.scroll("a/b".to_owned(), -3, "vertical".to_owned());
        let deltas: Vec<i32> = std::iter::from_fn(|| match rx.try_recv() {
            Ok(Command::Scroll { delta, .. }) => Some(delta),
            Ok(_) => None,
            Err(_) => None,
        })
        .collect();
        assert_eq!(deltas, vec![MAX_SCROLL_DELTA, -MAX_SCROLL_DELTA, -3]);
    }

    /// An open menu with the bookkeeping the events need.
    fn menu() -> OpenMenu {
        OpenMenu::new(
            ":1.7/StatusNotifierItem",
            ":1.7".to_owned(),
            "/MenuBar".to_owned(),
        )
    }

    /// A `com.canonical.dbusmenu` object that only remembers what it was told.
    ///
    /// The real one is a zbus proxy and needs a session bus; everything a key
    /// press decides is decided before the event is sent, so what matters —
    /// and all these tests need — is the `Event` calls that reach the
    /// application.
    #[derive(Default)]
    struct MockMenu {
        events: std::cell::RefCell<Vec<(i32, String)>>,
    }

    impl MenuSink for MockMenu {
        fn event(&self, id: i32, name: &str) {
            self.events.borrow_mut().push((id, name.to_owned()));
        }
    }

    impl MockMenu {
        fn take(&self) -> Vec<(i32, String)> {
            std::mem::take(&mut *self.events.borrow_mut())
        }
    }

    /// A move tells the application which row the keyboard landed on, and the
    /// row is remembered so a return to it is not said twice.
    #[test]
    fn a_move_hovers_the_row_it_landed_on() {
        let mut menu = menu();
        let sink = MockMenu::default();

        assert!(!menu.key("down", Some(4), &sink));
        assert_eq!(sink.take(), vec![(4, "hovered".to_owned())]);
        assert_eq!(menu.highlight, Some(4));

        // Nothing moved, so nothing is said: an application showing help for
        // the row under the keyboard would otherwise flicker it on every
        // keypress.
        assert!(!menu.key("down", Some(4), &sink));
        assert!(sink.take().is_empty());

        assert!(!menu.key("up", Some(1), &sink));
        assert_eq!(sink.take(), vec![(1, "hovered".to_owned())]);
    }

    /// The pointer landing on a row arrives as `hover` and is told the same
    /// way a keyboard move is: the application shows its help for the row
    /// under the pointer, which a menu only the keyboard reported on never
    /// fired for.
    #[test]
    fn a_hover_hovers_the_row_it_landed_on() {
        let mut menu = menu();
        let sink = MockMenu::default();

        assert!(!menu.key("hover", Some(7), &sink));
        assert_eq!(sink.take(), vec![(7, "hovered".to_owned())]);
        assert_eq!(menu.highlight, Some(7));
    }

    /// A move that names no row has nothing to tell the application.
    #[test]
    fn a_move_with_no_row_says_nothing() {
        let mut menu = menu();
        let sink = MockMenu::default();

        assert!(!menu.key("down", None, &sink));
        assert!(sink.take().is_empty());
        assert_eq!(menu.highlight, None);
    }

    /// Right opens a submenu on the row it was pressed on; Left closes it.
    /// The record is what lets a menu that goes away close the levels it left
    /// open.
    #[test]
    fn right_and_left_open_and_close_a_level() {
        let mut menu = menu();
        let sink = MockMenu::default();

        assert!(!menu.key("right", Some(5), &sink));
        assert_eq!(sink.take(), vec![(5, "opened".to_owned())]);
        assert_eq!(menu.levels, vec![5]);

        assert!(!menu.key("right", Some(6), &sink));
        assert_eq!(menu.levels, vec![5, 6]);
        sink.take();

        assert!(!menu.key("left", Some(6), &sink));
        assert_eq!(sink.take(), vec![(6, "closed".to_owned())]);
        assert_eq!(menu.levels, vec![5]);
    }

    /// The shell can close a submenu this never saw open — a menu it rebuilt
    /// — and the application is told either way.
    #[test]
    fn a_close_for_an_unrecorded_level_is_still_told() {
        let mut menu = menu();
        let sink = MockMenu::default();

        assert!(!menu.key("left", Some(9), &sink));
        assert_eq!(sink.take(), vec![(9, "closed".to_owned())]);
        assert!(menu.levels.is_empty());
    }

    /// A submenu opened twice is one level, so it is closed once.
    #[test]
    fn a_level_is_remembered_once() {
        let mut menu = menu();
        let sink = MockMenu::default();

        menu.key("right", Some(5), &sink);
        menu.key("right", Some(5), &sink);
        assert_eq!(menu.levels, vec![5]);
        sink.take();

        menu.close_levels(&sink);
        assert_eq!(sink.take(), vec![(5, "closed".to_owned())]);
    }

    /// A menu that goes away closes every level it left open, innermost
    /// first, and forgets where the keyboard was.
    #[test]
    fn closing_a_menu_walks_its_levels_back_out() {
        let mut menu = menu();
        let sink = MockMenu::default();
        menu.key("down", Some(4), &sink);
        menu.key("right", Some(5), &sink);
        menu.key("right", Some(6), &sink);
        sink.take();

        menu.close_levels(&sink);
        assert_eq!(
            sink.take(),
            vec![(6, "closed".to_owned()), (5, "closed".to_owned())]
        );
        assert!(menu.levels.is_empty());
        assert_eq!(menu.highlight, None);
    }

    /// Enter names the row that was chosen and says the menu is over.
    #[test]
    fn enter_chooses_the_row_and_ends_the_menu() {
        let mut menu = menu();
        let sink = MockMenu::default();
        menu.key("down", Some(4), &sink);
        sink.take();

        assert!(menu.key("enter", Some(4), &sink));
        assert_eq!(sink.take(), vec![(4, "clicked".to_owned())]);
        assert_eq!(menu.highlight, Some(4));
    }

    /// Escape ends the menu, and the levels it opened are closed first.
    #[test]
    fn escape_closes_the_levels_before_ending() {
        let mut menu = menu();
        let sink = MockMenu::default();
        menu.key("right", Some(5), &sink);
        sink.take();

        assert!(menu.key("escape", None, &sink));
        assert_eq!(sink.take(), vec![(5, "closed".to_owned())]);
    }

    /// An unknown key is not a fault: a newer shell may send one, and the
    /// pointer still works.
    #[test]
    fn an_unknown_key_does_nothing() {
        let mut menu = menu();
        let sink = MockMenu::default();

        assert!(!menu.key("page-down", Some(4), &sink));
        assert!(sink.take().is_empty());
        assert!(menu.levels.is_empty());
    }

    /// The key is both halves, because neither is unique on its own: one
    /// application may publish several items, and two may publish one each at
    /// the same well-known path. Its exposed spelling round-trips through
    /// the boundary decode — `:1.42` senders included — while a spelling
    /// that is not `<bus name><object path>` decodes to nothing.
    #[test]
    fn an_item_is_named_by_its_owner_and_its_path() {
        let key = ItemKey::new(":1.42", "/StatusNotifierItem");
        assert_eq!(key.exposed(), ":1.42/StatusNotifierItem");
        assert_eq!(
            ItemKey::decode_exposed(&key.exposed()),
            Some(key.clone()),
            "the exposed spelling recovers the typed key"
        );
        let nested = ItemKey::new(":1.42", "/org/ayatana/NotificationItem/a");
        assert_eq!(
            ItemKey::decode_exposed(&nested.exposed()),
            Some(nested),
            "a nested path survives the round trip"
        );
        assert_ne!(
            ItemKey::new(":1.42", "/org/ayatana/NotificationItem/a"),
            ItemKey::new(":1.42", "/org/ayatana/NotificationItem/b")
        );
        assert_eq!(ItemKey::decode_exposed(":1.42"), None, "no path half");
        assert_eq!(
            ItemKey::decode_exposed("/StatusNotifierItem"),
            None,
            "no name half"
        );
        assert_eq!(
            ItemKey::decode_exposed(":1.42/not a path"),
            None,
            "a path half that is not an object path"
        );
    }

    /// A label arrives with the underline marker the toolkit would have
    /// drawn. Both spellings are in use — GTK writes `_Quit` and Qt `&Quit` —
    /// and a doubled one is a literal character rather than a marker.
    #[test]
    fn a_label_loses_its_mnemonic_and_keeps_its_letters() {
        assert_eq!(strip_mnemonics("_Quit"), "Quit");
        assert_eq!(strip_mnemonics("&Quit"), "Quit");
        assert_eq!(strip_mnemonics("Save _As…"), "Save As…");
        assert_eq!(strip_mnemonics("my__file"), "my_file");
        assert_eq!(strip_mnemonics("Tom && Jerry"), "Tom & Jerry");
        assert_eq!(strip_mnemonics("Quit"), "Quit");
    }

    /// A tooltip is four fields and two of them are the ones with text in.
    #[test]
    fn a_tooltip_is_its_title_and_its_body() {
        let value = |title: &str, body: &str| {
            zbus::OwnedVariant::try_from(zbus::Variant::from((
                String::new(),
                Vec::<(i32, i32, Vec<u8>)>::new(),
                title.to_owned(),
                body.to_owned(),
            )))
            .expect("a tooltip")
        };
        assert_eq!(
            tooltip(&value("Syncing", "3 files left")),
            "Syncing\n3 files left"
        );
        assert_eq!(tooltip(&value("Syncing", "")), "Syncing");
        assert_eq!(tooltip(&value("", "3 files left")), "3 files left");
        assert_eq!(tooltip(&value("", "")), "");
    }

    /// A tooltip of some other shape is nothing rather than an error: this is
    /// a value from an arbitrary program, and an item that publishes a
    /// malformed one still has an icon worth drawing.
    #[test]
    fn a_malformed_tooltip_is_no_tooltip() {
        let value = zbus::OwnedVariant::try_from(zbus::Variant::from(1u32)).expect("a value");
        assert_eq!(tooltip(&value), "");
    }

    fn property<T>(value: T) -> zbus::OwnedVariant
    where
        T: Into<zbus::Variant<'static>>,
    {
        zbus::OwnedVariant::try_from(value.into()).expect("a property")
    }

    /// Everything the tray draws from comes out of one `GetAll` answer.
    ///
    /// Each property below used to be a round trip of its own. A name read
    /// here that the item never published, or a field left out after the
    /// switch, is a tray row that draws nothing.
    #[test]
    fn one_get_all_answer_carries_every_property() {
        let mut values: HashMap<String, zbus::OwnedVariant> = HashMap::new();
        values.insert("Status".to_owned(), property("NeedsAttention".to_owned()));
        values.insert("Title".to_owned(), property("Syncing".to_owned()));
        values.insert("IconName".to_owned(), property("folder".to_owned()));
        values.insert(
            "AttentionIconName".to_owned(),
            property("folder-attention".to_owned()),
        );
        values.insert(
            "IconThemePath".to_owned(),
            property("/tmp/icons".to_owned()),
        );
        values.insert(
            "IconPixmap".to_owned(),
            pixmap_variant(vec![(2, 2, vec![0xff; 16])]),
        );
        values.insert(
            "AttentionIconPixmap".to_owned(),
            pixmap_variant(vec![(1, 1, vec![0x00; 4])]),
        );
        values.insert(
            "ToolTip".to_owned(),
            property(zbus::Variant::from((
                String::new(),
                Vec::<(i32, i32, Vec<u8>)>::new(),
                "Syncing".to_owned(),
                "3 files left".to_owned(),
            ))),
        );
        values.insert("ItemIsMenu".to_owned(), property(true));
        values.insert(
            "Menu".to_owned(),
            property(zbus::OwnedObjectPath::try_from("/MenuBar").expect("an object path")),
        );

        let fetched = fetched_from(&values);

        assert_eq!(fetched.status, "needs-attention");
        assert_eq!(fetched.title, "Syncing");
        assert_eq!(fetched.icon_name, "folder-attention");
        assert_eq!(fetched.plain_icon_name, "folder");
        assert_eq!(fetched.theme_path, "/tmp/icons");
        // The pixmaps come in with the answer — `GetAll` cannot ask for a
        // subset — and `fetched_from` carries them out of it: each is the
        // fallback for its name, converted only once that name has failed.
        assert!(
            fetched.icon_pixmap.is_some() && fetched.attention_icon_pixmap.is_some(),
            "both pixmaps the answer delivered are carried"
        );
        assert_eq!(fetched.tooltip, "Syncing\n3 files left");
        assert!(fetched.is_menu);
        assert_eq!(fetched.menu.as_deref(), Some("/MenuBar"));
    }

    /// An item that publishes nothing still yields a drawable row: `GetAll`
    /// answers an empty dict rather than an error for the properties it does
    /// not have, and every field keeps the default a per-property error used
    /// to leave it at.
    #[test]
    fn an_empty_get_all_answer_keeps_the_defaults() {
        let fetched = fetched_from(&HashMap::new());

        assert_eq!(fetched.status, "active");
        assert_eq!(fetched.title, "");
        assert_eq!(fetched.icon_name, "");
        assert!(fetched.tooltip.is_empty());
        assert!(!fetched.is_menu);
        assert_eq!(fetched.menu, None);
    }

    /// Only the deadline freezes an item for the session.
    ///
    /// An item that answered the bus with an error, and one this process could
    /// not even build a proxy for, are both still alive: they keep what they
    /// published and the next signal asks again. The "stopped answering" log
    /// is reserved for the answer that means it.
    #[test]
    fn only_a_timeout_says_an_item_has_stopped_answering() {
        assert!(Answer::TimedOut.wedged());
        assert!(!Answer::Unasked.wedged());
        assert!(!Answer::Refused("unknown method".to_owned()).wedged());
        assert!(!Answer::Published(Box::new(fetched_from(&HashMap::new()))).wedged());
    }

    /// The key follows the file, not the string an item published. The cache
    /// this replaced was keyed on `IconThemePath` + `IconName`, so one item
    /// pointing a changing `theme_path` at the same file got a fresh entry,
    /// and a fresh value of up to ~683 KiB, per signal.
    /// A path-form registration is a string any session peer chooses. It has
    /// to be a real object path, and it has to be bounded before it becomes a
    /// registry row and a row in every snapshot.
    #[test]
    fn a_registration_path_is_validated_and_bounded() {
        assert!(path_registration(":1.7", "/StatusNotifierItem").is_some());
        assert!(path_registration(":1.7", "/org/ayatana/NotificationItem/a").is_some());
        assert!(
            path_registration(":1.7", "/not a path").is_none(),
            "a space is not an object-path byte"
        );
        assert!(path_registration(":1.7", "").is_none());
        assert!(
            path_registration("", "/StatusNotifierItem").is_none(),
            "a registration with no sender has no owner to name"
        );
        let long = format!("/{}", "a".repeat(MAX_PATH));
        assert!(
            path_registration(":1.7", &long).is_none(),
            "an oversized path must be refused, not stored"
        );
    }

    /// The registry is the list every snapshot and every `NameLost` prune is
    /// built from. A peer that registers distinct paths forever must hit a
    /// ceiling rather than growing it for the session.
    #[test]
    fn the_registry_caps_items_and_accepts_repeats() {
        let mut items = Vec::new();
        for n in 0..MAX_ITEMS {
            let owner = format!(":1.{n}");
            assert_eq!(
                admit(&mut items, &ItemKey::new(&owner, "/item"), &owner),
                Admission::Added,
                "row {n}"
            );
        }
        assert_eq!(
            admit(&mut items, &ItemKey::new(":1.0", "/item"), ":1.0"),
            Admission::Known
        );
        assert_eq!(
            admit(&mut items, &ItemKey::new(":1.999", "/item"), ":1.999"),
            Admission::Full
        );
        assert_eq!(items.len(), MAX_ITEMS);
    }

    /// Repro: one connection registering distinct paths in a loop used to take
    /// the whole tray — all `MAX_ITEMS` slots — and close it to the session for
    /// as long as it stayed connected.
    #[test]
    fn one_connection_cannot_hold_the_whole_tray() {
        let mut items = Vec::new();
        for n in 0..MAX_ITEMS {
            let path = format!("/item{n}");
            admit(&mut items, &ItemKey::new(":1.7", &path), ":1.7");
        }
        assert_eq!(
            items.len(),
            MAX_ITEMS_PER_OWNER,
            "one connection holds {} of {MAX_ITEMS} slots",
            items.len()
        );
        // The rows it did get are its own to repeat: re-registering one is how
        // an item that fell out of reach says it is back, so a peer at its
        // share must still be able to refresh what it holds.
        assert_eq!(
            admit(&mut items, &ItemKey::new(":1.7", "/item0"), ":1.7"),
            Admission::Known
        );
        // And the share one connection holds is not the tray: the next peer is
        // still admitted.
        assert_eq!(
            admit(&mut items, &ItemKey::new(":1.8", "/item"), ":1.8"),
            Admission::Added
        );
        assert_eq!(items.len(), MAX_ITEMS_PER_OWNER + 1);
    }

    #[test]
    fn signals_from_unique_sender_resolve_well_known_tray_registrations() {
        let mut items = Vec::new();
        let well_known_key = ItemKey::new("org.kde.StatusNotifierItem-100-1", DEFAULT_PATH);
        assert_eq!(
            admit(&mut items, &well_known_key, ":1.42"),
            Admission::Added
        );
        // D-Bus signals always carry the unique bus name (`:1.42`), never the
        // well-known name.
        assert_eq!(
            matching_signal_keys(&items, ":1.42", DEFAULT_PATH),
            vec![well_known_key.clone()]
        );
        // Unrelated senders or paths must not match.
        assert!(matching_signal_keys(&items, ":1.99", DEFAULT_PATH).is_empty());
        assert!(matching_signal_keys(&items, ":1.42", "/Other").is_empty());
    }

    /// A `NameOwnerChanged` handing a well-known item name to a new
    /// connection is a transfer, not a death: the registry row follows the
    /// new unique name, so the new owner's signals match and the old
    /// owner's no longer do. A name nobody registered under, and an empty
    /// new owner (a death, handled by `drop_owner`), change nothing.
    #[test]
    fn an_owner_transfer_remaps_signal_matching() {
        let mut items = Vec::new();
        let well_known_key = ItemKey::new("org.kde.StatusNotifierItem-100-1", DEFAULT_PATH);
        admit(&mut items, &well_known_key, ":1.42");

        assert!(transfer_owner(
            &mut items,
            "org.kde.StatusNotifierItem-100-1",
            ":1.99"
        ));
        assert_eq!(
            matching_signal_keys(&items, ":1.99", DEFAULT_PATH),
            vec![well_known_key.clone()],
            "the new owner's signals resolve the item"
        );
        assert!(
            matching_signal_keys(&items, ":1.42", DEFAULT_PATH).is_empty(),
            "the old owner's signals no longer do"
        );

        assert!(!transfer_owner(
            &mut items,
            "org.example.NeverHeardOf",
            ":1.7"
        ));
        assert!(!transfer_owner(
            &mut items,
            "org.kde.StatusNotifierItem-100-1",
            ""
        ));
        assert_eq!(
            matching_signal_keys(&items, ":1.99", DEFAULT_PATH),
            vec![well_known_key]
        );
    }

    /// A signal burst for one item is one command, and a registration arriving
    /// behind a signal upgrades the waiting entry rather than queueing a second
    /// one — the forced fetch is the whole point of a re-registration.
    #[test]
    fn per_item_changes_are_coalesced_and_keep_the_force() {
        let pending: PendingItems = std::sync::Arc::default();
        let (commands, inbox) = mpsc::channel();
        let key = ItemKey::new(":1.7", "/item");
        queue_item_change(&pending, &commands, key.clone(), false);
        // The command was already sent when this arrives; the upgrade lives
        // in the pending map until the worker takes it.
        queue_item_change(&pending, &commands, key.clone(), true);
        queue_item_change(&pending, &commands, key.clone(), false);
        assert!(
            matches!(
                inbox.try_recv(),
                Ok(Command::ItemChanged { force: false, .. })
            ),
            "the burst is one command"
        );
        assert!(inbox.try_recv().is_err(), "one command per key");
        // What the worker does when it handles the command: the stored bit
        // carries the registration that arrived after the send.
        assert!(
            take_item_force(&pending, &key, false),
            "a registration behind a signal must still force the fetch"
        );
        // And the next signal queues again rather than being eaten by a stale
        // slot.
        queue_item_change(&pending, &commands, key, false);
        assert!(matches!(
            inbox.try_recv(),
            Ok(Command::ItemChanged { force: false, .. })
        ));
    }

    /// A burst of `LayoutUpdated` signals for one menu is one command, and
    /// distinct `(sender, menu_path)` pairs keep their own slots; the worker
    /// takes the pair out when it handles it, and the set is capped so even
    /// an unfiltered peer cannot grow the queue without bound.
    #[test]
    fn layout_updates_are_coalesced_by_sender_and_menu_path() {
        let pending: PendingLayouts = std::sync::Arc::default();
        let (commands, inbox) = mpsc::channel();
        queue_layout_update(
            &pending,
            &commands,
            ":1.7".to_owned(),
            "/MenuBar".to_owned(),
        );
        queue_layout_update(
            &pending,
            &commands,
            ":1.7".to_owned(),
            "/MenuBar".to_owned(),
        );
        queue_layout_update(
            &pending,
            &commands,
            ":1.8".to_owned(),
            "/MenuBar".to_owned(),
        );
        queue_layout_update(&pending, &commands, ":1.7".to_owned(), "/Other".to_owned());
        assert!(matches!(
            inbox.try_recv(),
            Ok(Command::LayoutUpdated { sender, menu_path })
                if sender == ":1.7" && menu_path == "/MenuBar"
        ));
        assert!(matches!(
            inbox.try_recv(),
            Ok(Command::LayoutUpdated { sender, menu_path })
                if sender == ":1.8" && menu_path == "/MenuBar"
        ));
        assert!(matches!(
            inbox.try_recv(),
            Ok(Command::LayoutUpdated { sender, menu_path })
                if sender == ":1.7" && menu_path == "/Other"
        ));
        assert!(inbox.try_recv().is_err(), "the repeat was coalesced");

        assert!(take_layout_update(&pending, ":1.7", "/MenuBar"));
        assert!(!take_layout_update(&pending, ":1.7", "/MenuBar"));
        queue_layout_update(
            &pending,
            &commands,
            ":1.7".to_owned(),
            "/MenuBar".to_owned(),
        );
        assert!(
            matches!(inbox.try_recv(), Ok(Command::LayoutUpdated { .. })),
            "once handled, the next change queues again"
        );

        // Past the ceiling a fresh pair is dropped rather than growing the set
        // without bound; taking a pending pair frees a slot for a later one.
        let pending: PendingLayouts = std::sync::Arc::default();
        let (commands, inbox) = mpsc::channel();
        for n in 0..MAX_PENDING_LAYOUTS {
            queue_layout_update(&pending, &commands, format!(":1.{n}"), "/Menu".to_owned());
        }
        assert_eq!(
            pending.lock().expect("the pending layouts").len(),
            MAX_PENDING_LAYOUTS
        );
        queue_layout_update(&pending, &commands, ":1.999".to_owned(), "/Menu".to_owned());
        assert_eq!(
            inbox.try_iter().count(),
            MAX_PENDING_LAYOUTS,
            "the set and queue are both capped"
        );
        assert!(take_layout_update(&pending, ":1.0", "/Menu"));
        queue_layout_update(&pending, &commands, ":1.999".to_owned(), "/Menu".to_owned());
        assert_eq!(
            pending.lock().expect("the pending layouts").len(),
            MAX_PENDING_LAYOUTS,
            "a drained slot admits the next pair"
        );
    }

    /// Repeat registrations for one key coalesce while a `Register` is
    /// waiting; a first admission is never coalesced away, and once the worker
    /// takes the key out the next repeat queues again.
    #[test]
    fn repeat_registrations_are_coalesced_per_key() {
        let pending: PendingRegisters = std::sync::Arc::default();
        let (commands, inbox) = mpsc::channel();
        let key = ItemKey::new("org.kde.StatusNotifierItem-1", DEFAULT_PATH);
        queue_register(&pending, &commands, key.clone(), false);
        queue_register(&pending, &commands, key.clone(), true);
        queue_register(&pending, &commands, key.clone(), true);
        assert!(matches!(
            inbox.try_recv(),
            Ok(Command::Register { key: got }) if got == key
        ));
        assert!(
            inbox.try_recv().is_err(),
            "repeats coalesced into the first Register"
        );

        // The worker handles the command: the slot frees.
        assert!(take_pending_register(&pending, &key));
        assert!(!take_pending_register(&pending, &key));

        // A repeat now queues again, and the next repeat coalesces behind it.
        queue_register(&pending, &commands, key.clone(), true);
        queue_register(&pending, &commands, key.clone(), true);
        assert!(matches!(
            inbox.try_recv(),
            Ok(Command::Register { key: got }) if got == key
        ));
        assert!(inbox.try_recv().is_err());

        // A first admission is queued even while the key is pending: it must
        // not be lost behind a command a NameLost may have overtaken.
        queue_register(&pending, &commands, key.clone(), false);
        assert!(matches!(
            inbox.try_recv(),
            Ok(Command::Register { key: got }) if got == key
        ));
        assert!(inbox.try_recv().is_err());
    }

    /// The coalescing timer's seam, without a worker: a throttled change
    /// deferred into its slot joins a burst silently, a registration
    /// behind it wakes the worker at once, and the flush takes exactly
    /// what has fallen due — the burst is one deferred refresh either
    /// way, and a forced refresh never waits out the interval.
    #[test]
    fn a_deferred_burst_is_one_refresh_and_a_force_wakes_it() {
        let pending: PendingItems = std::sync::Arc::default();
        let (commands, inbox) = mpsc::channel();
        let key = ItemKey::new(":1.7", "/item");
        let now = std::time::Instant::now();
        let due = now + MIN_REFRESH_INTERVAL;

        // A signal queues its command; the worker takes it, finds the
        // refresh throttled, and defers it to the due instant.
        queue_item_change(&pending, &commands, key.clone(), false);
        assert!(matches!(
            inbox.try_recv(),
            Ok(Command::ItemChanged { force: false, .. })
        ));
        assert!(!take_item_force(&pending, &key, false));
        defer_item_change(&pending, &key, false, due);
        assert_eq!(earliest_pending_due(&pending), Some(due));

        // The rest of the burst joins the deferred slot: no commands, and
        // the due instant is the one the timer already waits on.
        queue_item_change(&pending, &commands, key.clone(), false);
        queue_item_change(&pending, &commands, key.clone(), false);
        assert!(
            inbox.try_recv().is_err(),
            "a burst behind a deferred refresh queues nothing"
        );
        assert_eq!(earliest_pending_due(&pending), Some(due));

        // Nothing is due before the instant, and the slot survives.
        assert!(
            take_due_changes(&pending, now).is_empty(),
            "not yet due is not flushed"
        );
        assert_eq!(earliest_pending_due(&pending), Some(due));

        // At the instant the flush takes it, once, with its slot emptied.
        let flushed = take_due_changes(&pending, due);
        assert_eq!(
            flushed,
            vec![(
                key.clone(),
                PendingChange {
                    force: false,
                    due: Some(due)
                }
            )],
            "the burst flushes as the one deferred refresh"
        );
        assert_eq!(earliest_pending_due(&pending), None);

        // Defer again, then a registration behind it: the upgrade clears
        // the due instant and queues the forced command at once, so the
        // throttle is bypassed rather than waited out.
        defer_item_change(&pending, &key, false, due);
        queue_item_change(&pending, &commands, key.clone(), true);
        assert!(
            matches!(
                inbox.try_recv(),
                Ok(Command::ItemChanged { force: true, .. })
            ),
            "a force behind a deferred refresh wakes the worker now"
        );
        assert_eq!(
            earliest_pending_due(&pending),
            None,
            "and nothing is left waiting on the timer"
        );
        assert!(
            take_item_force(&pending, &key, false),
            "the flushed change still carries the force"
        );
    }

    /// The async deadline behind the watcher's ownership check answers a
    /// future that settles inside it and refuses one that does not —
    /// bounded in poll time, not in however long the bus takes.
    #[test]
    fn an_async_call_past_its_deadline_is_refused() {
        let ready = crate::dbus::sync::block_on(bounded_await(
            std::time::Duration::from_secs(5),
            std::future::ready(7u32),
        ));
        assert_eq!(ready, Some(7));

        let started = std::time::Instant::now();
        let wedged = crate::dbus::sync::block_on(bounded_await(
            std::time::Duration::from_millis(20),
            std::future::pending::<u32>(),
        ));
        assert_eq!(wedged, None, "past the deadline is no answer");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "and the refusal comes at the deadline, not at the call's leisure"
        );
    }

    /// A fast reply cancels its entry on the shared deadline wheel, so it
    /// leaves no sleeping thread behind. Pending once forces `bounded_await`
    /// to arm a deadline, as a real bus wait would, before it answers.
    #[test]
    fn a_fast_reply_clears_its_deadline_entry() {
        struct PendingOnce(bool);
        impl std::future::Future for PendingOnce {
            type Output = u32;
            fn poll(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<u32> {
                if self.0 {
                    std::task::Poll::Ready(42)
                } else {
                    self.0 = true;
                    cx.waker().wake_by_ref();
                    std::task::Poll::Pending
                }
            }
        }

        let answered = crate::dbus::sync::block_on(bounded_await(
            // Long enough that a leaked entry is unmistakable against the
            // other tests' short deadlines.
            std::time::Duration::from_secs(30),
            PendingOnce(false),
        ));
        assert_eq!(answered, Some(42));

        let far = std::time::Instant::now() + std::time::Duration::from_secs(1);
        let timer = deadline_timer().expect("the shared timer starts for tests");
        let long_lived = crate::dbus_util::lock_unpoisoned(&timer.wheel)
            .entries
            .keys()
            .filter(|(at, _)| *at > far)
            .count();
        assert_eq!(long_lived, 0, "the settled await left no deadline behind");
    }

    /// A signal inside [`MIN_REFRESH_INTERVAL`] of the last refresh is
    /// throttled; one outside it, and a first refresh with no stamp at all,
    /// are not. The stamp is `None` until the first successful refresh,
    /// which is what lets a new item be read on its first signal.
    #[test]
    fn a_refresh_inside_the_interval_is_throttled() {
        assert!(
            !refresh_throttled(&None),
            "never refreshed is never throttled"
        );
        assert!(
            refresh_throttled(&Some(std::time::Instant::now())),
            "just refreshed is throttled"
        );
        assert!(
            !refresh_throttled(&Some(
                std::time::Instant::now()
                    - MIN_REFRESH_INTERVAL
                    - std::time::Duration::from_secs(1)
            )),
            "past the interval is not throttled"
        );
    }

    /// A scalable icon scores best at every size, so it is the one a plain
    /// theme lookup answers — and a theme's SVG is tens of kilobytes of base64
    /// in the message that carries it, where the size-matched PNG behind it is
    /// a handful. The name resolves to a candidate that fits the message, not
    /// to the first answer.
    #[test]
    fn a_named_icon_over_the_message_budget_falls_to_the_png_behind_it() {
        let dir =
            std::env::temp_dir().join(format!("viewport-tray-icon-budget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let scalable = dir.join("scalable/apps");
        let sized = dir.join("22x22/apps");
        std::fs::create_dir_all(&scalable).expect("the scalable directory");
        std::fs::create_dir_all(&sized).expect("the sized directory");
        // Over the 32 KiB icon budget once base64'd, and a fine SVG otherwise.
        let mut svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\">".to_vec();
        svg.resize(40 * 1024, b' ');
        svg.extend_from_slice(b"</svg>");
        std::fs::write(scalable.join("viewport-test-tray.svg"), &svg).expect("the SVG");
        std::fs::write(
            sized.join("viewport-test-tray.png"),
            b"\x89PNG\r\n\x1a\nsmall",
        )
        .expect("the PNG");

        let mut icons: HashMap<IconCacheKey, String> = HashMap::new();
        let mut bytes = 0usize;
        let mut names: HashMap<IconNameKey, IconCacheKey> = HashMap::new();
        let url = icon_by_name_cached(
            &mut icons,
            &mut bytes,
            &mut names,
            "hicolor",
            "viewport-test-tray",
            dir.to_str().expect("a UTF-8 path"),
        )
        .expect("an icon");

        assert!(
            url.len() <= 32 * 1024,
            "{} bytes of base64 in one tray message",
            url.len()
        );
        assert!(
            url.starts_with("data:image/png;base64,"),
            "the png behind the SVG, not the SVG: {url:.40}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A name that has resolved once is not walked for again: the name cache
    /// is consulted before any theme directory is touched, and a file that
    /// cannot even be stat'ed — deleted, or unreadable here — is not evidence
    /// against the picture already on the bar, so the cached answer stands
    /// rather than the item losing its icon. That is the lookup an item
    /// flipping its status back and forth between two names makes for as long
    /// as it runs.
    #[test]
    fn a_resolved_name_is_not_walked_for_again() {
        let dir =
            std::env::temp_dir().join(format!("viewport-tray-icon-name-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sized = dir.join("22x22/apps");
        std::fs::create_dir_all(&sized).expect("the sized directory");
        std::fs::write(
            sized.join("viewport-test-tray.png"),
            b"\x89PNG\r\n\x1a\nsmall",
        )
        .expect("the PNG");

        let mut icons: HashMap<IconCacheKey, String> = HashMap::new();
        let mut bytes = 0usize;
        let mut names: HashMap<IconNameKey, IconCacheKey> = HashMap::new();
        let theme_path = dir.to_str().expect("a UTF-8 path").to_owned();
        let first = icon_by_name_cached(
            &mut icons,
            &mut bytes,
            &mut names,
            "hicolor",
            "viewport-test-tray",
            &theme_path,
        )
        .expect("an icon");
        assert_eq!(names.len(), 1, "the name is remembered where it resolved");

        // The files the walk needed are gone; the cache alone answers now.
        let _ = std::fs::remove_dir_all(&dir);
        let second = icon_by_name_cached(
            &mut icons,
            &mut bytes,
            &mut names,
            "hicolor",
            "viewport-test-tray",
            &theme_path,
        )
        .expect("the cached icon");
        assert_eq!(second, first, "the same URL, answered without a walk");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An icon file updated in place — the same path, different bytes — is not
    /// the icon the cache is holding: the name is re-checked against the file
    /// it resolved to, found to describe something else, and resolved again.
    /// Keyed on names alone (what this did before), the old bytes were served
    /// for the rest of the session, through any number of theme updates and
    /// package installs.
    #[test]
    fn a_file_rewritten_in_place_is_resolved_again() {
        let dir = std::env::temp_dir().join(format!(
            "viewport-tray-icon-revalidate-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let sized = dir.join("22x22/apps");
        std::fs::create_dir_all(&sized).expect("the sized directory");
        let file = sized.join("viewport-test-tray.png");
        let first_bytes = b"\x89PNG\r\n\x1a\nsmall".to_vec();
        std::fs::write(&file, &first_bytes).expect("the PNG");

        let mut icons: HashMap<IconCacheKey, String> = HashMap::new();
        let mut bytes = 0usize;
        let mut names: HashMap<IconNameKey, IconCacheKey> = HashMap::new();
        let theme_path = dir.to_str().expect("a UTF-8 path").to_owned();
        let first = icon_by_name_cached(
            &mut icons,
            &mut bytes,
            &mut names,
            "hicolor",
            "viewport-test-tray",
            &theme_path,
        )
        .expect("an icon");
        assert_eq!(names.len(), 1, "the name is remembered where it resolved");

        // The same path, holding something else: a theme regenerating an icon,
        // a package installing over one. The length moves too, so this does not
        // depend on the filesystem's timestamp granularity.
        let second_bytes = b"\x89PNG\r\n\x1a\nsecond, longer payload".to_vec();
        assert_ne!(first_bytes.len(), second_bytes.len());
        std::fs::write(&file, &second_bytes).expect("the rewritten PNG");

        let second = icon_by_name_cached(
            &mut icons,
            &mut bytes,
            &mut names,
            "hicolor",
            "viewport-test-tray",
            &theme_path,
        )
        .expect("the new icon");
        assert_ne!(
            second, first,
            "the rewritten file is the icon now, not the cached one"
        );

        // And the cache holds the file that is there: the name points at the
        // new identity, and the URL under the old one is gone.
        let key = icon_cache_key(&file).expect("the file's identity");
        assert_eq!(
            names.get(&(
                "viewport-test-tray".to_owned(),
                theme_path.clone(),
                "hicolor".to_owned()
            )),
            Some(&key)
        );
        assert_eq!(icons.get(&key), Some(&second));
        assert_eq!(
            bytes,
            second.len(),
            "the replaced entry's bytes were credited back"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The snapshot is one message, so the icons in it share one budget: an
    /// item past it is sent without an icon rather than the message growing
    /// with the number of applications on the bus.
    #[test]
    fn a_snapshot_stops_carrying_icons_at_its_budget() {
        let item = |id: &str, icon: String| TrayItem {
            id: id.to_owned(),
            title: String::new(),
            status: "active".to_owned(),
            icon,
            tooltip: String::new(),
            is_menu: false,
            has_menu: false,
        };
        // Three icons of half the snapshot budget: the first two fit, the
        // third does not, and the item after them has nothing to charge.
        let big = "x".repeat(MAX_SNAPSHOT_ICON_BYTES / 2);
        let items = snapshot(vec![
            item("a", big.clone()),
            item("b", big.clone()),
            item("c", big),
            item("d", String::new()),
        ]);
        assert_eq!(items.len(), 4, "every item is still sent");
        assert_eq!(items[0].icon.len(), MAX_SNAPSHOT_ICON_BYTES / 2);
        assert_eq!(items[1].icon.len(), MAX_SNAPSHOT_ICON_BYTES / 2);
        assert!(items[2].icon.is_empty(), "past the snapshot budget");
        assert!(items[3].icon.is_empty());
        assert_eq!(items[2].id, "c", "the row keeps its identity");
    }

    #[test]
    fn an_icon_cache_key_follows_the_resolved_file() {
        let dir =
            std::env::temp_dir().join(format!("viewport-tray-icon-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temporary directory");
        let file = dir.join("icon.png");
        std::fs::write(&file, b"not really a png").expect("temporary icon");

        let roundabout = dir.join(".").join("icon.png");
        assert_eq!(icon_cache_key(&file), icon_cache_key(&roundabout));

        std::fs::remove_dir_all(&dir).ok();
    }

    fn pixmap_variant(pixmaps: Vec<(i32, i32, Vec<u8>)>) -> zbus::OwnedVariant {
        zbus::OwnedVariant::try_from(zbus::Variant::from(pixmaps)).expect("pixmap variant")
    }

    /// A well-formed pixmap becomes a data URL.
    #[test]
    fn a_well_formed_pixmap_becomes_a_data_url() {
        let url = pixmap_url(pixmap_variant(vec![(2, 2, vec![0xff; 16])])).expect("a data URL");
        assert!(url.starts_with("data:image/png;base64,"));
    }

    /// More entries than the cap is refused whole, before any of them is
    /// looked at: the count is app-controlled and the scan is per-pixmap work.
    #[test]
    fn a_pixmap_list_beyond_the_count_cap_is_refused() {
        let pixmaps = (0..MAX_PIXMAPS + 1)
            .map(|_| (1, 1, vec![0xff; 4]))
            .collect();
        assert_eq!(pixmap_url(pixmap_variant(pixmaps)), None);
    }

    /// ARGB bytes past the total cap are refused whole even when every entry
    /// is individually well-formed and under the per-pixmap limits.
    #[test]
    fn pixmaps_beyond_the_total_byte_cap_are_refused() {
        // Two 2048x1024 pixmaps and a 1x1 tail: each of the pair is exactly
        // MAX_PIXMAP_TOTAL_BYTES / 2 and each passes the encoder's own
        // per-pixmap cap, but together they exceed what one property may
        // carry. (Two halves alone sum to exactly the cap, which is allowed.)
        let half = vec![0u8; MAX_PIXMAP_TOTAL_BYTES / 2];
        let pixmaps = vec![
            (2048, 1024, half.clone()),
            (2048, 1024, half),
            (1, 1, vec![0; 4]),
        ];
        assert_eq!(pixmap_url(pixmap_variant(pixmaps)), None);
    }

    /// The source of one top-level function, for the guards below: neither the
    /// order of the caps nor a field that is never read is visible at runtime,
    /// so both are pinned against the source the way `idle.rs` pins the loop.
    fn function_body<'a>(source: &'a str, signature: &str) -> &'a str {
        let start = source.find(signature).expect("the function");
        let rest = &source[start..];
        let end = rest.find("\n}\n").expect("the end of the function");
        &rest[..end]
    }

    /// Both caps are read off the value as it arrived. An oversized list
    /// answers `None` either way, so only the source can show the difference —
    /// and it is the whole point: cloning the variant is a copy of every byte
    /// the application published, so the peak is twice a payload the caps
    /// exist to refuse.
    #[test]
    fn the_pixmap_caps_are_decided_before_the_payload_is_copied() {
        let body = function_body(include_str!("tray.rs"), "fn pixmap_url(");
        assert!(
            !body.contains("clone"),
            "pixmap_url must not copy the value: the caps are read off a borrow"
        );
        let caps = body
            .find("pixmap_list_within_caps")
            .expect("the caps check, by name");
        let copy = body
            .find("<Vec<(i32, i32, Vec<u8>)>>::try_from")
            .expect("the conversion that materialises the list");
        assert!(
            caps < copy,
            "the caps must be decided before the list is materialised"
        );
        // And the caps themselves are read off the borrow, in the one
        // helper every clone-or-materialise path runs first.
        let helper = function_body(include_str!("tray.rs"), "fn pixmap_list_within_caps(");
        assert!(
            helper.contains("MAX_PIXMAPS") && helper.contains("MAX_PIXMAP_TOTAL_BYTES"),
            "both caps are decided off the borrowed list"
        );
        assert!(
            !helper.contains("clone") && !helper.contains("Vec<(i32, i32, Vec<u8>)>"),
            "the caps helper copies nothing"
        );
    }

    /// `fetched_from` carries a pixmap variant into the `Fetched` only
    /// within the caps, decided off the borrow first: an over-cap list is
    /// refused whole — count first, then bytes — and nothing of it is
    /// cloned in, while an honest item's pixmaps arrive exactly as they
    /// did. The tooltip's variant is never carried at all.
    #[test]
    fn an_over_cap_pixmap_is_refused_before_it_is_copied_in() {
        let source = function_body(include_str!("tray.rs"), "fn fetched_from(");
        assert!(
            source.contains("pixmap_list_within_caps"),
            "fetched_from decides the caps before carrying a pixmap"
        );
        assert!(
            !source.contains("get(\"IconPixmap\").cloned")
                && !source.contains("get(\"AttentionIconPixmap\").cloned")
                && !source.contains("get(\"ToolTip\").cloned"),
            "no pixmap or tooltip variant is cloned in uncapped"
        );

        let over_count: Vec<(i32, i32, Vec<u8>)> = (0..MAX_PIXMAPS + 1)
            .map(|_| (1, 1, vec![0xff; 4]))
            .collect();
        let mut values: HashMap<String, zbus::OwnedVariant> = HashMap::new();
        values.insert("IconPixmap".to_owned(), pixmap_variant(over_count));
        values.insert(
            "AttentionIconPixmap".to_owned(),
            pixmap_variant(vec![(2, 2, vec![0xff; 16])]),
        );
        let fetched = fetched_from(&values);
        assert!(
            fetched.icon_pixmap.is_none(),
            "past the count cap, nothing is carried in"
        );
        assert!(
            fetched.attention_icon_pixmap.is_some(),
            "a within-cap sibling is carried exactly as before"
        );

        let half = vec![0u8; MAX_PIXMAP_TOTAL_BYTES / 2];
        let mut values: HashMap<String, zbus::OwnedVariant> = HashMap::new();
        values.insert(
            "IconPixmap".to_owned(),
            pixmap_variant(vec![(1, 1, vec![0; 4])]),
        );
        values.insert(
            "AttentionIconPixmap".to_owned(),
            pixmap_variant(vec![
                (2048, 1024, half.clone()),
                (2048, 1024, half),
                (1, 1, vec![0; 4]),
            ]),
        );
        let fetched = fetched_from(&values);
        assert!(
            fetched.attention_icon_pixmap.is_none(),
            "past the byte cap, nothing is carried in"
        );
        assert!(
            fetched.icon_pixmap.is_some(),
            "and the honest property beside it still arrives"
        );
    }

    /// A tooltip is drawn as its title and body; its middle field is a pixmap
    /// array nothing reads. Deserialising it copies an app-controlled payload
    /// for nothing, so it is skipped rather than materialised.
    #[test]
    fn the_tooltip_does_not_materialise_its_pixmap_array() {
        let body = function_body(include_str!("tray.rs"), "fn tooltip(");
        assert!(
            !body.contains("clone"),
            "tooltip must not copy the value: the text is read off a borrow"
        );
        assert!(
            !body.contains("Vec<(i32, i32, Vec<u8>)>"),
            "the tooltip's pixmap array is not materialised"
        );
    }

    /// Malformed ARGB data — short, long, zero or negative dimensions, or
    /// dimensions whose pixel count overflows — never panics and never
    /// yields a URL. A malformed sibling does not sink a well-formed one.
    #[test]
    fn malformed_argb_is_skipped_without_panicking() {
        let short = pixmap_variant(vec![(16, 16, vec![0; 4])]);
        assert_eq!(pixmap_url(short), None, "short ARGB");

        let long = pixmap_variant(vec![(2, 2, vec![0; 17])]);
        assert_eq!(pixmap_url(long), None, "trailing ARGB bytes");

        let zero = pixmap_variant(vec![(0, 4, Vec::new()), (4, 0, Vec::new())]);
        assert_eq!(pixmap_url(zero), None, "zero dimensions");

        let negative = pixmap_variant(vec![(-1, 4, Vec::new()), (4, -1, Vec::new())]);
        assert_eq!(pixmap_url(negative), None, "negative dimensions");

        let overflow = pixmap_variant(vec![(i32::MAX, i32::MAX, Vec::new())]);
        assert_eq!(pixmap_url(overflow), None, "overflowing dimensions");

        let mixed = pixmap_variant(vec![
            (i32::MAX, i32::MAX, Vec::new()),
            (16, 16, vec![0; 4]),
            (2, 2, vec![0xff; 16]),
        ]);
        assert!(
            pixmap_url(mixed).is_some(),
            "the well-formed pixmap survives its malformed siblings"
        );
    }

    /// A pixmap past the encoder's dimension cap is filtered there, not
    /// encoded whole: the tray layer forwards it and the encoder refuses it.
    #[test]
    fn an_oversized_pixmap_is_not_encoded_whole() {
        let wide = pixmap_variant(vec![(
            crate::icon::MAX_PIXMAP_DIM + 1,
            1,
            vec![0; (crate::icon::MAX_PIXMAP_DIM + 1) as usize * 4],
        )]);
        assert_eq!(pixmap_url(wide), None);
    }

    fn menu_node(id: i32, label: &str, children: Vec<zbus::OwnedVariant>) -> zbus::OwnedVariant {
        menu_node_visible(id, label, true, children)
    }

    fn menu_node_visible(
        id: i32,
        label: &str,
        visible: bool,
        children: Vec<zbus::OwnedVariant>,
    ) -> zbus::OwnedVariant {
        let mut props: HashMap<String, zbus::OwnedVariant> = HashMap::new();
        props.insert(
            "label".to_owned(),
            zbus::OwnedVariant::try_from(zbus::Variant::from(label.to_owned())).expect("label"),
        );
        props.insert(
            "visible".to_owned(),
            zbus::OwnedVariant::try_from(zbus::Variant::from(visible)).expect("visible"),
        );
        zbus::OwnedVariant::try_from(zbus::Variant::from((id, props, children))).expect("menu node")
    }

    /// One menu row carrying its own PNG as `icon-data`.
    fn menu_node_with_icon(id: i32, label: &str, png: Vec<u8>) -> zbus::OwnedVariant {
        let mut props: HashMap<String, zbus::OwnedVariant> = HashMap::new();
        props.insert(
            "label".to_owned(),
            zbus::OwnedVariant::try_from(zbus::Variant::from(label.to_owned())).expect("label"),
        );
        props.insert(
            "icon-data".to_owned(),
            zbus::OwnedVariant::try_from(zbus::Variant::from(png)).expect("icon-data"),
        );
        zbus::OwnedVariant::try_from(zbus::Variant::from((
            id,
            props,
            Vec::<zbus::OwnedVariant>::new(),
        )))
        .expect("menu node")
    }

    /// The icon bytes of every row in one menu message are charged against
    /// one total: a layout whose rows each carry a PNG at the per-icon URL
    /// budget is stopped at [`MAX_MENU_ICON_BYTES`] of URLs, and rows past it
    /// are sent without an icon rather than cut.
    #[test]
    fn a_menus_icon_bytes_are_capped_as_a_total() {
        // A PNG whose data URL is just under the per-icon budget: small
        // enough to pass `png_data_url`, large enough that a handful of
        // rows spend the whole total.
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.resize(20 * 1024, 0);
        let url = crate::icon::png_data_url(&png).expect("a menu icon under the per-icon budget");
        let rows_needed = MAX_MENU_ICON_BYTES / url.len() + 2;
        let children: Vec<_> = (0..rows_needed)
            .map(|n| menu_node_with_icon(1000 + n as i32, "row", png.clone()))
            .collect();

        let items = menu_items_from(&children);

        fn icon_bytes_of(items: &[viewport_ipc::event::TrayMenuItem]) -> usize {
            items
                .iter()
                .map(|item| item.icon.len() + icon_bytes_of(&item.children))
                .sum()
        }
        assert_eq!(items.len(), rows_needed, "every row is still sent");
        assert!(
            icon_bytes_of(&items) <= MAX_MENU_ICON_BYTES,
            "{} bytes of icon URLs in one message",
            icon_bytes_of(&items)
        );
        assert!(
            items.last().expect("a tail row").icon.is_empty(),
            "the row past the total keeps its label and loses its icon"
        );
    }

    /// Rebuilding a menu from a fresh layout keeps the application's ids:
    /// they are the identity a click is routed by, so a rebuilt menu must
    /// carry the same ids for the same rows. An icon change is that rebuild:
    /// the icon is re-resolved, the ids are not reassigned.
    #[test]
    fn menu_item_ids_survive_a_rebuild() {
        let children = vec![
            menu_node(7, "Open", vec![menu_node(8, "Copy", Vec::new())]),
            menu_node(9, "Quit", Vec::new()),
        ];

        let first = menu_items_from(&children);
        let second = menu_items_from(&children);

        fn ids_of(items: &[viewport_ipc::event::TrayMenuItem]) -> Vec<i32> {
            items
                .iter()
                .flat_map(|item| {
                    let mut ids = vec![item.id];
                    ids.extend(ids_of(&item.children));
                    ids
                })
                .collect()
        }

        assert_eq!(ids_of(&first), vec![7, 8, 9]);
        assert_eq!(ids_of(&second), vec![7, 8, 9], "a rebuild keeps its ids");
    }

    /// An invisible row is not shown and does not pass its children through,
    /// but it is still charged against the menu budget: a tree of hidden
    /// rows must not be able to hide unbounded work from the cap.
    #[test]
    fn invisible_menu_rows_still_count_against_the_budget() {
        // 600 invisible rows followed by a visible one: the cap is 512, so
        // the budget is spent hiding rows and the visible tail is never
        // reached. Charged before the visibility check, a hidden row costs
        // the same as a shown one; charged after, as this used to be, the
        // tail would survive and this test would fail.
        let mut children: Vec<_> = (0..600)
            .map(|n| menu_node_visible(1000 + n, "hidden", false, Vec::new()))
            .collect();
        children.push(menu_node(2000, "tail", Vec::new()));

        let items = menu_items_from(&children);
        assert!(
            items.is_empty(),
            "the visible tail behind 600 hidden rows must be cut off by the budget"
        );

        // And a hidden row's children do not leak through it.
        let hidden: Vec<_> = (0..600)
            .map(|n| menu_node_visible(1000 + n, "hidden", false, Vec::new()))
            .collect();
        let children = vec![menu_node(1, "parent", hidden)];
        let items = menu_items_from(&children);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, 1);
        assert!(
            items[0].children.is_empty(),
            "invisible children are not shown"
        );
    }

    /// Depth past the cap yields no rows rather than unbounded recursion.
    #[test]
    fn a_menu_deeper_than_the_cap_is_cut_off() {
        fn nested(depth: usize) -> zbus::OwnedVariant {
            if depth == 0 {
                menu_node(1, "leaf", Vec::new())
            } else {
                menu_node(1, "level", vec![nested(depth - 1)])
            }
        }
        let children = vec![nested(40)];

        let items = menu_items_from(&children);
        fn depth_of(items: &[viewport_ipc::event::TrayMenuItem]) -> usize {
            items
                .iter()
                .map(|item| 1 + depth_of(&item.children))
                .max()
                .unwrap_or(0)
        }
        assert!(depth_of(&items) <= 16, "depth {}", depth_of(&items));
    }

    /// Malformed menu nodes are charged against the budget too: a layout
    /// holding more junk than the row cap, followed by one well-formed
    /// row, yields nothing — the junk cannot be walked for free to reach
    /// the tail.
    #[test]
    fn malformed_menu_rows_still_count_against_the_budget() {
        let junk =
            zbus::OwnedVariant::try_from(zbus::Variant::from(1u32)).expect("a malformed node");
        let mut children: Vec<_> = (0..600).map(|_| junk.clone()).collect();
        children.push(menu_node(2000, "tail", Vec::new()));

        let items = menu_items_from(&children);
        assert!(
            items.is_empty(),
            "600 malformed rows must spend the 512-row budget before the tail"
        );
    }

    /// Re-inserting an icon under the same cache key replaces it: the
    /// byte total tracks the live values, not every value ever inserted,
    /// so a refreshed icon cannot evict the whole cache by double-count.
    #[test]
    fn replacing_a_cached_icon_does_not_double_count_its_bytes() {
        let key = (std::path::PathBuf::from("/icons/a.png"), 4u64, 0u128);
        let mut icons: HashMap<IconCacheKey, String> = HashMap::new();
        let mut bytes = 0usize;
        cache_icon(&mut icons, &mut bytes, key.clone(), "aaaa".to_owned());
        assert_eq!(bytes, 4);
        cache_icon(&mut icons, &mut bytes, key, "bbbbbb".to_owned());
        assert_eq!(icons.len(), 1);
        assert_eq!(bytes, 6, "the replaced value's bytes, not 4 + 6");
        assert_eq!(icons.values().next().map(String::as_str), Some("bbbbbb"));
    }

    /// Changing an item's icon (a status flip, a refresh) rebuilds its
    /// menu from a fresh layout: the new layout's ids are carried, the
    /// old layout's are gone, and an unchanged layout through the same
    /// rebuild keeps stable ids. Menu ids are the application's own, so
    /// the tray must neither invent nor reshuffle them.
    #[test]
    fn an_icon_change_rebuilds_the_menu_with_the_new_layouts_ids() {
        let before = vec![
            menu_node(7, "Open", Vec::new()),
            menu_node(9, "Quit", Vec::new()),
        ];
        let after = vec![
            menu_node(11, "Resume", Vec::new()),
            menu_node(9, "Quit", Vec::new()),
            menu_node(12, "Settings", vec![menu_node(13, "Audio", Vec::new())]),
        ];

        let first = menu_items_from(&before);
        let rebuilt = menu_items_from(&after);
        let unchanged = menu_items_from(&after);

        fn ids_of(items: &[viewport_ipc::event::TrayMenuItem]) -> Vec<i32> {
            items
                .iter()
                .flat_map(|item| {
                    let mut ids = vec![item.id];
                    ids.extend(ids_of(&item.children));
                    ids
                })
                .collect()
        }

        assert_eq!(ids_of(&first), vec![7, 9]);
        assert_eq!(
            ids_of(&rebuilt),
            vec![11, 9, 12, 13],
            "the rebuild carries the new layout's ids, in order"
        );
        assert_eq!(
            ids_of(&unchanged),
            ids_of(&rebuilt),
            "an unchanged layout rebuilds with stable ids"
        );
    }

    // ---- What the property path is allowed to cost -------------------------
    //
    // `refresh_at` reads an item's icon in two steps: the theme name first, and
    // the pixel icon only if the name resolves to nothing. The names are what a
    // refresh normally needs, and an `IconPixmap` can be megabytes of ARGB the
    // bus deserialises before anything can look at it — so which properties a
    // refresh asks for is worth a test, and only a bus can answer it: every
    // read below is a real `Properties.Get` against a `StatusNotifierItem`
    // served from here, on a bus of this test's own. Skipped, loudly, where
    // there is no `dbus-daemon` to start.

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// A message bus of this test's own, killed on drop.
    struct Bus {
        child: std::process::Child,
        address: String,
    }

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    impl Bus {
        fn start() -> Option<Self> {
            use std::io::{BufRead, BufReader};
            // `dbus-daemon --session` asks for `/etc/dbus-1/session.conf`,
            // which NixOS supplies and a CI runner does not. Use the
            // repository's private config, as the shell integration suites do,
            // so the test bus has no host services to activate either.
            let config = concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../tests/private-session.conf"
            );
            let mut child = std::process::Command::new("dbus-daemon")
                .args(["--config-file", config, "--nofork", "--print-address"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .ok()?;
            let stdout = child.stdout.take()?;
            let mut address = String::new();
            if BufReader::new(stdout).read_line(&mut address).is_err() || address.trim().is_empty()
            {
                let _ = child.kill();
                return None;
            }
            Some(Self {
                child,
                address: address.trim().to_owned(),
            })
        }

        /// A connection to it, built the way the worker builds its own.
        fn connection(&self) -> crate::dbus::sync::Connection {
            crate::dbus::sync::connection::Builder::address(self.address.as_str())
                .build_blocking()
                .expect("a connection to the test's own bus")
        }
    }

    /// How often the bus was asked for each pixmap. The counters are the whole
    /// point of these tests: the property read reaches this side of the bus or
    /// it does not.
    #[derive(Default)]
    struct Reads {
        icon: AtomicUsize,
        attention: AtomicUsize,
    }

    /// A `StatusNotifierItem` that answers the icon properties and counts the
    /// pixmaps. Everything else answers `UnknownProperty`, which is what an
    /// item that leaves half the specification out does, and which `fetch`
    /// already has to survive.
    #[derive(Default)]
    struct TestItem {
        status: String,
        icon_name: String,
        icon_pixmap: Vec<(i32, i32, Vec<u8>)>,
        attention_icon_name: String,
        attention_icon_pixmap: Vec<(i32, i32, Vec<u8>)>,
        reads: Arc<Reads>,
    }

    #[zbus::interface(name = "org.kde.StatusNotifierItem")]
    impl TestItem {
        #[zbus(property, name = "Status")]
        fn status(&self) -> String {
            self.status.clone()
        }

        #[zbus(property, name = "IconName")]
        fn icon_name(&self) -> String {
            self.icon_name.clone()
        }

        #[zbus(property, name = "IconPixmap")]
        fn icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
            self.reads.icon.fetch_add(1, Ordering::SeqCst);
            self.icon_pixmap.clone()
        }

        #[zbus(property, name = "AttentionIconName")]
        fn attention_icon_name(&self) -> String {
            self.attention_icon_name.clone()
        }

        #[zbus(property, name = "AttentionIconPixmap")]
        fn attention_icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
            self.reads.attention.fetch_add(1, Ordering::SeqCst);
            self.attention_icon_pixmap.clone()
        }
    }

    /// A directory holding one icon file, removed when the test ends.
    struct IconDir(std::path::PathBuf);

    impl IconDir {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("viewport-tray-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("a directory for the icon");
            Self(dir)
        }

        /// A file of the named kind, and the absolute path to it — which is a
        /// name `icon::lookup` accepts, so a name that resolves does not depend
        /// on which icon themes the machine running the tests has installed.
        /// The bytes are a signature and nothing else: `icon::data_url` tells
        /// the format from the signature and nothing here draws the file.
        fn write(&self, name: &str) -> String {
            let path = self.0.join(name);
            std::fs::write(&path, b"\x89PNG\r\n\x1a\n").expect("the icon file");
            path.display().to_string()
        }
    }

    impl Drop for IconDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// One item served on the test bus, and the worker that reads it.
    ///
    /// Two connections on purpose: the item is served over one and read over
    /// the other, the way an application and the compositor are two processes,
    /// so nothing here depends on a connection answering its own call.
    struct Item {
        worker: Worker,
        /// Held so the channel a refresh publishes on stays open.
        _channel: smithay::reexports::calloop::channel::Channel<Message>,
        /// Held so the served item outlives every read of it.
        _serving: crate::dbus::sync::Connection,
    }

    fn item_on(bus: &Bus, item: TestItem) -> Item {
        let serving = crate::dbus::sync::connection::Builder::address(bus.address.as_str())
            .serve_at(DEFAULT_PATH, item)
            .build_blocking()
            .expect("an item on the test bus");
        let service = serving.unique_name().expect("a unique name").to_string();
        let connection = crate::dbus::sync::connection::Builder::address(bus.address.as_str())
            .build_blocking()
            .expect("a reader on the test bus");
        let (events, channel) = smithay::reexports::calloop::channel::channel();
        let mut worker = Worker::new(
            connection,
            events,
            Arc::default(),
            PendingSets::default(),
            false,
            Arc::default(),
        );
        worker.entries.push(Entry {
            key: ItemKey::new(&service, DEFAULT_PATH),
            menu: None,
            unresponsive: false,
            last_refresh: None,
            item: TrayItem {
                id: ItemKey::new(&service, DEFAULT_PATH).exposed(),
                title: String::new(),
                status: "active".to_owned(),
                icon: String::new(),
                tooltip: String::new(),
                is_menu: false,
                has_menu: false,
            },
        });
        Item {
            worker,
            _channel: channel,
            _serving: serving,
        }
    }

    /// A name that resolves is the whole icon: what the row carries is the
    /// file's data URL, never the pixmap the item published alongside it.
    ///
    /// The refresh's one `Properties.GetAll` asks the item for every property
    /// it has, `IconPixmap` included — there is no way to name a subset in one
    /// call — so one read is the price of a refresh however the icon is
    /// answered. What this pins is that no *second* read follows the one a
    /// resolved name already settled, and that the pixmap the answer brought is
    /// not what the row draws with.
    #[test]
    fn a_resolved_icon_name_is_not_paid_for_with_its_pixmap() {
        let Some(bus) = Bus::start() else {
            eprintln!("no dbus-daemon on PATH; skipping the tray property-path test");
            return;
        };
        let icons = IconDir::new("resolved");
        let reads = Arc::new(Reads::default());
        let name = icons.write("item.png");
        let file_url =
            crate::icon::data_url(std::path::Path::new(&name)).expect("the icon file's data URL");
        let mut item = item_on(
            &bus,
            TestItem {
                icon_name: name,
                icon_pixmap: vec![(2, 2, vec![0xff; 16])],
                reads: reads.clone(),
                ..TestItem::default()
            },
        );

        item.worker.refresh_at(0, true);

        let icon = &item.worker.entries[0].item.icon;
        assert_eq!(
            icon.as_str(),
            file_url.as_str(),
            "the name resolved to its file, not to the pixmap: {icon}"
        );
        let pixmap = pixmap_url(pixmap_variant(vec![(2, 2, vec![0xff; 16])]))
            .expect("the published pixmap's data URL");
        assert_ne!(
            icon.as_str(),
            pixmap.as_str(),
            "the pixmap is what the name already answered over: {icon}"
        );
        assert_eq!(
            reads.icon.load(Ordering::SeqCst),
            1,
            "one read is the GetAll's; a resolved name must not cost a second"
        );
    }

    /// And the order is still the specification's: a name that resolves to
    /// nothing leaves the pixmap as the only icon there is, and what it
    /// encodes is what the item shows.
    ///
    /// The pixmap is the one the `GetAll` already delivered — carried out of
    /// the answer by [`fetched_from`] — so the fallback costs no second read:
    /// one read of `IconPixmap` is the whole price of the refresh, however
    /// the icon ends up answered.
    #[test]
    fn a_name_that_resolves_to_nothing_still_uses_the_pixmap() {
        let Some(bus) = Bus::start() else {
            eprintln!("no dbus-daemon on PATH; skipping the tray property-path test");
            return;
        };
        let reads = Arc::new(Reads::default());
        let mut item = item_on(
            &bus,
            TestItem {
                icon_name: "viewport-tray-test-icon-that-does-not-exist".to_owned(),
                icon_pixmap: vec![(2, 2, vec![0xff; 16])],
                reads: reads.clone(),
                ..TestItem::default()
            },
        );

        item.worker.refresh_at(0, true);

        let icon = &item.worker.entries[0].item.icon;
        let pixmap = pixmap_url(pixmap_variant(vec![(2, 2, vec![0xff; 16])]))
            .expect("the published pixmap's data URL");
        assert_eq!(
            icon.as_str(),
            pixmap.as_str(),
            "the pixmap answered for the missing name: {icon}"
        );
        assert_eq!(
            reads.icon.load(Ordering::SeqCst),
            1,
            "the GetAll's read is the only one: the fallback draws with the pixmap it carried"
        );
    }

    /// An item in attention publishes up to two icons and two pixmaps. When its
    /// attention name resolves, neither pixmap is what the row draws with, and
    /// neither is read a second time: the one `GetAll` that a refresh is asks
    /// for both of them, and both are carried only far enough to be passed
    /// over.
    #[test]
    fn an_attention_name_that_resolves_is_not_paid_for_with_either_pixmap() {
        let Some(bus) = Bus::start() else {
            eprintln!("no dbus-daemon on PATH; skipping the tray property-path test");
            return;
        };
        let icons = IconDir::new("attention");
        let reads = Arc::new(Reads::default());
        let name = icons.write("item.png");
        let file_url =
            crate::icon::data_url(std::path::Path::new(&name)).expect("the icon file's data URL");
        let mut item = item_on(
            &bus,
            TestItem {
                status: "NeedsAttention".to_owned(),
                attention_icon_name: name,
                attention_icon_pixmap: vec![(2, 2, vec![0xff; 16])],
                icon_pixmap: vec![(2, 2, vec![0xff; 16])],
                reads: reads.clone(),
                ..TestItem::default()
            },
        );

        item.worker.refresh_at(0, true);

        let icon = &item.worker.entries[0].item.icon;
        assert_eq!(
            icon.as_str(),
            file_url.as_str(),
            "the attention name resolved to its file: {icon}"
        );
        let pixmap = pixmap_url(pixmap_variant(vec![(2, 2, vec![0xff; 16])]))
            .expect("the published pixmap's data URL");
        assert_ne!(
            icon.as_str(),
            pixmap.as_str(),
            "the pixmaps are what the attention name already answered over: {icon}"
        );
        assert_eq!(
            reads.attention.load(Ordering::SeqCst),
            1,
            "attention pixmap: the GetAll's read, and no fallback after it"
        );
        assert_eq!(
            reads.icon.load(Ordering::SeqCst),
            1,
            "plain fallback pixmap: the GetAll's read, and no fallback after it"
        );
    }
    /// A bus for the tests that must not skip.
    ///
    /// [`Bus::start`] returns `None` where there is no `dbus-daemon`, which is
    /// right for the property-path tests above: they are about what a refresh
    /// costs, and a machine without a bus still has the rest of the suite. The
    /// tests below are claims about what the *bus* saw — names given back, an
    /// owner gone — and have no meaning without one, so a run without a daemon
    /// fails here rather than passing quietly.
    fn bus_or_panic() -> Bus {
        Bus::start().expect("dbus-daemon: the dev shell provides it for the integration suite")
    }

    /// A worker on the test's bus, plus the two ends a test looks at: the
    /// registry it prunes and the channel the shell would be listening on.
    struct Fixture {
        worker: Worker,
        registry: std::sync::Arc<std::sync::Mutex<Vec<RegisteredItem>>>,
        channel: smithay::reexports::calloop::channel::Channel<Message>,
    }

    impl Fixture {
        fn new(bus: &Bus) -> Self {
            let (events, channel) = smithay::reexports::calloop::channel::channel();
            let registry = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            Self {
                worker: Worker::new(
                    bus.connection(),
                    events,
                    registry.clone(),
                    PendingSets::default(),
                    // A bus of one's own is one where this instance is the
                    // desktop, and the names are this test's to hold.
                    true,
                    Arc::default(),
                ),
                registry,
                channel,
            }
        }

        /// Whether the shell has been told nothing since the last drain.
        fn published_nothing(&self) -> bool {
            self.channel.try_recv().is_err()
        }

        /// Throw away every snapshot published so far, so the next one read is
        /// the one the test is about.
        fn drain(&self) {
            while self.channel.try_recv().is_ok() {}
        }

        /// The one snapshot the shell was sent since the last drain.
        fn last_published(&self) -> Vec<TrayItem> {
            match self.channel.try_recv() {
                Ok(Message::Items(items)) => items,
                Ok(other) => panic!("the shell was sent {other:?}"),
                Err(e) => panic!("the shell was sent nothing: {e}"),
            }
        }
    }

    /// A listener on the test bus: one thread reading one match rule, handing
    /// every message to `handle`.
    ///
    /// The tray's own three feeds go through `pump_signals`, which reports the
    /// feed's end to the worker; a test that only wants to hear what the tray
    /// said is a bystander, so its end is logged and nothing else.
    fn listen(
        connection: crate::dbus::sync::Connection,
        rule: String,
        handle: impl Fn(&zbus::Message) + Send + 'static,
    ) {
        let parsed = zbus::MatchRule::try_from(rule.as_str())
            .expect("a valid match rule")
            .to_owned();
        let messages =
            crate::dbus::sync::MessageIterator::for_match_rule(parsed, &connection, None)
                .expect("the listener's subscription");
        std::thread::Builder::new()
            .name("tray-test-listener".to_owned())
            .spawn(move || crate::dbus_util::drive("the test's listener", messages, handle, || {}))
            .expect("the listener thread");
    }

    /// One item, as `register` leaves it before the first fetch: the typed
    /// key carries both halves, and its exposed spelling is the only name
    /// the shell sends back.
    fn entry(service: &str, path: &str) -> Entry {
        Entry {
            key: ItemKey::new(service, path),
            menu: None,
            unresponsive: false,
            last_refresh: None,
            item: TrayItem {
                id: ItemKey::new(service, path).exposed(),
                title: String::new(),
                status: "active".to_owned(),
                icon: String::new(),
                tooltip: String::new(),
                is_menu: false,
                has_menu: false,
            },
        }
    }

    /// Whether the worker's connection holds `name` — what an item asks before
    /// it decides that somebody is listening to the tray.
    fn holds(worker: &Worker, name: &str) -> bool {
        let bus = crate::dbus::sync::bus_proxy(&worker.connection).expect("the bus's own proxy");
        let name = zbus::names::BusName::try_from(name).expect("a bus name");
        // The trait's call rather than the proxy's: zbus's `get_name_owner` is
        // async, and this thread drives its own connection.
        let Ok(owner) = crate::dbus::sync::DBusProxyExt::get_name_owner(&bus, name) else {
            return false;
        };
        worker.connection.unique_name().map(|n| n.as_str()) == Some(owner.as_str())
    }

    /// A tray item on the test's bus: an application's `StatusNotifierItem`
    /// with only the properties these tests read, so that everything else
    /// answers the error a real item answers for the parts of the specification
    /// it leaves out.
    ///
    /// Its `Status` can be wedged, and the getter then never resolves. That is
    /// what an application that has stopped answering the bus looks like from
    /// here, and the only way to earn a fetch that runs past [`ITEM_TIMEOUT`].
    struct MockItem {
        title: std::sync::Arc<std::sync::Mutex<String>>,
        wedged: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    #[zbus::interface(name = "org.kde.StatusNotifierItem")]
    impl MockItem {
        #[zbus(property)]
        fn id(&self) -> String {
            "mock".to_owned()
        }

        #[zbus(property)]
        fn title(&self) -> String {
            self.title.lock().expect("the title").clone()
        }

        #[zbus(property)]
        async fn status(&self) -> String {
            if self.wedged.load(std::sync::atomic::Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            "Active".to_owned()
        }
    }

    /// An item that publishes a title and a status and nothing else, which is
    /// all a test about the *bus* — registration, death, feed loss — needs.
    fn mock_item(title: &str) -> MockItem {
        MockItem {
            title: Arc::new(std::sync::Mutex::new(title.to_owned())),
            wedged: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// Serve `item` under `name`. The connection that serves it is returned
    /// because dropping it takes the name off the bus.
    fn publish_item(bus: &Bus, name: &str, item: MockItem) -> crate::dbus::sync::Connection {
        crate::dbus::sync::connection::Builder::address(bus.address.as_str())
            .name(name.to_owned())
            .serve_at(DEFAULT_PATH, item)
            .build_blocking()
            .expect("the item's connection")
    }

    /// The names are what an application watches for, so giving them back is
    /// the whole of "the tray is off": the items go with them, so do the icons
    /// they resolved and the menus the shell left open, the registry is emptied
    /// rather than left to answer with the previous incarnation's ghosts, and
    /// the shell is told the bar is empty. Releasing what was never claimed is
    /// not a second release.
    #[test]
    fn releasing_gives_the_names_back_and_takes_the_tray_with_them() {
        let bus = bus_or_panic();
        let mut fixture = Fixture::new(&bus);

        fixture.worker.release();
        assert!(
            fixture.published_nothing(),
            "a tray that holds nothing has nothing to say"
        );

        fixture.worker.claim();
        assert!(fixture.worker.enabled, "the names were asked for");
        let host = format!("org.kde.StatusNotifierHost-{}", std::process::id());
        assert!(
            holds(&fixture.worker, WATCHER_NAME),
            "the watcher name is held"
        );
        assert!(
            holds(&fixture.worker, &host),
            "and so is the host name items look for"
        );

        // A tray with something on it: an item, the icon it resolved, a row in
        // the registry, and a menu the shell had open when the tray went off.
        fixture
            .worker
            .entries
            .push(entry(":1.7", "/StatusNotifierItem"));
        fixture.worker.entries[0].menu = Some("/MenuBar".to_owned());
        fixture.worker.open_menus.push(OpenMenu::new(
            &ItemKey::new(":1.7", "/StatusNotifierItem").exposed(),
            ":1.7".to_owned(),
            "/MenuBar".to_owned(),
        ));
        fixture
            .worker
            .icons
            .insert((PathBuf::from("/icons/a.png"), 4, 0), "a".to_owned());
        fixture.worker.icon_bytes = 1;
        fixture
            .registry
            .lock()
            .expect("the registry")
            .push(RegisteredItem {
                key: ItemKey::new(":1.7", "/StatusNotifierItem"),
                owner: ":1.7".to_owned(),
            });
        fixture.worker.publish();
        assert_eq!(fixture.last_published().len(), 1);

        fixture.worker.release();

        assert!(!fixture.worker.enabled, "the names are given back");
        assert!(
            !holds(&fixture.worker, WATCHER_NAME),
            "the watcher name is off the bus"
        );
        assert!(!holds(&fixture.worker, &host), "and the host name with it");
        assert!(
            fixture.worker.entries.is_empty(),
            "the items go with the names"
        );
        assert!(
            fixture.worker.open_menus.is_empty(),
            "and the menus the shell left open"
        );
        assert!(
            fixture.worker.icons.is_empty() && fixture.worker.icon_bytes == 0,
            "and the icons they resolved"
        );
        assert!(
            fixture.registry.lock().expect("the registry").is_empty(),
            "the registry answers with nothing rather than with ghosts"
        );
        assert!(
            fixture.last_published().is_empty(),
            "the shell is told the tray is empty"
        );

        fixture.worker.release();
        assert!(
            fixture.published_nothing(),
            "releasing nothing says nothing"
        );
    }

    /// An application that dies takes its items with it: every entry under the
    /// name goes, the registry is pruned by the same rule, and the shell is
    /// told once. Another owner's row stays.
    #[test]
    fn dropping_an_owner_removes_its_items_and_its_registry_rows() {
        let bus = bus_or_panic();
        let mut fixture = Fixture::new(&bus);
        // A `NameLost` only reaches a tray that is on: while it is off, the
        // worker drops every command but the item changes.
        fixture.worker.enabled = true;
        fixture.worker.entries.push(entry(":1.3", "/item"));
        fixture.worker.entries.push(entry(":1.4", "/item"));
        {
            let mut registry = fixture.registry.lock().expect("the registry");
            admit(&mut registry, &ItemKey::new(":1.3", "/item"), ":1.3");
            admit(&mut registry, &ItemKey::new(":1.4", "/item"), ":1.4");
            registry.push(RegisteredItem {
                key: ItemKey::new(":1.9", "/item"),
                owner: ":1.9".to_owned(),
            });
        }
        fixture.worker.publish();
        let _ = fixture.last_published();

        fixture.worker.drop_owner(":1.3");

        let ids: Vec<String> = fixture
            .worker
            .entries
            .iter()
            .map(|entry| entry.item.id.clone())
            .collect();
        assert_eq!(
            ids,
            vec![ItemKey::new(":1.4", "/item").exposed()],
            "only the dead owner's item went"
        );
        let keys: Vec<ItemKey> = fixture
            .registry
            .lock()
            .expect("the registry")
            .iter()
            .map(|item| item.key.clone())
            .collect();
        assert_eq!(
            keys,
            vec![ItemKey::new(":1.4", "/item"), ItemKey::new(":1.9", "/item")],
            "the dead owner's row went; the other owners' rows stayed"
        );
        let published = fixture.last_published();
        assert_eq!(published.len(), 1, "the shell is told once");
        assert_eq!(published[0].id, ItemKey::new(":1.4", "/item").exposed());

        fixture.worker.drop_owner(":1.99");
        assert!(
            fixture.published_nothing(),
            "a name nobody registered under is not a tray update"
        );
    }

    /// A theme configured before the worker starts is remembered rather
    /// than sent into the void, and replayed to the worker when it starts.
    #[test]
    fn a_theme_configured_before_start_is_replayed_to_the_worker() {
        let (tx, rx) = mpsc::channel();
        let mut tray = Tray::default();

        tray.set_icon_theme("Papirus".to_owned());
        assert_eq!(tray.icon_theme.as_deref(), Some("Papirus"));
        assert!(
            rx.try_recv().is_err(),
            "nowhere to send it before the worker exists"
        );

        tray.worker = Some(tx);
        tray.send_stored_icon_theme();
        assert!(
            matches!(rx.try_recv(), Ok(Command::IconTheme(theme)) if theme == "Papirus"),
            "the remembered theme is replayed at start"
        );

        // And once a worker is there, a new theme is both stored and sent.
        tray.set_icon_theme("Adwaita".to_owned());
        assert_eq!(tray.icon_theme.as_deref(), Some("Adwaita"));
        assert!(matches!(rx.try_recv(), Ok(Command::IconTheme(theme)) if theme == "Adwaita"));
    }

    /// The registration race, both halves: a row the registry holds with
    /// no entry behind it (the first `Register` dropped while disabled)
    /// gets its entry from the re-registration that follows enabling,
    /// whether that arrives as a full `Register` or as a forced change.
    #[test]
    fn a_known_reregistration_creates_the_entry_it_never_got() {
        let bus = bus_or_panic();
        let mut fixture = Fixture::new(&bus);
        fixture.worker.enabled = true;
        let key = ItemKey::new(":1.42", "/StatusNotifierItem");
        {
            let mut registry = fixture.registry.lock().expect("the registry");
            admit(&mut registry, &key, ":1.42");
        }
        assert!(
            fixture.worker.entries.is_empty(),
            "the stranded state: recorded, but no entry"
        );

        fixture.worker.register(key.clone());

        assert_eq!(fixture.worker.entries.len(), 1, "the entry is created");
        assert_eq!(fixture.worker.entries[0].key, key);
        let published = fixture.last_published();
        assert_eq!(published.len(), 1, "and published");
        assert_eq!(published[0].id, key.exposed());

        // The forced-change path creates it too, while an unforced signal
        // for a missing entry still creates nothing.
        let other = ItemKey::new(":1.43", "/StatusNotifierItem");
        fixture.worker.item_changed(&other, false);
        assert_eq!(
            fixture.worker.entries.len(),
            1,
            "a signal alone creates nothing"
        );
        fixture.worker.item_changed(&other, true);
        assert_eq!(
            fixture.worker.entries.len(),
            2,
            "a forced change creates it"
        );
        let published = fixture.last_published();
        assert_eq!(published.len(), 2);
    }

    /// While the watcher gate is closed a registration is refused without
    /// recording anything or queueing a command; once the tray is enabled
    /// the same registration is admitted, and a repeat registration
    /// (Known) queues the full `Register` fetch again rather than a mere
    /// refresh — so the item appears either way.
    #[test]
    fn a_registration_while_disabled_is_refused_without_recording() {
        use crate::dbus::sync::ProxyExt as _;

        let bus = bus_or_panic();
        let (commands, inbox) = mpsc::channel();
        let items = Arc::new(std::sync::Mutex::new(Vec::new()));
        let gate: EnabledGate = Arc::default();
        let registers: PendingRegisters = Arc::default();
        let serving = crate::dbus::sync::connection::Builder::address(bus.address.as_str())
            .serve_at(
                WATCHER_PATH,
                Watcher {
                    commands,
                    items: items.clone(),
                    registers: registers.clone(),
                    enabled: gate.clone(),
                },
            )
            .build_blocking()
            .expect("the watcher on the test bus");
        let serving_name = serving.unique_name().expect("a unique name").to_string();
        let client = bus.connection();
        let client_name = client.unique_name().expect("a unique name").to_string();
        let proxy = crate::dbus::sync::proxy::Builder::new(&client)
            .destination(serving_name)
            .path(WATCHER_PATH.to_owned())
            .interface(WATCHER_NAME)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build_blocking()
            .expect("a proxy onto the watcher");
        let register =
            || proxy.method::<_, ()>("RegisterStatusNotifierItem", &("/StatusNotifierItem",));

        register().expect("a registration while disabled still answers");
        assert!(
            items.lock().expect("the registry").is_empty(),
            "nothing is recorded while disabled"
        );
        assert!(
            inbox.try_recv().is_err(),
            "and no Register is queued for the worker"
        );

        // Enable, and the same registration is admitted and fetched.
        gate.store(true, std::sync::atomic::Ordering::SeqCst);
        register().expect("a registration once enabled");
        let key = ItemKey::new(&client_name, "/StatusNotifierItem");
        {
            let items = items.lock().expect("the registry");
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].key, key);
            assert_eq!(items[0].owner, client_name);
        }
        assert!(
            matches!(inbox.try_recv(), Ok(Command::Register { key: got }) if got == key),
            "the enabled registration queues its fetch"
        );

        // A repeat is Known — and still queues the full fetch, so an item
        // whose first fetch was dropped gets its entry rather than a
        // refresh of nothing. While that first `Register` is still waiting
        // for the worker, the repeat coalesces rather than queueing a second
        // full fetch.
        register().expect("a re-registration");
        assert!(
            inbox.try_recv().is_err(),
            "a repeat behind a waiting Register coalesces"
        );
        assert_eq!(
            items.lock().expect("the registry").len(),
            1,
            "still one registry row"
        );
        // Once the worker has taken the queued `Register`, another repeat
        // queues again: the item still gets its full fetch.
        assert!(take_pending_register(&registers, &key));
        register().expect("a re-registration after the queue drained");
        assert!(
            matches!(inbox.try_recv(), Ok(Command::Register { key: got }) if got == key),
            "a known re-registration queues the full Register fetch"
        );

        // …and that fetch makes the item appear.
        let mut fixture = Fixture::new(&bus);
        fixture.worker.enabled = true;
        fixture.worker.register(key.clone());
        assert_eq!(fixture.worker.entries.len(), 1, "the entry is created");
        let published = fixture.last_published();
        assert_eq!(published.len(), 1, "and published");
        assert_eq!(published[0].id, key.exposed());
    }

    /// A `com.canonical.dbusmenu` object whose layout never arrives: the
    /// menu-shaped version of [`MockItem`]'s wedged `Status`, and the only
    /// way to earn a menu build that runs past [`ITEM_TIMEOUT`].
    struct WedgedMenu;

    #[zbus::interface(name = "com.canonical.dbusmenu")]
    impl WedgedMenu {
        fn about_to_show(&self, _item: i32) -> bool {
            true
        }

        async fn get_layout(
            &self,
            _item: i32,
            _depth: i32,
            _properties: Vec<String>,
        ) -> (u32, MenuNode) {
            std::future::pending().await
        }

        fn event(&self, _item: i32, _name: String, _data: zbus::OwnedVariant, _timestamp: u32) {}
    }

    /// Serve a menu whose layout never arrives, under `name` at the menu
    /// path the worker's entries point at. The connection is returned
    /// because dropping it takes the name off the bus.
    fn publish_wedged_menu(bus: &Bus, name: &str) -> crate::dbus::sync::Connection {
        crate::dbus::sync::connection::Builder::address(bus.address.as_str())
            .name(name.to_owned())
            .serve_at("/MenuBar", WedgedMenu)
            .build_blocking()
            .expect("the wedged menu's connection")
    }

    /// A `com.canonical.dbusmenu` object counting its layout fetches, at
    /// the one menu path both items in the layout test share.
    struct TestDbusMenu {
        layouts: Arc<AtomicUsize>,
    }

    #[zbus::interface(name = "com.canonical.dbusmenu")]
    impl TestDbusMenu {
        fn about_to_show(&self, _item: i32) -> bool {
            true
        }

        fn get_layout(&self, _item: i32, _depth: i32, _properties: Vec<String>) -> (u32, MenuNode) {
            self.layouts.fetch_add(1, Ordering::SeqCst);
            (
                1,
                (0, HashMap::new(), vec![menu_node(7, "Open", Vec::new())]),
            )
        }

        fn event(&self, _item: i32, _name: String, _data: zbus::OwnedVariant, _timestamp: u32) {}
    }

    /// Serve a counting menu under a well-known item name. The connection
    /// is returned because dropping it takes the name off the bus.
    fn publish_menu(
        bus: &Bus,
        name: &str,
        layouts: Arc<AtomicUsize>,
    ) -> crate::dbus::sync::Connection {
        crate::dbus::sync::connection::Builder::address(bus.address.as_str())
            .name(name.to_owned())
            .serve_at("/MenuBar", TestDbusMenu { layouts })
            .build_blocking()
            .expect("the menu's connection")
    }

    /// A `com.canonical.dbusmenu` object that records the `Event` calls it was
    /// sent, so a test can see exactly what an application was told and in
    /// what order. The fixture one records; this one is reachable over the bus,
    /// which is what makes `menu_key`'s sends observable end to end.
    struct RecordingMenu {
        events: Arc<std::sync::Mutex<Vec<(i32, String)>>>,
    }

    #[zbus::interface(name = "com.canonical.dbusmenu")]
    impl RecordingMenu {
        fn about_to_show(&self, _item: i32) -> bool {
            true
        }

        fn get_layout(&self, _item: i32, _depth: i32, _properties: Vec<String>) -> (u32, MenuNode) {
            (1, (0, HashMap::new(), Vec::new()))
        }

        fn event(&self, item: i32, name: String, _data: zbus::OwnedVariant, _timestamp: u32) {
            self.events
                .lock()
                .expect("the recorded events")
                .push((item, name));
        }
    }

    /// A worker with one item whose menu is open with two levels open,
    /// served by a recording menu object on the test bus.
    ///
    /// Returns the fixture, the menu's shell-facing id, what the application
    /// was told so far, and the serving connection — which must be held for as
    /// long as the test wants the menu on the bus.
    #[allow(clippy::type_complexity)]
    fn two_level_menu(
        bus: &Bus,
    ) -> (
        Fixture,
        String,
        Arc<std::sync::Mutex<Vec<(i32, String)>>>,
        crate::dbus::sync::Connection,
    ) {
        let service = "org.example.MenuLevels";
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let serving = crate::dbus::sync::connection::Builder::address(bus.address.as_str())
            .name(service.to_owned())
            .serve_at(
                "/MenuBar",
                RecordingMenu {
                    events: events.clone(),
                },
            )
            .build_blocking()
            .expect("the recording menu's connection");

        let mut fixture = Fixture::new(bus);
        fixture.worker.enabled = true;
        fixture.worker.entries.push(entry(service, DEFAULT_PATH));
        fixture.worker.entries[0].menu = Some("/MenuBar".to_owned());
        let id = fixture.worker.entries[0].item.id.clone();
        let mut menu = OpenMenu::at(&id, service.to_owned(), "/MenuBar".to_owned(), 10, 20);
        // Opened in this order, so they must be closed in the other one.
        menu.levels = vec![3, 4];
        fixture.worker.open_menus.push(menu);
        (fixture, id, events, serving)
    }

    /// The events the application was told, once it has been told `expected`
    /// of them.
    ///
    /// `Event` is a one-way call: the send returns before the serving
    /// connection has run the handler, so this waits for the count rather than
    /// asserting on a race. The order it reads is the order they were sent,
    /// which is what the tests are about.
    fn told(
        events: &Arc<std::sync::Mutex<Vec<(i32, String)>>>,
        expected: usize,
    ) -> Vec<(i32, String)> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let told = events.lock().expect("the recorded events").clone();
            if told.len() >= expected || std::time::Instant::now() >= deadline {
                return told;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Finding 3: Enter ends the menu at the row it chose, and every level the
    /// keyboard had opened inside it is closed before the root is told it is
    /// gone — innermost first, the order they were opened in. Enter used to
    /// skip that, leaving the application serving submenus nothing was looking
    /// at for as long as it ran.
    #[test]
    fn an_enter_that_ends_a_menu_closes_every_level_before_the_root() {
        let bus = bus_or_panic();
        let (mut fixture, id, events, _serving) = two_level_menu(&bus);

        fixture.worker.menu_key(&id, "enter", Some(7));

        assert_eq!(
            told(&events, 4),
            vec![
                (7, "clicked".to_owned()),
                (4, "closed".to_owned()),
                (3, "closed".to_owned()),
                (0, "closed".to_owned()),
            ],
            "the chosen row, then every level innermost first, then the root"
        );
        assert!(
            fixture.worker.open_menus.is_empty(),
            "the ended menu is out of the record"
        );
        assert!(
            matches!(
                fixture.channel.try_recv(),
                Ok(Message::MenuClosed { id: told }) if told == id
            ),
            "and the shell is told it is gone"
        );
    }

    /// Escape ends the menu the same way, and the levels it closed are not
    /// closed twice: the path that walks them out on the key and the path that
    /// walks them out when the menu goes both run, and the second finds nothing
    /// left to say.
    #[test]
    fn an_escape_that_ends_a_menu_closes_every_level_once() {
        let bus = bus_or_panic();
        let (mut fixture, id, events, _serving) = two_level_menu(&bus);

        fixture.worker.menu_key(&id, "escape", None);

        assert_eq!(
            told(&events, 3),
            vec![
                (4, "closed".to_owned()),
                (3, "closed".to_owned()),
                (0, "closed".to_owned()),
            ],
            "innermost first, then the root, and neither told twice"
        );
        assert!(fixture.worker.open_menus.is_empty());
    }

    /// Finding 1, end to end: a `LayoutUpdated` from a unique-name sender
    /// (`:1.N`, the only kind there is) for a well-known-name registration
    /// refreshes exactly that item's open menu — its layout is re-fetched
    /// and redrawn, its highlight and levels kept — while another item's
    /// open menu at the same menu path is untouched, and an unknown
    /// sender refreshes nothing.
    #[test]
    fn a_layout_update_from_a_unique_sender_refreshes_exactly_its_open_menu() {
        let bus = bus_or_panic();
        let layouts_a = Arc::new(AtomicUsize::new(0));
        let layouts_b = Arc::new(AtomicUsize::new(0));
        let serving_a = publish_menu(&bus, "org.kde.StatusNotifierItem-100-1", layouts_a.clone());
        let serving_b = publish_menu(&bus, "org.kde.StatusNotifierItem-100-2", layouts_b.clone());
        let owner_a = serving_a.unique_name().expect("a unique name").to_string();
        let owner_b = serving_b.unique_name().expect("a unique name").to_string();

        let mut fixture = Fixture::new(&bus);
        fixture.worker.enabled = true;
        let key_a = ItemKey::new("org.kde.StatusNotifierItem-100-1", DEFAULT_PATH);
        let key_b = ItemKey::new("org.kde.StatusNotifierItem-100-2", DEFAULT_PATH);
        for (index, (service, owner)) in [
            ("org.kde.StatusNotifierItem-100-1", owner_a.as_str()),
            ("org.kde.StatusNotifierItem-100-2", owner_b.as_str()),
        ]
        .iter()
        .enumerate()
        {
            fixture.worker.entries.push(entry(service, DEFAULT_PATH));
            fixture.worker.entries[index].menu = Some("/MenuBar".to_owned());
            let mut registry = fixture.registry.lock().expect("the registry");
            admit(&mut registry, &ItemKey::new(service, DEFAULT_PATH), owner);
        }
        let mut menu_a = OpenMenu::at(
            &key_a.exposed(),
            key_a.service.clone(),
            "/MenuBar".to_owned(),
            10,
            20,
        );
        menu_a.highlight = Some(4);
        menu_a.levels = vec![5];
        fixture.worker.open_menus.push(menu_a);
        let mut menu_b = OpenMenu::at(
            &key_b.exposed(),
            key_b.service.clone(),
            "/MenuBar".to_owned(),
            30,
            40,
        );
        menu_b.highlight = Some(9);
        fixture.worker.open_menus.push(menu_b);

        // The resolution itself names exactly one menu, and only for a
        // sender that owns a registration at that menu path.
        assert_eq!(
            fixture.worker.layout_menu_id(&owner_a, "/MenuBar"),
            Some(key_a.exposed())
        );
        assert_eq!(
            fixture.worker.layout_menu_id(&owner_b, "/MenuBar"),
            Some(key_b.exposed())
        );
        assert_eq!(fixture.worker.layout_menu_id(":1.999", "/MenuBar"), None);
        assert_eq!(fixture.worker.layout_menu_id(&owner_a, "/Other"), None);

        fixture.worker.refresh_open_menu(&owner_a, "/MenuBar");

        assert_eq!(layouts_a.load(Ordering::SeqCst), 1, "A's layout re-fetched");
        assert_eq!(
            layouts_b.load(Ordering::SeqCst),
            0,
            "B's menu at the same path is untouched"
        );
        match fixture.channel.try_recv() {
            Ok(Message::Menu { id, items, .. }) => {
                assert_eq!(id, key_a.exposed(), "the redrawn menu is A's");
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].label, "Open");
            }
            Ok(other) => panic!("the shell was sent {other:?}"),
            Err(e) => panic!("the shell was sent no menu: {e}"),
        }
        assert!(
            fixture.channel.try_recv().is_err(),
            "exactly one menu is redrawn"
        );

        assert_eq!(fixture.worker.open_menus.len(), 2, "both menus still open");
        let redrawn = fixture
            .worker
            .open_menus
            .iter()
            .find(|menu| menu.id == key_a.exposed())
            .expect("A's menu");
        assert_eq!(
            redrawn.highlight,
            Some(4),
            "A's highlight kept across the redraw"
        );
        assert_eq!(redrawn.levels, vec![5], "and its open levels");
        let untouched = fixture
            .worker
            .open_menus
            .iter()
            .find(|menu| menu.id == key_b.exposed())
            .expect("B's menu");
        assert_eq!(untouched.highlight, Some(9), "B's bookkeeping untouched");

        fixture.worker.refresh_open_menu(":1.999", "/MenuBar");
        assert_eq!(
            layouts_a.load(Ordering::SeqCst),
            1,
            "an unknown sender fetches nothing"
        );
        assert_eq!(layouts_b.load(Ordering::SeqCst), 0);
        assert!(fixture.channel.try_recv().is_err(), "and redraws nothing");
    }

    /// Dropping an owner announces each of its items unregistered on the
    /// watcher interface — from the worker's own emitter, since the worker
    /// is what drops them — and no other item's.
    #[test]
    fn dropping_an_owner_announces_the_item_unregistered() {
        let bus = bus_or_panic();
        let mut fixture = Fixture::new(&bus);
        fixture.worker.enabled = true;
        fixture.worker.entries.push(entry(":1.3", "/item"));
        fixture.worker.entries.push(entry(":1.4", "/item"));
        {
            let mut registry = fixture.registry.lock().expect("the registry");
            admit(&mut registry, &ItemKey::new(":1.3", "/item"), ":1.3");
            admit(&mut registry, &ItemKey::new(":1.4", "/item"), ":1.4");
        }

        let heard = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let heard_by_listener = heard.clone();
        listen(
            fixture.worker.connection.clone(),
            format!(
                "type='signal',interface='{WATCHER_NAME}',member='StatusNotifierItemUnregistered'"
            ),
            move |message| {
                let service = message
                    .body()
                    .deserialize::<(String,)>()
                    .map(|(service,)| service)
                    .or_else(|_| message.body().deserialize::<String>())
                    .ok();
                if let Some(service) = service {
                    heard_by_listener
                        .lock()
                        .expect("what was heard")
                        .push(service);
                }
            },
        );

        fixture.worker.drop_owner(":1.3");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while heard.lock().expect("what was heard").is_empty()
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            *heard.lock().expect("what was heard"),
            vec![ItemKey::new(":1.3", "/item").exposed()],
            "the dropped item is announced"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(
            heard.lock().expect("what was heard").len(),
            1,
            "and only the dropped item"
        );
    }

    /// Finding 6: a feed that stops is the worker's to answer, and it is told
    /// which one stopped — the three cost different things, and a bare "a feed
    /// ended" could not be answered. The pump's end detection is
    /// `crate::dbus_util::drive`, which is tested where it lives; this is the
    /// tray's half of the mapping.
    #[test]
    fn a_feed_that_ends_is_reported_with_the_feed_it_was() {
        let (commands, inbox) = mpsc::channel();
        note_feed_lost(&commands, Feed::Menus);
        assert!(
            matches!(
                inbox.try_recv(),
                Ok(Command::SignalFeedLost { feed: Feed::Menus })
            ),
            "the loss names the feed it was"
        );
        assert!(inbox.try_recv().is_err(), "and nothing else is queued");
    }

    /// The pump subscribes with the rule its feed names, and the removals feed
    /// is the one the tray cannot do without: a name leaving the bus reaches
    /// the handler as a message. This is the path whose end used to be
    /// flattened away — a `for message in messages.flatten()` — so a bus that
    /// went away left a tray nobody was listening to still being drawn.
    #[test]
    fn the_removals_feed_hears_a_name_leave_the_bus() {
        let bus = bus_or_panic();
        let (commands, inbox) = mpsc::channel();
        pump_signals(
            bus.connection(),
            commands,
            Feed::Owners,
            |message, commands| {
                let Ok((name, _old, new)) =
                    message.body().deserialize::<(String, String, String)>()
                else {
                    return;
                };
                if new.is_empty() {
                    let _ = commands.send(Command::NameLost(name));
                }
            },
        )
        .expect("the removals feed");

        // Taken and given back: the daemon sends the name's arrival and its
        // departure, and only the departure is what this feed exists for.
        let departing = publish_item(&bus, "org.example.Departing", mock_item("leaving"));
        drop(departing);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut heard: Vec<String> = Vec::new();
        while std::time::Instant::now() < deadline {
            match inbox.recv_timeout(std::time::Duration::from_millis(50)) {
                Ok(Command::NameLost(name)) => {
                    heard.push(name);
                    if heard.iter().any(|name| name == "org.example.Departing") {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
        assert!(
            heard.iter().any(|name| name == "org.example.Departing"),
            "the departing name reached the handler: {heard:?}"
        );
    }

    /// A lost removals feed is answered with the question the tray can still
    /// ask: the bus knows which registered names have no owner, and the sweep
    /// it runs when that feed cannot be started at all is the same answer at
    /// runtime. The item whose name nobody owns goes; the item the bus is still
    /// serving stays, because a tray that emptied itself over one dead feed
    /// would take working applets with it.
    #[test]
    fn a_lost_removals_feed_sweeps_the_names_the_bus_cannot_answer() {
        let bus = bus_or_panic();
        let _living = publish_item(&bus, "org.example.Living", mock_item("still here"));
        let mut fixture = Fixture::new(&bus);
        fixture.worker.enabled = true;
        for service in ["org.example.Living", "org.example.Gone"] {
            fixture.worker.entries.push(entry(service, DEFAULT_PATH));
            let mut registry = fixture.registry.lock().expect("the registry");
            admit(&mut registry, &ItemKey::new(service, DEFAULT_PATH), service);
        }

        fixture.worker.feed_lost(Feed::Owners);

        let left: Vec<&str> = fixture
            .worker
            .entries
            .iter()
            .map(|entry| entry.key.service.as_str())
            .collect();
        assert_eq!(
            left,
            vec!["org.example.Living"],
            "the item with no owner went, the one the bus serves stayed"
        );
        let registry = fixture.registry.lock().expect("the registry");
        assert_eq!(registry.len(), 1, "and the watcher registers the same");
        assert_eq!(registry[0].service(), "org.example.Living");
    }

    /// The item signals are how an item says it changed, and there is no
    /// question to ask in their place: a tray that can no longer be kept true
    /// stops rather than drawing a still picture. The names go back — which is
    /// what tells the applications somebody who was listening is gone — the bar
    /// is told empty, and nothing retries: a re-subscribe on a dead connection
    /// is a spin, and the way back is the configuration turning the tray off
    /// and on.
    #[test]
    fn a_lost_items_feed_gives_the_names_back_and_clears_the_bar() {
        let bus = bus_or_panic();
        let _item = publish_item(&bus, "org.example.Stopped", mock_item("frozen"));
        let mut fixture = Fixture::new(&bus);
        fixture.worker.claim();
        fixture
            .worker
            .register(ItemKey::new("org.example.Stopped", DEFAULT_PATH));
        assert_eq!(fixture.worker.entries.len(), 1, "the item registered");
        fixture.drain();

        fixture.worker.feed_lost(Feed::Items);

        assert!(
            !fixture.worker.enabled,
            "the tray stops rather than drawing a still picture"
        );
        assert!(
            fixture.worker.entries.is_empty(),
            "nothing is left to draw or click"
        );
        assert!(
            !holds(&fixture.worker, WATCHER_NAME),
            "the names are given back, so the applications know"
        );
        assert!(
            fixture.last_published().is_empty(),
            "and the bar is told it is empty"
        );
    }

    /// The layout feed is how an open menu says its rows moved. Its loss costs
    /// the menus, not the tray: every open one is closed the way a dismissed
    /// one is — levels innermost first, then the root — and the items stay,
    /// because they are still exactly what the applications published.
    #[test]
    fn a_lost_menu_feed_closes_the_menus_that_were_open() {
        let bus = bus_or_panic();
        let (mut fixture, _id, events, _serving) = two_level_menu(&bus);

        fixture.worker.feed_lost(Feed::Menus);

        assert!(
            fixture.worker.open_menus.is_empty(),
            "no menu is left open on the application's books"
        );
        assert_eq!(
            told(&events, 3),
            vec![
                (4, "closed".to_owned()),
                (3, "closed".to_owned()),
                (0, "closed".to_owned()),
            ],
            "levels innermost first, then the root"
        );
        assert_eq!(
            fixture.worker.entries.len(),
            1,
            "the item stays: it is still what the application published"
        );
    }

    /// A property an item does not implement answers an error, and that is
    /// ordinary — half the specification is optional. What marks an item
    /// unresponsive is a fetch that ran past the deadline, so an item that
    /// answers errors is asked again, and what it does publish is applied.
    #[test]
    fn an_item_that_answers_errors_is_not_unresponsive() {
        let bus = bus_or_panic();
        let _item = publish_item(
            &bus,
            "org.example.TrayItem",
            MockItem {
                title: std::sync::Arc::new(std::sync::Mutex::new("the title".to_owned())),
                wedged: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        );
        let mut fixture = Fixture::new(&bus);

        fixture
            .worker
            .register(ItemKey::new("org.example.TrayItem", DEFAULT_PATH));

        assert_eq!(fixture.worker.entries.len(), 1);
        let entry = &fixture.worker.entries[0];
        assert_eq!(
            entry.item.title, "the title",
            "what the item published is what the bar shows"
        );
        assert_eq!(entry.item.status, "active");
        assert!(
            !entry.unresponsive,
            "a missing property is not a wedged application"
        );
        assert!(
            !entry.item.has_menu,
            "an item that answers no menu has none"
        );
    }

    /// An item that stops answering is left as it last published — an icon that
    /// may be stale is still an icon, and a program with no way to be reached
    /// has not earned being hidden — and the fetch that gave up is what marks
    /// it. A signal is not a reason to pay the deadline again, because a signal
    /// from an item that has stopped answering proves nothing about whether it
    /// still does; only a registration gives it another chance, and an answer
    /// is all the evidence of recovery needed.
    #[test]
    fn a_fetch_that_runs_past_the_deadline_marks_the_item_until_it_registers() {
        let bus = bus_or_panic();
        let title = std::sync::Arc::new(std::sync::Mutex::new("what it last said".to_owned()));
        let wedged = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let _item = publish_item(
            &bus,
            "org.example.Wedged",
            MockItem {
                title: title.clone(),
                wedged: wedged.clone(),
            },
        );
        let mut fixture = Fixture::new(&bus);
        fixture
            .worker
            .entries
            .push(entry("org.example.Wedged", DEFAULT_PATH));
        fixture.worker.entries[0].item.title = "what it last said".to_owned();

        let started = std::time::Instant::now();
        fixture.worker.refresh_at(0, true);
        assert!(
            started.elapsed() >= ITEM_TIMEOUT,
            "the fetch waited out the deadline"
        );
        assert!(
            fixture.worker.entries[0].unresponsive,
            "and running past it is what marks the item"
        );
        assert_eq!(
            fixture.worker.entries[0].item.title, "what it last said",
            "what it published last is what the bar keeps"
        );

        let started = std::time::Instant::now();
        fixture.worker.refresh_at(0, false);
        assert!(
            started.elapsed() < ITEM_TIMEOUT,
            "a signal does not pay the deadline again"
        );
        assert!(fixture.worker.entries[0].unresponsive);

        *title.lock().expect("the title") = "what it says now".to_owned();
        wedged.store(false, std::sync::atomic::Ordering::SeqCst);
        fixture.worker.refresh_at(0, true);
        assert!(
            !fixture.worker.entries[0].unresponsive,
            "it answered, which is all the evidence of recovery needed"
        );
        assert_eq!(
            fixture.worker.entries[0].item.title, "what it says now",
            "and the fresh answer is what the bar shows"
        );
    }

    /// The sweep the `NameLost` pump's failure runs: every registered name
    /// the bus cannot find an owner for is reported gone, and every name it
    /// can is left alone. Without it a dead item stays in the registry and
    /// on the bar for the whole session.
    #[test]
    fn the_sweep_finds_the_ownerless_names() {
        let bus = bus_or_panic();
        let registry: std::sync::Arc<std::sync::Mutex<Vec<RegisteredItem>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        {
            let mut items = registry.lock().expect("the registry");
            items.push(RegisteredItem {
                key: ItemKey::new("org.example.Live", DEFAULT_PATH),
                owner: ":1.3".to_owned(),
            });
            items.push(RegisteredItem {
                key: ItemKey::new("org.example.Gone", DEFAULT_PATH),
                owner: ":1.4".to_owned(),
            });
        }
        let _live = publish_item(
            &bus,
            "org.example.Live",
            MockItem {
                title: std::sync::Arc::new(std::sync::Mutex::new("live".to_owned())),
                wedged: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        );

        let gone = sweep_orphans(&bus.connection(), &registry);

        assert_eq!(
            gone,
            vec!["org.example.Gone".to_owned()],
            "only the name with no owner is swept"
        );
    }

    /// The entry cap is the one that bounds churn: a 512 KiB icon is a ~683 KiB
    /// data URL, so the cache is bounded twice over and neither bound is a bound
    /// alone. One icon past the entry cap evicts rather than grows, and the byte
    /// total keeps describing what is left rather than every value ever stored.
    #[test]
    fn the_icon_cache_evicts_at_its_entry_cap() {
        let mut icons: HashMap<IconCacheKey, String> = HashMap::new();
        let mut bytes = 0usize;
        for n in 0..MAX_ICON_CACHE_ENTRIES {
            cache_icon(
                &mut icons,
                &mut bytes,
                (PathBuf::from(format!("/icons/{n}.png")), 1, 0),
                "u".to_owned(),
            );
        }
        assert_eq!(icons.len(), MAX_ICON_CACHE_ENTRIES);
        assert_eq!(bytes, MAX_ICON_CACHE_ENTRIES);

        cache_icon(
            &mut icons,
            &mut bytes,
            (PathBuf::from("/icons/one-more.png"), 1, 0),
            "uu".to_owned(),
        );
        assert_eq!(
            icons.len(),
            MAX_ICON_CACHE_ENTRIES,
            "the cache is not one entry bigger than its cap"
        );
        assert_eq!(
            bytes,
            (MAX_ICON_CACHE_ENTRIES - 1) + 2,
            "the evicted entry's bytes went with it"
        );
        assert!(icons.contains_key(&(PathBuf::from("/icons/one-more.png"), 1, 0)));
    }

    /// The byte cap is the one that bounds memory, and it is checked against the
    /// whole value before it is stored: two icons of half the cap fit exactly,
    /// the third evicts until the sum is under it again, and a value larger than
    /// the cap on its own is refused rather than allowed to evict everything
    /// beside it.
    #[test]
    fn the_icon_cache_evicts_by_bytes() {
        let mut icons: HashMap<IconCacheKey, String> = HashMap::new();
        let mut bytes = 0usize;
        let half = "x".repeat(MAX_ICON_CACHE_BYTES / 2);
        cache_icon(
            &mut icons,
            &mut bytes,
            (PathBuf::from("/icons/a.png"), 1, 0),
            half.clone(),
        );
        cache_icon(
            &mut icons,
            &mut bytes,
            (PathBuf::from("/icons/b.png"), 1, 0),
            half.clone(),
        );
        assert_eq!(icons.len(), 2, "two halves fit exactly");
        assert_eq!(bytes, MAX_ICON_CACHE_BYTES);

        cache_icon(
            &mut icons,
            &mut bytes,
            (PathBuf::from("/icons/c.png"), 1, 0),
            "c".to_owned(),
        );
        assert_eq!(
            icons.len(),
            2,
            "the third icon evicted one of the halves rather than overflow the cap"
        );
        assert!(
            bytes <= MAX_ICON_CACHE_BYTES,
            "{bytes} bytes is over the cap"
        );
        assert_eq!(bytes, half.len() + 1, "one half and the new icon's bytes");
        assert!(
            icons.contains_key(&(PathBuf::from("/icons/c.png"), 1, 0)),
            "the new icon is the one kept"
        );

        let kept = (PathBuf::from("/icons/kept.png"), 1, 0);
        cache_icon(&mut icons, &mut bytes, kept.clone(), "kept".to_owned());
        let before = (icons.len(), bytes);
        cache_icon(
            &mut icons,
            &mut bytes,
            (PathBuf::from("/icons/huge.png"), 1, 0),
            "x".repeat(MAX_ICON_CACHE_BYTES + 1),
        );
        assert_eq!(
            (icons.len(), bytes),
            before,
            "an icon larger than the whole cap is not worth evicting the cache for"
        );
        assert!(icons.contains_key(&kept));
    }

    /// The coalescing timer end to end on the worker: a signal inside the
    /// interval defers instead of sleeping the worker, the flush at the
    /// due instant reads the burst's last state, a forced change bypasses
    /// the throttle outright, a flush that finds the item newly
    /// re-throttled defers again rather than refreshing twice in one
    /// interval, and a disabled tray drains the slot without refreshing.
    #[test]
    fn a_throttled_refresh_defers_to_the_timer_and_flushes_once() {
        let bus = bus_or_panic();
        let title = std::sync::Arc::new(std::sync::Mutex::new("first".to_owned()));
        let _item = publish_item(
            &bus,
            "org.example.Deferred",
            MockItem {
                title: title.clone(),
                wedged: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        );
        let mut fixture = Fixture::new(&bus);
        fixture.worker.enabled = true;
        let key = ItemKey::new("org.example.Deferred", DEFAULT_PATH);

        fixture.worker.register(key.clone());
        assert_eq!(fixture.worker.entries[0].item.title, "first");
        assert_eq!(fixture.last_published()[0].title, "first");

        // A signal inside the interval: deferred, not slept out. The
        // entry keeps what it published, nothing is sent to the shell,
        // and the slot carries the due instant the loop waits on.
        *title.lock().expect("the title") = "second".to_owned();
        fixture.worker.item_changed(&key, false);
        assert_eq!(
            fixture.worker.entries[0].item.title, "first",
            "a throttled signal does not refresh"
        );
        assert!(fixture.published_nothing(), "and publishes nothing");
        assert_eq!(
            earliest_pending_due(&fixture.worker.pending),
            refresh_due(&fixture.worker.entries[0].last_refresh),
            "the slot is deferred to last-refresh plus the interval"
        );

        // The timer has not expired: a flush now takes nothing.
        fixture.worker.flush_due_changes();
        assert_eq!(fixture.worker.entries[0].item.title, "first");
        assert!(fixture.published_nothing());

        // A forced change — a re-registration — bypasses the throttle at
        // once, slot and all, inside the same interval.
        fixture.worker.item_changed(&key, true);
        assert_eq!(
            fixture.worker.entries[0].item.title, "second",
            "a forced refresh reads the new state immediately"
        );
        assert_eq!(fixture.last_published()[0].title, "second");
        assert_eq!(
            earliest_pending_due(&fixture.worker.pending),
            None,
            "the forced change leaves nothing deferred"
        );

        // Another signal inside the new interval defers again; once the
        // interval has passed, the flush reads the burst's last state.
        *title.lock().expect("the title") = "third".to_owned();
        fixture.worker.item_changed(&key, false);
        assert_eq!(fixture.worker.entries[0].item.title, "second");
        fixture.worker.entries[0].last_refresh = Some(
            std::time::Instant::now() - MIN_REFRESH_INTERVAL - std::time::Duration::from_secs(1),
        );
        defer_item_change(
            &fixture.worker.pending,
            &key,
            false,
            std::time::Instant::now(),
        );
        fixture.worker.flush_due_changes();
        assert_eq!(
            fixture.worker.entries[0].item.title, "third",
            "the flush reads the last state in the burst"
        );
        assert_eq!(fixture.last_published()[0].title, "third");
        assert_eq!(earliest_pending_due(&fixture.worker.pending), None);

        // A flush that finds the item refreshed meanwhile — still inside
        // its new interval — re-defers to the new due instant instead of
        // refreshing twice inside one interval.
        *title.lock().expect("the title") = "fourth".to_owned();
        fixture.worker.item_changed(&key, false);
        take_item_change(&fixture.worker.pending, &key);
        defer_item_change(
            &fixture.worker.pending,
            &key,
            false,
            std::time::Instant::now(),
        );
        fixture.worker.flush_due_changes();
        assert_eq!(
            fixture.worker.entries[0].item.title, "third",
            "still throttled at the flush is deferred again, not dropped or read"
        );
        assert!(fixture.published_nothing());
        assert_eq!(
            earliest_pending_due(&fixture.worker.pending),
            refresh_due(&fixture.worker.entries[0].last_refresh),
            "to the restarted interval's due instant"
        );

        // A disabled tray drains the slot at the flush without refreshing
        // or publishing — the pending slot never outlives its disable.
        fixture.worker.enabled = false;
        take_item_change(&fixture.worker.pending, &key);
        defer_item_change(
            &fixture.worker.pending,
            &key,
            false,
            std::time::Instant::now(),
        );
        fixture.worker.flush_due_changes();
        assert_eq!(fixture.worker.entries[0].item.title, "third");
        assert!(fixture.published_nothing());
        assert_eq!(
            earliest_pending_due(&fixture.worker.pending),
            None,
            "drained, not held for the next enabling"
        );
    }

    /// A menu build that runs past the deadline marks the item
    /// unresponsive, with the same convention as a wedged fetch: the
    /// first click pays the timeout once and falls back to the
    /// application's own window, and the next click does not pay it
    /// again — it falls back at once, because the answer is known.
    #[test]
    fn a_menu_build_past_the_deadline_marks_the_item_unresponsive() {
        let bus = bus_or_panic();
        let _menu = publish_wedged_menu(&bus, "org.example.WedgedMenu");
        let mut fixture = Fixture::new(&bus);
        fixture.worker.enabled = true;
        let key = ItemKey::new("org.example.WedgedMenu", DEFAULT_PATH);
        fixture
            .worker
            .entries
            .push(entry("org.example.WedgedMenu", DEFAULT_PATH));
        fixture.worker.entries[0].menu = Some("/MenuBar".to_owned());

        let started = std::time::Instant::now();
        fixture.worker.open_menu(&key.exposed(), 0, 0);
        assert!(
            started.elapsed() >= ITEM_TIMEOUT,
            "the first click waited out the deadline"
        );
        assert!(
            fixture.worker.entries[0].unresponsive,
            "and running past it is what marks the item"
        );
        assert!(
            fixture.worker.open_menus.is_empty(),
            "no menu was built to leave open"
        );

        let started = std::time::Instant::now();
        fixture.worker.open_menu(&key.exposed(), 0, 0);
        assert!(
            started.elapsed() < ITEM_TIMEOUT,
            "the next click falls back at once instead of repaying the timeout"
        );
        assert!(fixture.worker.entries[0].unresponsive);
    }
}
