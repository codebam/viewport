use crate::dbus::sync::connection::BuildBlocking as _;
// SPDX-License-Identifier: GPL-3.0-or-later
//
// What is playing, for the bar.
//
// MPRIS is the one thing every media player on a Linux desktop agrees on: a
// bus name beginning `org.mpris.MediaPlayer2.`, an object at
// `/org/mpris/MediaPlayer2`, and metadata behind it. mpv, Spotify, Firefox and
// every music player publish one, which is why `playerctl` works everywhere
// and why the bar can show a track without knowing what is playing it.
//
// The compositor reads it rather than the shell, for the reason the shell
// reads nothing else either: the page has no bus, and a widget that shelled
// out to `playerctl` twice a second would be two processes a second on an idle
// desktop.
//
// A thread of its own with a channel back, like notifications and the tray.
// Media players are ordinary applications and some of them stop answering
// while they buffer; a compositor that waited on one would drop frames for a
// track title.

use crate::dbus::sync::proxy::BuildBlocking as _;
use crate::dbus::sync::ProxyExt as _;
use crate::dbus_util::Deadline;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex};

use viewport_ipc::event::MprisPlayer;

/// The bus names this watches for.
const PREFIX: &str = "org.mpris.MediaPlayer2.";
const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";

/// How long one player gets to answer before the worker stops waiting.
///
/// Longer than any honest player needs and short enough that a wedged one is
/// a hiccup rather than a hang: media players are ordinary applications and
/// some of them stop answering while they buffer, and a worker that can be
/// parked for minutes by one of them is every click and refresh on the bar
/// parked with it. The same discipline as the tray's `ITEM_TIMEOUT`.
const PLAYER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

/// How long any single call on the connection may run.
///
/// This is what collects the threads [`crate::dbus_util::with_deadline`]
/// walks away from: the worker gives up at `PLAYER_TIMEOUT`, but the thread it
/// handed the proxy to keeps trying until zbus itself gives up. Generous next
/// to `PLAYER_TIMEOUT` on purpose — the deadline that matters is the worker's,
/// and this one must never be what an honest player trips over.
const CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

// Byte ceilings on what a player may put on the bar. MPRIS metadata is D-Bus
// from any application on the session bus, and the shell repaints the whole
// widget from it: a track title is displayed, not stored, but an unbounded one
// still crosses the control socket, enters the shell's queue and allocates in
// a web page. The caps are generous next to real metadata.
const MAX_TITLE: usize = 512;
const MAX_ARTIST: usize = 512;
const MAX_ALBUM: usize = 512;
const MAX_ART: usize = 2048;
/// A data: URL is already-encoded art, not a URL to bound: truncating it
/// produces invalid base64, which is a broken image rather than a smaller
/// one. `icon::art_data_url` has already capped the source file; this is only
/// the outer bound on the string one player can publish.
const MAX_ART_DATA: usize = 16 << 20;

/// Bound cover art without corrupting it: a data URL that is too large is
/// dropped whole, a remote URL is truncated like any other metadata string.
fn bound_art(url: String) -> String {
    let cap = if url.starts_with("data:") {
        MAX_ART_DATA
    } else {
        MAX_ART
    };
    if url.len() <= cap {
        return url;
    }
    tracing::debug!(
        "mpris art is {} bytes, over the {cap} byte cap; dropped",
        url.len()
    );
    String::new()
}

/// Whether a bus name is an MPRIS player.
///
/// The trailing dot in [`PREFIX`] is the boundary: `org.mpris.MediaPlayer2`
/// with nothing after it, and a name that merely begins with the same letters
/// (`org.mpris.MediaPlayer2x.foo`), are not players.
fn is_player_name(name: &str) -> bool {
    name.starts_with(PREFIX)
}

/// The player names in a bus listing, in the bus's order.
///
/// Order matters downstream: [`Worker::preferred_player`] keeps it to break
/// ties between players of equal status.
fn player_names(names: Vec<String>) -> Vec<String> {
    names
        .into_iter()
        .filter(|name| is_player_name(name))
        .collect()
}

/// A player's id: its bus name without the MPRIS prefix.
///
/// `strip_prefix`, not `trim_start_matches`: the latter strips every
/// repetition, so a bus name that repeats the prefix yields an id whose
/// controls are addressed to a different player.
fn player_id(name: &str) -> &str {
    name.strip_prefix(PREFIX).unwrap_or(name)
}

/// Forget players that stopped answering but are no longer on the bus.
///
/// The listing is the authority: a name no longer listed cannot answer again,
/// so keeping its `unresponsive` row would be memory for nothing.
fn prune_unresponsive(unresponsive: &mut HashSet<String>, listed: &[String]) {
    let listed: HashSet<&str> = listed.iter().map(String::as_str).collect();
    unresponsive.retain(|name| listed.contains(name.as_str()));
}

/// The bounded set of players one refresh actually probes.
///
/// The bound and the skip-unresponsive rule both live here: at most
/// [`MAX_PLAYERS_PROBED`] names are probed, and a player known to be wedged
/// is not probed at all. The bound is taken before the skip, so a burst of
/// wedged names among the first entries shrinks the probe set rather than
/// admitting names past the bound.
fn probe_candidates(names: Vec<String>, unresponsive: &HashSet<String>) -> Vec<String> {
    names
        .into_iter()
        .take(MAX_PLAYERS_PROBED)
        .filter(|name| !unresponsive.contains(name))
        .collect()
}

/// How a playback status ranks for display: playing, then paused, then the
/// rest. This is the rule `playerctl` uses, and exact: MPRIS status strings
/// are `Playing`/`Paused`/`Stopped`, so anything else — empty, a player that
/// failed to answer, or a spelling no player sends — ranks last.
fn status_rank(status: &str) -> u8 {
    match status {
        "Playing" => 0,
        "Paused" => 1,
        _ => 2,
    }
}

/// What the thread sends the compositor: which player the bar should show, or
/// nothing when none is running.
#[derive(Debug)]
pub enum Message {
    Player(Option<MprisPlayer>),
}

/// The half the compositor keeps.
#[derive(Default)]
pub struct Mpris {
    worker: Option<mpsc::Sender<Command>>,
    enabled: bool,
    events: Option<smithay::reexports::calloop::channel::Sender<Message>>,
}

impl Mpris {
    /// Where updates go. Called once, when the event loop has a source.
    pub fn attach(&mut self, events: smithay::reexports::calloop::channel::Sender<Message>) {
        self.events = Some(events);
        let enabled = self.enabled;
        self.enabled = false;
        self.set_enabled(enabled);
    }

    /// Whether anything on the bar wants this.
    ///
    /// Off is the default and costs nothing: no connection, no thread, no
    /// match rules. A desktop with no media widget should not be following
    /// every player on the session, and this is the same rule the status
    /// sampler already applies to `wpctl`.
    pub fn set_enabled(&mut self, enabled: bool) {
        if enabled == self.enabled {
            return;
        }
        self.enabled = enabled;
        let Some(events) = self.events.clone() else {
            return;
        };

        if self.worker.is_none() {
            if !enabled {
                return;
            }
            // Starting no longer touches the bus on this thread — the
            // connection is made inside the worker — so there is nothing to
            // fail here, and a bus that never answers is reported through the
            // events channel like any other empty answer.
            self.worker = Some(start(events));
        }
        self.send(Command::Enable(enabled));
    }

    /// A button on the bar.
    pub fn control(&self, action: String) {
        self.send(Command::Control(action));
    }

    fn send(&self, command: Command) {
        if let Some(worker) = self.worker.as_ref() {
            let _ = worker.send(command);
        }
    }
}

enum Command {
    /// Something about some player changed; ask again. Which player and which
    /// property is not worth tracking: the answer is one round trip either
    /// way, and the bar shows one player.
    Refresh,
    /// One or more bus names appeared, were taken again, or went away since
    /// the last look. This is the one event that says a player marked
    /// unresponsive deserves another chance, so the names themselves are in
    /// [`MPRIS_OWNERS_CHANGED`] rather than in the command.
    OwnerChanged,
    Control(String),
    Enable(bool),
}

/// Whether an MPRIS refresh is already queued.
///
/// The signal rule matches any client's `PropertiesChanged` at the MPRIS
/// path, so a flood would otherwise enqueue one `Refresh` — a `ListNames` and
/// a round trip per player — per message, faster than the worker drains them.
/// `dbus_util::pump` takes a plain `fn`, so this is a static rather than a
/// captured flag; there is one MPRIS worker per process.
static MPRIS_REFRESH_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Note that something changed, coalescing a burst into one queued refresh.
///
/// The bit is the only queue here: a player that reports its position every
/// second would otherwise put a `Refresh` behind every message, and the worker
/// would spend its life re-reading a player that has not changed.
fn note_refresh(commands: &mpsc::Sender<Command>) {
    if !MPRIS_REFRESH_PENDING.swap(true, Ordering::AcqRel) {
        let _ = commands.send(Command::Refresh);
    }
}

/// How many bus names one owner-change burst may carry into the worker.
///
/// The names are only needed to clear `unresponsive`; a peer that switches a
/// well-known name on and off in a loop must not grow this list, and the
/// refresh that follows the first name does not need the four-hundredth.
const MAX_OWNER_CHANGES: usize = 256;

/// The most players one refresh probes.
///
/// `ListNames` is a value from the bus daemon, and every name beginning with
/// the MPRIS prefix costs a `PlaybackStatus` round trip — up to the player
/// timeout each for one that has stopped answering. A session with hundreds of
/// names is not a session whose bar can draw hundreds of widgets anyway, so a
/// bounded prefix is the right sample rather than an arbitrary one.
const MAX_PLAYERS_PROBED: usize = 32;

/// Names whose owner changed since the worker last looked, coalesced.
///
/// A `NameOwnerChanged` for an MPRIS name is one `Announce` or `Gone` in the
/// old shape, and both did the same two things: clear the name from
/// `unresponsive` and refresh. One bus peer can flip names in a loop, so the
/// worker gets one command per burst and takes the names from here.
static MPRIS_OWNERS_CHANGED: Mutex<Vec<String>> = Mutex::new(Vec::new());
static MPRIS_OWNERS_PENDING: AtomicBool = AtomicBool::new(false);

/// Note one bus-name transition, coalescing a burst into a single command.
fn note_owner_changed(name: String, commands: &mpsc::Sender<Command>) {
    if let Ok(mut changed) = MPRIS_OWNERS_CHANGED.lock() {
        if changed.len() < MAX_OWNER_CHANGES && !changed.iter().any(|seen| seen == &name) {
            changed.push(name);
        }
    }
    if !MPRIS_OWNERS_PENDING.swap(true, Ordering::AcqRel) {
        let _ = commands.send(Command::OwnerChanged);
    }
}

fn start(events: smithay::reexports::calloop::channel::Sender<Message>) -> mpsc::Sender<Command> {
    let (commands, inbox) = mpsc::channel();

    // Connecting happens here and not on the thread that called `start` —
    // which is the compositor's event loop, on the way out of a configuration
    // reload or the first keystroke in a picker. A round trip to a wedged bus
    // daemon must not stall a frame, and a session with no bus at all is
    // reported through the events channel, the way an empty answer is.
    let (worker_events, worker_commands) = (events.clone(), commands.clone());
    let spawned = std::thread::Builder::new()
        .name("mpris".to_owned())
        .spawn(move || {
            let connection = match crate::dbus::sync::connection::Builder::session()
                .method_timeout(CALL_TIMEOUT)
                .build_blocking()
            {
                Ok(connection) => connection,
                Err(e) => {
                    tracing::warn!("media controls are unavailable: {e:#}");
                    let _ = worker_events.send(Message::Player(None));
                    return;
                }
            };

            // Everything a player says about itself comes through one signal,
            // and this takes it for every player at once rather than
            // subscribing per player: a rule per player would mean adding and
            // removing them as players come and go, for a message that is
            // cheap to over-receive.
            if let Err(e) = crate::dbus_util::pump(
                connection.clone(),
                worker_commands.clone(),
                "mpris-signals",
                format!("type='signal',interface='org.freedesktop.DBus.Properties',path='{PATH}'"),
                |_, commands| note_refresh(commands),
                |_| {},
            ) {
                tracing::warn!("media controls: could not follow players: {e:#}");
            }
            // And players appearing or going away, which is not a property of
            // anything — and which is also the only notice a wedged player
            // ever gives that it is back.
            if let Err(e) = crate::dbus_util::pump(
                connection.clone(),
                worker_commands.clone(),
                "mpris-signals",
                "type='signal',sender='org.freedesktop.DBus',\
                 interface='org.freedesktop.DBus',member='NameOwnerChanged'"
                    .to_owned(),
                |message, commands| {
                    let Ok((name, _old, _new)) =
                        message.body().deserialize::<(String, String, String)>()
                    else {
                        return;
                    };
                    if !name.starts_with(PREFIX) {
                        return;
                    }
                    // An empty new owner is the name being given up, which is
                    // the player dying; a new one is it announcing itself.
                    // Both clear `unresponsive` and refresh, so one coalesced
                    // command carries either.
                    note_owner_changed(name, commands);
                },
                |_| {},
            ) {
                tracing::warn!("media controls: could not follow the bus: {e:#}");
            }

            Worker::new(connection, worker_events).run(&inbox);
        });

    if spawned.is_err() {
        tracing::warn!("media controls: the worker could not start");
        let _ = events.send(Message::Player(None));
    }
    commands
}

struct Worker {
    connection: crate::dbus::sync::Connection,
    events: smithay::reexports::calloop::channel::Sender<Message>,
    /// What was last sent, so an unchanged sample costs the shell nothing. A
    /// player that reports its position through `PropertiesChanged` — several
    /// do, every second — would otherwise redraw the desktop on a timer.
    last: Option<MprisPlayer>,
    enabled: bool,
    /// The players that stopped answering outright, by bus name. A property
    /// that is merely missing is ordinary; a fetch that ran past
    /// [`PLAYER_TIMEOUT`] means the process behind the name is wedged, and
    /// asking it again on every signal would be paying its timeout over and
    /// over — for as long as it keeps sending signals it cannot answer for.
    /// Skipped until it re-announces itself through `Announce`.
    unresponsive: HashSet<String>,
}

impl Worker {
    fn new(
        connection: crate::dbus::sync::Connection,
        events: smithay::reexports::calloop::channel::Sender<Message>,
    ) -> Self {
        Self {
            connection,
            events,
            last: None,
            enabled: false,
            unresponsive: HashSet::new(),
        }
    }

    fn run(mut self, inbox: &mpsc::Receiver<Command>) {
        while let Ok(command) = inbox.recv() {
            match command {
                Command::Enable(enabled) => {
                    self.enabled = enabled;
                    if enabled {
                        // A signal that arrived while the widget was off queued
                        // one Refresh and left the coalescing bit set; that
                        // command was then swallowed by the disabled arm below.
                        // Clearing it here is what stops the bit from silencing
                        // every signal for the rest of the session.
                        MPRIS_REFRESH_PENDING.store(false, std::sync::atomic::Ordering::Release);
                        self.refresh();
                    } else {
                        // Nothing on the bar, rather than the last thing that
                        // was playing left behind on it.
                        self.last = None;
                        let _ = self.events.send(Message::Player(None));
                    }
                }
                // Both coalesced commands come before the disabled arm: their
                // bits have to come back down even while the widget is off, or
                // the first burst after it is enabled would be the last one
                // ever seen.
                Command::Refresh => {
                    MPRIS_REFRESH_PENDING.store(false, Ordering::Release);
                    if self.enabled {
                        self.refresh();
                    }
                }
                Command::OwnerChanged => {
                    MPRIS_OWNERS_PENDING.store(false, Ordering::Release);
                    let changed = MPRIS_OWNERS_CHANGED
                        .lock()
                        .map(|mut changed| std::mem::take(&mut *changed))
                        .unwrap_or_default();
                    for name in changed {
                        self.unresponsive.remove(&name);
                    }
                    if self.enabled {
                        // A name that is gone no longer answers `ListNames`, so
                        // the refresh shows whatever is left, or nothing.
                        self.refresh();
                    }
                }
                _ if !self.enabled => {}
                Command::Control(action) => self.control(&action),
            }
        }
    }

    /// Which player the bar shows, and what it says.
    fn refresh(&mut self) {
        let player = self.pick().and_then(|name| self.read(&name));
        if player == self.last {
            return;
        }
        self.last = player.clone();
        let _ = self.events.send(Message::Player(player));
    }

    /// The player worth showing.
    ///
    /// One that is playing wins over one that is paused, and a paused one over
    /// one that is stopped — which is the rule `playerctl` uses and the one a
    /// person would apply looking at the screen. Ties go to the first name the
    /// bus lists, which is stable for as long as those players are running.
    /// A player marked unresponsive is not a candidate at all: asking it would
    /// be four seconds of waiting for a known answer.
    fn pick(&mut self) -> Option<String> {
        let listed = crate::dbus_util::with_deadline(PLAYER_TIMEOUT, "mpris-names", {
            let connection = self.connection.clone();
            move || {
                // `list_names` answers in `fdo::Error`; one conversion puts it
                // in the same shape every other bus answer takes here.
                crate::dbus::sync::bus_proxy(&connection).and_then(|proxy| {
                    crate::dbus::sync::DBusProxyExt::list_names(&proxy).map_err(zbus::Error::from)
                })
            }
        });
        let listed = match listed {
            Deadline::Answered(Ok(listed)) => listed,
            // A refusal and an expiry both leave no player to show; the next
            // signal asks again.
            Deadline::Answered(Err(_)) | Deadline::Expired => return None,
            Deadline::Unspawned(error) => {
                tracing::warn!("mpris: the bus could not be asked: no deadline thread: {error}");
                return None;
            }
        };
        let names = player_names(
            listed
                .into_iter()
                .map(|name| name.as_str().to_owned())
                .collect(),
        );

        // The list is the authority: a name no longer on the bus cannot answer
        // again, so keeping its `unresponsive` row would be memory for
        // nothing. And probing is bounded, because one round trip here can be
        // the player timeout and a hundred fake names would be a hundred of
        // them back to back.
        prune_unresponsive(&mut self.unresponsive, &names);
        let mut ranked: Vec<(u8, String)> = Vec::new();
        for name in probe_candidates(names, &self.unresponsive) {
            let rank = status_rank(&self.status(name.as_str()));
            ranked.push((rank, name));
        }
        Self::preferred_player(ranked)
    }

    /// The best status rank, keeping the bus's list order when ranks tie.
    fn preferred_player(ranked: Vec<(u8, String)>) -> Option<String> {
        ranked
            .into_iter()
            .min_by_key(|(rank, _)| *rank)
            .map(|(_, name)| name)
    }

    fn status(&mut self, name: &str) -> String {
        let Some(proxy) = self.proxy(name) else {
            return String::new();
        };
        match crate::dbus_util::with_deadline(PLAYER_TIMEOUT, "mpris-status", move || {
            proxy.property::<String>("PlaybackStatus")
        }) {
            Deadline::Answered(Ok(status)) => status,
            Deadline::Answered(Err(_)) => String::new(),
            Deadline::Expired => {
                self.stopped_answering(name);
                String::new()
            }
            // Nothing was asked, so nothing is known about the player: it is
            // not marked unresponsive over a thread this process could not get.
            Deadline::Unspawned(error) => {
                tracing::warn!("mpris: {name} could not be asked: no deadline thread: {error}");
                String::new()
            }
        }
    }

    /// Note that a player has stopped answering, once.
    fn stopped_answering(&mut self, name: &str) {
        if self.unresponsive.insert(name.to_owned()) {
            tracing::warn!(
                "media player {name} stopped answering; skipping it until it re-announces"
            );
        }
    }

    /// Everything the bar draws, from one player's answers.
    ///
    /// Split from the bus reads so the fallback rules — a missing field is an
    /// empty string rather than no player, wrong-typed values count as
    /// missing, and a player with nothing to say is no player at all — are
    /// testable without a bus.
    fn from_metadata(
        name: &str,
        metadata: HashMap<String, zbus::OwnedVariant>,
        status: String,
        can_go_next: bool,
        can_go_previous: bool,
        can_pause: bool,
        can_play: bool,
    ) -> Option<MprisPlayer> {
        let text = |key: &str| -> String {
            metadata
                .get(key)
                .and_then(|value| <&str>::try_from(value).ok())
                .unwrap_or_default()
                .to_owned()
        };
        // Artists are a list, because a track can have several, and every
        // player sends one even for the single case.
        let artist = crate::text::truncate(
            &metadata
                .get("xesam:artist")
                .and_then(|value| <Vec<String>>::try_from(value.clone()).ok())
                .unwrap_or_default()
                .join(", "),
            MAX_ARTIST,
            "mpris artist",
        );
        let title = crate::text::truncate(&text("xesam:title"), MAX_TITLE, "mpris title");

        // A player that is running with nothing loaded — a browser that has
        // published the interface for a tab that has no media yet — has
        // nothing worth a widget.
        if title.is_empty() && artist.is_empty() && status.is_empty() {
            return None;
        }

        Some(MprisPlayer {
            // The bus name without the prefix, which is what a player calls
            // itself: `spotify`, `mpv`, `firefox.instance_1_15`.
            // `strip_prefix`, not `trim_start_matches`: the latter strips every
            // repetition, so a bus name that repeats the prefix yields an id
            // whose controls are addressed to a different player.
            id: player_id(name).to_owned(),
            title,
            artist,
            album: crate::text::truncate(&text("xesam:album"), MAX_ALBUM, "mpris album"),
            status: status.to_lowercase(),
            art: bound_art(art_url(&text("mpris:artUrl"))),
            can_go_next,
            can_go_previous,
            // Two properties, and a player answers both — `CanPause` is false
            // for a live stream that can only be stopped, and a button that
            // does nothing is worse than no button.
            can_pause,
            can_play,
        })
    }

    /// Everything the bar draws, from one player.
    ///
    /// Every property read runs under one deadline, on a thread of its own:
    /// this is where a buffering player used to park the whole bar. What comes
    /// back is turned into the widget's shape here, off the stopwatch.
    fn read(&mut self, name: &str) -> Option<MprisPlayer> {
        let proxy = self.proxy(name)?;
        let fetched = crate::dbus_util::with_deadline(PLAYER_TIMEOUT, "mpris-read", move || {
            let metadata: HashMap<String, zbus::OwnedVariant> =
                proxy.property("Metadata").unwrap_or_default();
            (
                metadata,
                proxy
                    .property::<String>("PlaybackStatus")
                    .unwrap_or_default(),
                proxy.property("CanGoNext").unwrap_or(false),
                proxy.property("CanGoPrevious").unwrap_or(false),
                proxy.property("CanPause").unwrap_or(false),
                proxy.property("CanPlay").unwrap_or(false),
            )
        });
        let (metadata, status, can_go_next, can_go_previous, can_pause, can_play) = match fetched {
            Deadline::Answered(fields) => fields,
            Deadline::Expired => {
                self.stopped_answering(name);
                return None;
            }
            // Not asked is not the player's failure — see [`Self::status`].
            Deadline::Unspawned(error) => {
                tracing::warn!("mpris: {name} could not be asked: no deadline thread: {error}");
                return None;
            }
        };
        Self::from_metadata(
            name,
            metadata,
            status,
            can_go_next,
            can_go_previous,
            can_pause,
            can_play,
        )
    }

    /// A button, sent to whichever player the bar is showing.
    ///
    /// Named rather than passed through: this is a string from a page, and the
    /// interface has methods that a bar has no business calling — `OpenUri`
    /// takes a URI and `SetPosition` takes a track.
    fn control(&self, action: &str) {
        let Some(method) = control_method(action) else {
            tracing::debug!("no such media action {action:?}");
            return;
        };
        let Some(name) = self
            .last
            .as_ref()
            .map(|player| format!("{PREFIX}{}", player.id))
        else {
            return;
        };
        let Some(proxy) = self.proxy(&name) else {
            return;
        };
        if let Err(e) = proxy.notify(method, &()) {
            tracing::debug!("{name}: {method} failed: {e}");
        }
    }

    fn proxy(&self, name: &str) -> Option<crate::dbus::sync::Proxy<'static>> {
        crate::dbus::sync::proxy::Builder::new(&self.connection)
            .destination(name.to_owned())
            .path(PATH)
            .interface(PLAYER)
            // The properties change constantly and the signal is what this
            // listens to; a cache would be a second subscription per player.
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build_blocking()
            .ok()
    }
}

/// The MPRIS method a bar action names, if the bar may name one.
///
/// The four verbs on the widget, exactly as the shell sends them. Anything
/// else — including `Seek` and `SetPosition`, which the bar does not expose —
/// is `None`, and the worker logs it rather than passing it through: a string
/// from a page must not reach methods that take a URI or a track.
fn control_method(action: &str) -> Option<&'static str> {
    match action {
        "play-pause" => Some("PlayPause"),
        "next" => Some("Next"),
        "previous" => Some("Previous"),
        "stop" => Some("Stop"),
        _ => None,
    }
}

/// Cover art, as something the shell can draw.
///
/// Players send a URL: a `file://` path for a local library, an `https://` one
/// for a streaming service, and occasionally a `data:` URL already. The first
/// is read and encoded here — the shell may be loaded over `http://`, where a
/// `file://` image is refused — and the second is passed through, because the
/// page can fetch it and this compositor has no business making outbound
/// requests on a desktop's behalf.
///
/// A `file://` path is an instruction to open a file, published by whoever
/// could speak on the session bus, and what comes back is base64ed straight
/// into a page that may have been loaded over plain http. So the instruction
/// is taken only within narrow limits: not out of the pseudo-filesystems,
/// and only for names that claim to be pictures — which is also what keeps
/// the legitimate case working, since cover caches live under `~/.cache` and
/// `~/.local/share` and hold files called `folder.jpg`. [`icon::art_data_url`]
/// applies the rest of the discipline: regular files only, and a size cap.
fn art_url(url: &str) -> String {
    if url.is_empty() || url.starts_with("data:") || url.starts_with("https://") {
        return url.to_owned();
    }
    let Some(path) = url.strip_prefix("file://") else {
        // An unknown scheme is dropped rather than handed on: what would
        // reach the page is an image element that cannot load.
        return String::new();
    };
    // `mpris:artUrl` is a URI, so a space arrives as `%20`; the filesystem
    // wants the decoded path. Keep `+` literal, as a URL path requires.
    let path = crate::config::percent_decode(path);
    let path = std::path::Path::new(&path);
    if in_pseudo_filesystem(path) {
        tracing::debug!("cover art from {} refused", path.display());
        return String::new();
    }
    crate::icon::art_data_url(path).unwrap_or_default()
}

/// Whether a path lives somewhere the kernel synthesises rather than stores.
///
/// `/proc`, `/sys` and `/dev` hold files whose contents are whatever the
/// kernel makes them — endless zeros, other processes' memory, device
/// streams. Nothing there is a picture, the extension on the name proves
/// nothing about what a read of it returns, and several of them never end.
/// Checked before the extension for exactly that reason: `zero.png` is still
/// `/dev/zero`.
///
/// Shared with [`crate::sound`], which refuses a `sound-file` hint the same
/// way: the two are the bus-supplied paths that reach a file reader.
pub(crate) fn in_pseudo_filesystem(path: &std::path::Path) -> bool {
    use std::path::Component;
    // Only an absolute path names one of these directories: `sounds/dev/…`
    // relative to the working directory is a directory someone made, not
    // `/dev`, and refusing it by name would be a false positive.
    let mut components = path.components();
    if components.next() != Some(Component::RootDir) {
        return false;
    }
    matches!(
        components.next(),
        Some(Component::Normal(name)) if name == "proc" || name == "sys" || name == "dev"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A remote cover is passed through and a local one is read; anything
    /// else is dropped rather than handed to a page that cannot fetch it.
    #[test]
    fn cover_art_is_a_url_the_page_can_actually_draw() {
        assert_eq!(art_url(""), "");
        assert_eq!(art_url("https://cdn/x.jpg"), "https://cdn/x.jpg");
        assert_eq!(
            art_url("data:image/png;base64,AA=="),
            "data:image/png;base64,AA=="
        );
        assert_eq!(art_url("ftp://host/x.png"), "");
        // A file that is not there reads as no art, not as a broken image.
        assert_eq!(art_url("file:///nonexistent/cover.png"), "");
    }

    /// A private key is not a picture, whatever a player claims. The
    /// extension is the whole gate here — which is also why it holds without
    /// a path allowlist: cover caches are full of `folder.jpg` under
    /// `~/.cache`, and nothing anyone legitimately ships as art is called
    /// `id_rsa`.
    #[test]
    fn art_is_not_a_window_onto_the_filesystem() {
        assert_eq!(art_url("file:///home/user/.ssh/id_rsa"), "");
        assert_eq!(art_url("file:///etc/passwd"), "");
    }

    /// The pseudo-filesystems are refused by name, ahead of any other check,
    /// because their files lie about what they are: `/dev/zero` reports no
    /// size at all and never stops being read.
    #[test]
    fn the_pseudo_filesystems_are_refused_by_name() {
        use std::path::Path;
        assert!(in_pseudo_filesystem(Path::new("/proc/self/environ")));
        assert!(in_pseudo_filesystem(Path::new("/sys/class/../zero.png")));
        assert!(in_pseudo_filesystem(Path::new("/dev/shm/cover.png")));
        assert!(!in_pseudo_filesystem(Path::new(
            "/home/user/.cache/covers/folder.jpg"
        )));
        assert!(!in_pseudo_filesystem(Path::new("/protection/cover.png")));
    }

    /// A percent-encoded local URL names the same cover as its decoded path.
    #[test]
    fn a_percent_encoded_local_cover_reaches_the_page() {
        let dir = scratch("encoded").join("My Covers");
        std::fs::create_dir_all(&dir).expect("a cover directory");
        let path = dir.join("folder.jpg");
        std::fs::write(&path, b"\xff\xd8\xff\xe0not really a jpeg").expect("a cover");
        let url = format!("file://{}", path.display()).replace(' ', "%20");
        let art = art_url(&url);
        assert!(
            art.starts_with("data:image/jpeg;base64,"),
            "the encoded cover did not survive: {art}"
        );
        let _ = std::fs::remove_dir_all(dir.parent().expect("the scratch directory"));
    }

    /// A scratch directory for the tests that need real files.
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("viewport-mpris-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        dir
    }

    /// A file over the cap is refused rather than read — this one is sparse,
    /// so the refusal happens on its reported size and nothing reads nine
    /// megabytes of anything.
    #[test]
    fn an_oversized_cover_is_refused_rather_than_read() {
        let dir = scratch("oversized");
        let path = dir.join("cover.png");
        let file = std::fs::File::create(&path).expect("a big empty file");
        file.set_len(crate::icon::MAX_ART + 1).expect("its size");
        drop(file);
        assert_eq!(art_url(&format!("file://{}", path.display())), "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// And the ordinary case still works: a JPEG in an album folder reaches
    /// the page as something it can draw.
    #[test]
    fn a_local_cover_still_reaches_the_page() {
        let dir = scratch("local");
        let path = dir.join("folder.jpg");
        std::fs::write(&path, b"\xff\xd8\xff\xe0not really a jpeg").expect("a cover");
        let url = art_url(&format!("file://{}", path.display()));
        assert!(
            url.starts_with("data:image/jpeg;base64,"),
            "the cover did not survive: {url}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A signal that arrived while the widget was off queued a Refresh the
    /// disabled worker swallowed, but left the coalescing bit set. Enabling the
    /// widget clears it, so the next signal is heard; without that the widget
    /// never updates again for the life of the session.
    #[test]
    fn a_refresh_swallowed_while_disabled_does_not_silence_the_next_signal() {
        use std::sync::atomic::Ordering;
        let (commands, inbox) = mpsc::channel();
        MPRIS_REFRESH_PENDING.store(false, Ordering::Release);
        note_refresh(&commands);
        assert!(
            inbox.try_recv().is_ok(),
            "the first signal queues a refresh"
        );
        assert!(
            MPRIS_REFRESH_PENDING.load(Ordering::Acquire),
            "the burst is coalesced"
        );
        note_refresh(&commands);
        assert!(inbox.try_recv().is_err(), "a second signal is coalesced");
        // What `Command::Enable(true)` does before its own refresh.
        MPRIS_REFRESH_PENDING.store(false, Ordering::Release);
        note_refresh(&commands);
        assert!(
            inbox.try_recv().is_ok(),
            "a signal after the widget came back was silenced by a stale pending bit"
        );
    }

    /// A peer flipping an MPRIS name in a loop must not put one command per
    /// message into the worker's channel, and the names have to survive until
    /// the worker takes them: clearing `unresponsive` is why they are carried
    /// at all.
    #[test]
    fn an_owner_change_burst_is_coalesced_into_one_command() {
        let (commands, inbox) = mpsc::channel();
        MPRIS_OWNERS_PENDING.store(false, Ordering::Release);
        MPRIS_OWNERS_CHANGED.lock().unwrap().clear();
        note_owner_changed("org.mpris.MediaPlayer2.a".to_owned(), &commands);
        note_owner_changed("org.mpris.MediaPlayer2.b".to_owned(), &commands);
        assert!(
            matches!(inbox.try_recv(), Ok(Command::OwnerChanged)),
            "the first name queues the one command"
        );
        assert!(
            inbox.try_recv().is_err(),
            "the rest of the burst is coalesced"
        );
        let names = std::mem::take(&mut *MPRIS_OWNERS_CHANGED.lock().unwrap());
        assert!(names.contains(&"org.mpris.MediaPlayer2.b".to_owned()));

        // The worker clears the bit when it takes the command; the next
        // change must then be seen again.
        MPRIS_OWNERS_PENDING.store(false, Ordering::Release);
        note_owner_changed("org.mpris.MediaPlayer2.c".to_owned(), &commands);
        assert!(matches!(inbox.try_recv(), Ok(Command::OwnerChanged)));
    }

    /// Two players with the same playback status keep the order the bus listed
    /// them in. Tuple ordering would compare their names as a tiebreaker and
    /// silently switch the widget to the alphabetically first player instead.
    #[test]
    fn equal_status_keeps_the_first_player_in_bus_order() {
        let ranked = vec![
            (0, "z-player".to_owned()),
            (0, "a-player".to_owned()),
            (1, "paused-player".to_owned()),
        ];
        assert_eq!(
            Worker::preferred_player(ranked).as_deref(),
            Some("z-player")
        );
        assert_eq!(Worker::preferred_player(Vec::new()), None);
        let reversed = vec![(1, "paused".to_owned()), (0, "playing".to_owned())];
        assert_eq!(
            Worker::preferred_player(reversed).as_deref(),
            Some("playing")
        );
    }

    /// A bus name is a player only with the prefix and something after it.
    /// The dot is part of the prefix, so the bare interface name and a name
    /// that merely starts with the same letters are not players.
    #[test]
    fn only_names_after_the_prefix_are_players() {
        let names = vec![
            "org.freedesktop.DBus".to_owned(),
            ":1.42".to_owned(),
            "org.mpris.MediaPlayer2".to_owned(),
            "org.mpris.MediaPlayer2x.spotify".to_owned(),
            "org.mpris.MediaPlayer2.".to_owned(),
            "org.mpris.MediaPlayer2.spotify".to_owned(),
            "org.mpris.MediaPlayer2.firefox.instance_1_15".to_owned(),
        ];
        assert_eq!(
            player_names(names),
            [
                "org.mpris.MediaPlayer2.",
                "org.mpris.MediaPlayer2.spotify",
                "org.mpris.MediaPlayer2.firefox.instance_1_15",
            ]
        );
        assert!(!is_player_name("org.mpris.MediaPlayer2"));
        assert!(!is_player_name("org.mpris.MediaPlayer2x.foo"));
        assert!(is_player_name("org.mpris.MediaPlayer2.mpd"));
    }

    /// The id is one prefix stripped, not every repetition of it: an id that
    /// begins with the prefix's own text must survive so controls address the
    /// player they were read from.
    #[test]
    fn a_player_id_strips_one_prefix_only() {
        assert_eq!(player_id("org.mpris.MediaPlayer2.spotify"), "spotify");
        assert_eq!(
            player_id("org.mpris.MediaPlayer2.org.mpris.MediaPlayer2.mpd"),
            "org.mpris.MediaPlayer2.mpd"
        );
        assert_eq!(player_id("not-a-player"), "not-a-player");
    }

    /// Playing beats paused beats stopped, and anything unrecognised —
    /// including the empty string a failed read returns — is stopped's rank.
    /// Matching is exact: MPRIS status strings are capitalised, so a
    /// lowercased or unknown spelling earns no better than last.
    #[test]
    fn playback_statuses_rank_playing_first() {
        assert_eq!(status_rank("Playing"), 0);
        assert_eq!(status_rank("Paused"), 1);
        assert_eq!(status_rank("Stopped"), 2);
        assert_eq!(status_rank(""), 2);
        assert_eq!(status_rank("playing"), 2);
        assert_eq!(status_rank("Buffering"), 2);
    }

    /// One refresh probes at most the bounded prefix, and never a player
    /// already known wedged. The bound comes first: wedged names inside the
    /// prefix shrink the probe set; names past the bound are not admitted to
    /// replace them.
    #[test]
    fn probing_is_bounded_and_skips_unresponsive_players() {
        let names: Vec<String> = (0..MAX_PLAYERS_PROBED + 5)
            .map(|i| format!("org.mpris.MediaPlayer2.p{i}"))
            .collect();
        let none_wedged = HashSet::new();
        assert_eq!(
            probe_candidates(names.clone(), &none_wedged).len(),
            MAX_PLAYERS_PROBED
        );

        let mut wedged: HashSet<String> = HashSet::new();
        wedged.insert("org.mpris.MediaPlayer2.p0".to_owned());
        wedged.insert("org.mpris.MediaPlayer2.p1".to_owned());
        let probed = probe_candidates(names, &wedged);
        assert_eq!(probed.len(), MAX_PLAYERS_PROBED - 2);
        assert_eq!(probed[0], "org.mpris.MediaPlayer2.p2");
        assert!(!probed.contains(&"org.mpris.MediaPlayer2.p32".to_owned()));
    }

    /// A name that left the bus no longer earns its `unresponsive` row; one
    /// still listed keeps it, so it is skipped until it re-announces.
    #[test]
    fn unresponsive_names_for_absent_players_are_forgotten() {
        let mut unresponsive: HashSet<String> = HashSet::from([
            "org.mpris.MediaPlayer2.gone".to_owned(),
            "org.mpris.MediaPlayer2.wedged".to_owned(),
        ]);
        prune_unresponsive(
            &mut unresponsive,
            &["org.mpris.MediaPlayer2.wedged".to_owned()],
        );
        assert!(!unresponsive.contains("org.mpris.MediaPlayer2.gone"));
        assert!(unresponsive.contains("org.mpris.MediaPlayer2.wedged"));

        prune_unresponsive(&mut unresponsive, &[]);
        assert!(unresponsive.is_empty());
    }

    /// Build a metadata map the way a player's `PropertiesChanged` arrives:
    /// string keys, each value a variant of whatever type was sent.
    fn meta(entries: Vec<(&str, zbus::OwnedVariant)>) -> HashMap<String, zbus::OwnedVariant> {
        entries
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect()
    }

    fn text_variant(text: &str) -> zbus::OwnedVariant {
        zbus::OwnedVariant::from(zbus::Str::from(text))
    }

    fn artists_variant(artists: Vec<&str>) -> zbus::OwnedVariant {
        zbus::OwnedVariant::try_from(zbus::Variant::from(
            artists
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<String>>(),
        ))
        .expect("a variant of artist names")
    }

    /// A player that omits a field entirely — no album, no art, no artist —
    /// still reaches the bar: the missing fields are empty strings, and the
    /// title it did send stands. The capability flags pass through as read.
    #[test]
    fn absent_metadata_fields_fall_back_to_empty_strings() {
        let metadata = meta(vec![("xesam:title", text_variant("Rhubarb"))]);
        let player = Worker::from_metadata(
            "org.mpris.MediaPlayer2.spotify",
            metadata,
            "Playing".to_owned(),
            true,
            false,
            true,
            true,
        )
        .expect("a titled player is worth a widget");
        assert_eq!(player.id, "spotify");
        assert_eq!(player.title, "Rhubarb");
        assert_eq!(player.artist, "");
        assert_eq!(player.album, "");
        assert_eq!(player.art, "");
        assert_eq!(player.status, "playing");
        assert!(player.can_go_next);
        assert!(!player.can_go_previous);
        assert!(player.can_pause);
        assert!(player.can_play);
    }

    /// Full metadata reads through whole: title, every artist joined, album,
    /// a remote art URL passed on, and the repeated-prefix id preserved.
    #[test]
    fn complete_metadata_reads_through() {
        let metadata = meta(vec![
            ("xesam:title", text_variant("Windowlicker")),
            ("xesam:artist", artists_variant(vec!["Aphex Twin", "AFX"])),
            ("xesam:album", text_variant("Drukqs")),
            ("mpris:artUrl", text_variant("https://cdn/cover.jpg")),
            ("mpris:trackid", text_variant("/org/track/1")),
            ("xesam:url", text_variant("file:///music/x.flac")),
        ]);
        let player = Worker::from_metadata(
            "org.mpris.MediaPlayer2.org.mpris.MediaPlayer2.mpd",
            metadata,
            "Paused".to_owned(),
            false,
            true,
            false,
            false,
        )
        .expect("a complete player");
        assert_eq!(player.id, "org.mpris.MediaPlayer2.mpd");
        assert_eq!(player.title, "Windowlicker");
        assert_eq!(player.artist, "Aphex Twin, AFX");
        assert_eq!(player.album, "Drukqs");
        assert_eq!(player.art, "https://cdn/cover.jpg");
        assert_eq!(player.status, "paused");
        assert!(!player.can_go_next);
        assert!(player.can_go_previous);
        assert!(!player.can_pause);
        assert!(!player.can_play);
    }

    /// A value of the wrong type — a number where a title belongs, a bare
    /// string where the artist list belongs — counts as absent, not as a
    /// panic or a wrong player. The field the player did send correctly
    /// still stands.
    #[test]
    fn wrongly_typed_metadata_counts_as_absent() {
        let metadata = meta(vec![
            ("xesam:title", zbus::OwnedVariant::from(42u32)),
            ("xesam:artist", text_variant("NotAList")),
            ("xesam:album", zbus::OwnedVariant::from(true)),
            ("xesam:trackNumber", zbus::OwnedVariant::from(3i32)),
        ]);
        let player = Worker::from_metadata(
            "org.mpris.MediaPlayer2.firefox",
            metadata,
            "Stopped".to_owned(),
            false,
            false,
            false,
            false,
        )
        .expect("a status alone is worth a widget");
        assert_eq!(player.title, "");
        assert_eq!(player.artist, "");
        assert_eq!(player.album, "");
        assert_eq!(player.art, "");
        assert_eq!(player.status, "stopped");
    }

    /// A player with nothing loaded — empty metadata and no status — is not
    /// a player at all; but any one of the three signals the player exists
    /// is enough to show it.
    #[test]
    fn a_player_with_nothing_to_say_is_no_player() {
        let empty = || meta(vec![]);
        assert!(Worker::from_metadata(
            "org.mpris.MediaPlayer2.browser",
            empty(),
            String::new(),
            false,
            false,
            false,
            false,
        )
        .is_none());

        let by_status = Worker::from_metadata(
            "org.mpris.MediaPlayer2.browser",
            empty(),
            "Playing".to_owned(),
            false,
            false,
            false,
            false,
        )
        .expect("a status alone");
        assert_eq!(by_status.title, "");
        assert_eq!(by_status.status, "playing");

        let by_title = Worker::from_metadata(
            "org.mpris.MediaPlayer2.browser",
            meta(vec![("xesam:title", text_variant("Tab audio"))]),
            String::new(),
            false,
            false,
            false,
            false,
        )
        .expect("a title alone");
        assert_eq!(by_title.status, "");

        let by_artist = Worker::from_metadata(
            "org.mpris.MediaPlayer2.browser",
            meta(vec![("xesam:artist", artists_variant(vec!["Someone"]))]),
            String::new(),
            false,
            false,
            false,
            false,
        )
        .expect("an artist alone");
        assert_eq!(by_artist.title, "");
        assert_eq!(by_artist.artist, "Someone");
    }

    /// An empty artist list and present-but-empty title join to nothing and
    /// do not keep a silent player on the bar.
    #[test]
    fn empty_artist_list_and_empty_title_count_as_absent() {
        let metadata = meta(vec![
            ("xesam:title", text_variant("")),
            ("xesam:artist", artists_variant(vec![])),
            ("xesam:album", text_variant("An album alone is not a track")),
        ]);
        assert!(Worker::from_metadata(
            "org.mpris.MediaPlayer2.quiet",
            metadata,
            String::new(),
            false,
            false,
            false,
            false,
        )
        .is_none());
    }

    /// The four actions the bar sends map to their MPRIS methods.
    #[test]
    fn bar_actions_map_to_their_mpris_methods() {
        assert_eq!(control_method("play-pause"), Some("PlayPause"));
        assert_eq!(control_method("next"), Some("Next"));
        assert_eq!(control_method("previous"), Some("Previous"));
        assert_eq!(control_method("stop"), Some("Stop"));
    }

    /// Anything else the page sends is refused — including the seek-shaped
    /// verbs the bar does not expose, the MPRIS method names themselves, and
    /// near-misses with stray casing or whitespace. A string from a page
    /// must not reach `SetPosition`, `Seek`, or `OpenUri`.
    #[test]
    fn unknown_actions_are_refused_rather_than_passed_through() {
        for action in [
            "",
            "play",
            "pause",
            "PlayPause",
            "Next",
            "PLAY-PAUSE",
            "play-pause ",
            " play-pause",
            "seek",
            "Seek",
            "set-position",
            "SetPosition",
            "open-uri",
            "OpenUri",
            "raise",
            "quit",
        ] {
            assert_eq!(
                control_method(action),
                None,
                "{action:?} must not reach a player"
            );
        }
    }

    /// A cover art URL from an `http://` player is not passed to the page;
    /// `art_url` drops unknown schemes and `bound_art` then has an empty
    /// string to bound.
    #[test]
    fn an_http_art_url_is_dropped_not_passed_through() {
        let metadata = meta(vec![
            ("xesam:title", text_variant("Stream")),
            ("mpris:artUrl", text_variant("http://cdn/x.jpg")),
        ]);
        let player = Worker::from_metadata(
            "org.mpris.MediaPlayer2.streamer",
            metadata,
            "Playing".to_owned(),
            false,
            false,
            false,
            false,
        )
        .expect("a titled player");
        assert_eq!(player.art, "");
    }

    #[test]
    fn metadata_is_capped_without_splitting_a_character() {
        // A two-byte character at the cut point moves the cut one byte left.
        assert_eq!(crate::text::truncate("aé", 2, "mpris title"), "a");
        assert_eq!(crate::text::truncate("aé", 3, "mpris title"), "aé");
        assert_eq!(crate::text::truncate("short", 64, "mpris title"), "short");

        let long = "x".repeat(MAX_TITLE * 3);
        assert_eq!(
            crate::text::truncate(&long, MAX_TITLE, "mpris title").len(),
            MAX_TITLE
        );
    }
}
