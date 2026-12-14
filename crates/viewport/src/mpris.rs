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

// Both builders have a `build_blocking`, under one name in two modules: the
// connection one for the worker's own connection, the proxy one for the
// per-player proxies. Imported anonymously so both are in scope.
use crate::dbus::sync::connection::BuildBlocking as _;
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

/// How long the worker waits for the session bus to accept a connection.
///
/// The worker's own first step, and the one place it had no bound: a daemon
/// that accepts the socket and never answers `Hello` parked the thread before
/// it reached its first command, with nothing in the log to say so. The same
/// figure and the same reasoning as the Bluetooth worker's `BUS_TIMEOUT`.
const BUS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

/// How long any single call on the connection may run.
///
/// This is what collects the threads [`crate::dbus_util::with_deadline`]
/// walks away from: the worker gives up at `PLAYER_TIMEOUT`, but the thread it
/// handed the proxy to keeps trying until zbus itself gives up. Generous next
/// to `PLAYER_TIMEOUT` on purpose — the deadline that matters is the worker's,
/// and this one must never be what an honest player trips over.
const CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// How long one refresh may spend finding out who is playing, all of it.
///
/// One budget for the whole probe rather than one per player: the probes run
/// concurrently (see [`Worker::probe`]), so a session whose first thirty names
/// are all wedged costs what one wedged name costs instead of
/// `MAX_PLAYERS_PROBED` times [`PLAYER_TIMEOUT`] — which, probed one after the
/// other, was two minutes of a bar that could be made to hang again by any
/// peer that flipped a well-known name in a loop.
const PROBE_TIMEOUT: std::time::Duration = PLAYER_TIMEOUT;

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
/// one. The figure is the encoded form of [`crate::icon::MAX_ART`] — eight
/// megabytes base64'd is 10.7 — with room for the header, so every cover this
/// compositor produced itself fits and nothing larger than one arrives. It was
/// 16 MiB, which admitted a fifth again as much as any cover this desktop can
/// hold, all of it parsed on the shell's main thread.
const MAX_ART_DATA: usize = 12 << 20;

/// The image types a player's `data:` cover may name.
///
/// A data URL arrives as whatever MIME type the player typed, and the shell
/// puts it straight into an `img` element: `data:text/html` or an
/// `image/svg+xml` document is markup the page would be loading on the
/// session bus's say-so, and an SVG can carry script and external references.
/// [`crate::icon::art_data_url`] will not produce one either, so the list is
/// the same one a local cover could arrive with — no SVG, no HTML, nothing
/// that is not a raster picture.
const ART_DATA_TYPES: [&str; 7] = ["png", "jpeg", "jpg", "webp", "gif", "bmp", "avif"];

/// Whether a URL is a `data:` URL of a picture the shell may draw.
///
/// Both halves of the media type are compared case-insensitively — MIME types
/// are, and a player that spells it `IMAGE/PNG` is naming the same picture —
/// and the type has to be followed by a `;` (parameters) or the `,` that
/// starts the payload, so `data:image/pngx` is not `png`. The media type has
/// to be exactly two parts: `image/svg+xml` is a three-part subtype and is not
/// in the list, and neither is anything that is not under `image/`.
fn is_art_data_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("data:") else {
        return false;
    };
    let Some(end) = rest.find([',', ';']) else {
        return false;
    };
    let Some((top, kind)) = rest[..end].split_once('/') else {
        return false;
    };
    top.eq_ignore_ascii_case("image")
        && ART_DATA_TYPES
            .iter()
            .any(|allowed| kind.eq_ignore_ascii_case(allowed))
}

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
/// Order matters downstream: [`preference_order`] keeps it to break ties
/// between players of equal status.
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

/// The controls a player says the bar may offer.
///
/// Four flags that travel together — out of one `read`, into one mapping, onto
/// one widget — so they are one value rather than four parameters that a
/// caller could put in the wrong order. Named as MPRIS names them, because
/// that is what the bus answers with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Controls {
    can_go_next: bool,
    can_go_previous: bool,
    can_pause: bool,
    can_play: bool,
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
    pub fn control(&mut self, action: String) {
        self.send(Command::Control(action));
    }

    /// Hand a command to the worker, starting it if this is the first one.
    ///
    /// A worker that has gone is replaced rather than kept. The worker ends
    /// for two reasons — a signal feed reporting that the bus connection is
    /// gone, and a connection that could not be made in the first place — and
    /// in both the sender held here points into a channel nobody reads: every
    /// later toggle and every later button press succeeded into it and did
    /// nothing, so the widget kept whatever it last showed and its controls
    /// were dead for the rest of the session. Failing the send is the one
    /// notice the compositor gets of that, so it is acted on: a fresh worker
    /// is started, told the widget's own state, and given the command that
    /// found the corpse gone. The same shape as the Bluetooth worker's
    /// `send`, for the same reason.
    fn send(&mut self, command: Command) {
        if self.worker.is_none() {
            let Some(events) = self.events.clone() else {
                return;
            };
            self.worker = Some(start(events));
        }
        let Some(worker) = self.worker.take() else {
            return;
        };
        let command = match worker.send(command) {
            Ok(()) => {
                self.worker = Some(worker);
                return;
            }
            // Handed back by the failed send, which is the only way to still
            // own it: the thread it was addressed to is gone.
            Err(mpsc::SendError(command)) => command,
        };
        // Nothing to tell a worker that is gone when the message is that the
        // widget is off: a fresh thread starts disabled and has no media
        // state to drop. Restarting to say so would put a bus connection back
        // to sleep again.
        if matches!(command, Command::Enable(false)) {
            tracing::debug!("media controls: the worker had ended; nothing to disable");
            return;
        }
        tracing::warn!("media controls: the worker had ended; starting another");
        let Some(events) = self.events.clone() else {
            return;
        };
        let worker = start(events);
        // The replacement is told the widget is wanted before the command that
        // found the corpse gone: a fresh worker is disabled, and the arm that
        // drops every control while it is would drop exactly the button
        // somebody just pressed. A command that is itself `Enable` already
        // says which way, so it needs no second one — and a `StreamEnded` is
        // the worker's own report, which a replacement must not be handed.
        if self.enabled && !matches!(command, Command::Enable(_)) {
            let _ = worker.send(Command::Enable(true));
        }
        let _ = worker.send(command);
        self.worker = Some(worker);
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
    /// A signal feed ended: the connection it was reading is gone, which is
    /// this worker's connection too. Sent by the pump threads when their
    /// stream ends or errors — see [`note_feed_ended`] — and the one command
    /// that ends the worker's run.
    StreamEnded,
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

/// A signal feed's stream ended, so the bus connection it was reading is gone.
///
/// Passed to [`crate::dbus_util::pump`] as the feed's-end report. Both feeds
/// read the worker's own connection, so either one ending is that connection
/// ending: the worker acts on it by ending — see [`Command::StreamEnded`] —
/// and the compositor's next command starts another on a fresh connection.
/// Two feeds ending at once queue two of these, which is harmless: the first
/// ends the worker and the second has nowhere to go.
fn note_feed_ended(commands: &mpsc::Sender<Command>) {
    let _ = commands.send(Command::StreamEnded);
}

/// Whether a command is a signal feed reporting that the bus is gone.
///
/// The one command a worker has to hear while the widget is off: a bar with
/// no media widget still must not keep a worker over a dead connection, or the
/// widget that is switched on later answers from a bus that is not there and
/// never asks for another. Pure so that rule is pinned without a bus, a
/// thread, or a widget.
fn stream_ended(command: &Command) -> bool {
    matches!(command, Command::StreamEnded)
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

/// The most candidates one refresh reads in full before giving up.
///
/// A probe is one property; a read is six of them plus, now, a file. The
/// candidates are tried in preference order until one has something to show,
/// so this bounds the second half of a refresh the way [`MAX_PLAYERS_PROBED`]
/// bounds the first: a session of players that answer a status and then have
/// no metadata would otherwise be a full timeout each, one after the other.
/// Three is more attempts than an honest tie ever needs.
const MAX_PLAYERS_READ: usize = 3;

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
    // A feed that ended while a stale `Refresh` or owner change was still
    // queued would leave the coalescing bit set for a replacement worker,
    // silencing its first signals. Cleared when a worker starts, so the new
    // worker's bits are its own — the same hygiene the Bluetooth worker's
    // `start` does for its one bit.
    MPRIS_REFRESH_PENDING.store(false, Ordering::Release);
    MPRIS_OWNERS_PENDING.store(false, Ordering::Release);

    // Connecting happens here and not on the thread that called `start` —
    // which is the compositor's event loop, on the way out of a configuration
    // reload or the first keystroke in a picker. A round trip to a wedged bus
    // daemon must not stall a frame, and a session with no bus at all is
    // reported through the events channel, the way an empty answer is.
    let (worker_events, worker_commands) = (events.clone(), commands.clone());
    let spawned = std::thread::Builder::new()
        .name("mpris".to_owned())
        .spawn(move || {
            // Under a deadline like everything else here: a daemon that
            // accepts the socket and never answers `Hello` would otherwise
            // leave this thread stuck before its first command, with nothing
            // in the log to say so. `method_timeout` is the other half — it
            // bounds every call made afterwards, so a thread abandoned by the
            // deadline below ends by itself instead of leaking one per read.
            let connection = match crate::dbus_util::with_deadline(BUS_TIMEOUT, "mpris-connect", || {
                crate::dbus::sync::connection::Builder::session()
                    .method_timeout(CALL_TIMEOUT)
                    .build_blocking()
            }) {
                Deadline::Answered(Ok(connection)) => connection,
                Deadline::Answered(Err(e)) => {
                    tracing::warn!("media controls are unavailable: {e:#}");
                    let _ = worker_events.send(Message::Player(None));
                    return;
                }
                Deadline::Expired => {
                    tracing::warn!(
                        "media controls are unavailable: the session bus did not answer within {BUS_TIMEOUT:?}"
                    );
                    let _ = worker_events.send(Message::Player(None));
                    return;
                }
                Deadline::Unspawned(error) => {
                    tracing::warn!(
                        "media controls are unavailable: no deadline thread to make the connection: {error}"
                    );
                    let _ = worker_events.send(Message::Player(None));
                    return;
                }
            };

            // Everything a player says about itself comes through one signal,
            // and this takes it for every player at once rather than
            // subscribing per player: a rule per player would mean adding and
            // removing them as players come and go, for a message that is
            // cheap to over-receive.
            //
            // Both feeds report their end, and the report is the worker's:
            // they read its connection, so a feed that ends means the bus
            // connection is gone and there is nothing left to answer with —
            // see [`Command::StreamEnded`]. A feed that could not be set up in
            // the first place is the same fact from the other end: logged, and
            // the worker goes on without it.
            if let Err(e) = crate::dbus_util::pump(
                connection.clone(),
                worker_commands.clone(),
                "mpris-signals",
                format!("type='signal',interface='org.freedesktop.DBus.Properties',path='{PATH}'"),
                |_, commands| note_refresh(commands),
                note_feed_ended,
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
                note_feed_ended,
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
            // A signal feed ended: both feeds read this worker's connection, so
            // the connection is gone and there is nothing left to answer with.
            // Checked ahead of the disabled arm below, which would drop it like
            // a refresh — and a feed can end while the widget is off, which is
            // exactly when the worker has to go: a widget switched on later
            // would otherwise answer from a bus that is not there and never ask
            // for another worker.
            //
            // Nothing on the bar goes out first, so the last track does not
            // stay up over a player that is unreachable, and ending the run
            // drops the receiver — which is what makes the compositor's next
            // command start a replacement on a fresh connection (see
            // [`Mpris::send`]).
            if stream_ended(&command) {
                tracing::warn!(
                    "media controls: the bus connection is gone; the next request restarts the worker"
                );
                self.last = None;
                let _ = self.events.send(Message::Player(None));
                return;
            }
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
                // Heard above, before the disabled arm.
                Command::StreamEnded => {}
            }
        }
    }

    /// Which player the bar shows, and what it says.
    fn refresh(&mut self) {
        let player = self.preferred();
        if player == self.last {
            return;
        }
        self.last = player.clone();
        let _ = self.events.send(Message::Player(player));
    }

    /// The player worth showing, and what it says; `None` when none of them
    /// has anything to say.
    ///
    /// The candidates are tried in preference order and the first that comes
    /// back with a widget is the one shown. A single attempt was the shape
    /// here, and it left the bar empty whenever the best-ranked player
    /// answered a status probe and then had nothing to show: a player whose
    /// metadata read ran out of time, or one that reports `Playing` for a
    /// window that never sent a title. The player behind it was playing and
    /// visible; the bar showed nothing.
    ///
    /// Bounded by [`MAX_PLAYERS_READ`]: every attempt can cost the player
    /// timeout, and walking the whole candidate list would put thirty of them
    /// back to back.
    fn preferred(&mut self) -> Option<MprisPlayer> {
        for name in self.candidates().into_iter().take(MAX_PLAYERS_READ) {
            if let Some(player) = self.read(&name) {
                return Some(player);
            }
            tracing::debug!("media player {name} had nothing to show; trying the next");
        }
        None
    }

    /// Every player the bar could show, best first.
    ///
    /// One that is playing wins over one that is paused, and a paused one over
    /// one that is stopped — the rule `playerctl` uses and the one a person
    /// would apply looking at the screen. Ties go to the first name the bus
    /// lists, which is stable for as long as those players are running. A
    /// player marked unresponsive is not a candidate at all: asking it would be
    /// four seconds of waiting for a known answer.
    fn candidates(&mut self) -> Vec<String> {
        let Some(listed) = self.listed() else {
            return Vec::new();
        };
        let names = player_names(
            listed
                .into_iter()
                .map(|name| name.as_str().to_owned())
                .collect(),
        );

        // The list is the authority: a name no longer on the bus cannot answer
        // again, so keeping its `unresponsive` row would be memory for nothing.
        // And probing is bounded, because a hundred fake names would otherwise
        // be a hundred round trips back to back.
        prune_unresponsive(&mut self.unresponsive, &names);
        let probed = probe_candidates(names, &self.unresponsive);
        preference_order(self.probe(probed))
    }

    /// The bus's own list of names, or `None` where the bus did not answer.
    fn listed(&self) -> Option<Vec<zbus::names::OwnedBusName>> {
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
        match listed {
            Deadline::Answered(Ok(listed)) => Some(listed),
            // A refusal and an expiry both leave no player to show; the next
            // signal asks again.
            Deadline::Answered(Err(_)) | Deadline::Expired => None,
            Deadline::Unspawned(error) => {
                tracing::warn!("mpris: the bus could not be asked: no deadline thread: {error}");
                None
            }
        }
    }

    /// Ask every candidate for its playback status, all at once.
    ///
    /// Concurrently, under one [`PROBE_TIMEOUT`] for the lot: probed one after
    /// the other, a single wedged player cost the whole timeout and a bus name
    /// that could be flipped in a loop made the worker unresponsive for as
    /// long as the peer kept flipping it. A candidate that does not answer in
    /// the shared budget is noted as unresponsive, which is what it means.
    fn probe(&mut self, names: Vec<String>) -> Vec<(u8, String)> {
        let (answers, replies) = mpsc::channel();
        for (index, name) in names.iter().enumerate() {
            let connection = self.connection.clone();
            let answers = answers.clone();
            // One copy into the probe thread and one kept for the log line:
            // the thread owns what it is handing over, and a probe that could
            // not be started is worth naming.
            let probed_name = name.clone();
            let name = name.clone();
            let spawned = std::thread::Builder::new()
                .name("mpris-probe".to_owned())
                .spawn(move || {
                    let _ = answers.send((index, status_of(&connection, &name)));
                });
            if spawned.is_err() {
                tracing::debug!("media controls: could not ask {probed_name} what it is playing");
            }
        }
        // The worker's own sender would otherwise keep the channel open, and
        // the gather would wait out its whole budget for replies that cannot
        // come.
        drop(answers);
        let (ranked, wedged) = gather_probes(names, replies, PROBE_TIMEOUT);
        for name in wedged {
            self.stopped_answering(&name);
        }
        ranked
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
    /// The fallback rules — a missing field is an empty string rather than no
    /// player, wrong-typed values count as missing, and a player with nothing
    /// to say is no player at all — are testable without a bus.
    ///
    /// Cover art arrives resolved rather than as the URL the player published:
    /// reading a file on a player's say-so is I/O, and I/O belongs on the
    /// thread under a deadline (see [`Worker::cover_art`]), not in this mapping
    /// — which is what made a cover on a hung mount a stalled bar despite
    /// every bus read being bounded.
    fn from_metadata(
        name: &str,
        metadata: HashMap<String, zbus::OwnedVariant>,
        art: String,
        status: String,
        controls: Controls,
    ) -> Option<MprisPlayer> {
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
        let title = crate::text::truncate(
            &metadata_text(&metadata, "xesam:title"),
            MAX_TITLE,
            "mpris title",
        );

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
            album: crate::text::truncate(
                &metadata_text(&metadata, "xesam:album"),
                MAX_ALBUM,
                "mpris album",
            ),
            status: status.to_lowercase(),
            art: bound_art(art),
            can_go_next: controls.can_go_next,
            can_go_previous: controls.can_go_previous,
            // Two properties, and a player answers both — `CanPause` is false
            // for a live stream that can only be stopped, and a button that
            // does nothing is worse than no button.
            can_pause: controls.can_pause,
            can_play: controls.can_play,
        })
    }

    /// Everything the bar draws, from one player.
    ///
    /// Every property read runs under one deadline, on a thread of its own:
    /// this is where a buffering player used to park the whole bar. The cover
    /// art is resolved under a deadline of its own, for the same reason and one
    /// degree further out — see [`Worker::cover_art`] — and what comes back is
    /// then turned into the widget's shape with no I/O left in it.
    fn read(&mut self, name: &str) -> Option<MprisPlayer> {
        let proxy = self.proxy(name)?;
        let fetched = crate::dbus_util::with_deadline(PLAYER_TIMEOUT, "mpris-read", move || {
            let metadata: HashMap<String, zbus::OwnedVariant> =
                proxy.property("Metadata").unwrap_or_default();
            let status = proxy
                .property::<String>("PlaybackStatus")
                .unwrap_or_default();
            let controls = Controls {
                can_go_next: proxy.property("CanGoNext").unwrap_or(false),
                can_go_previous: proxy.property("CanGoPrevious").unwrap_or(false),
                can_pause: proxy.property("CanPause").unwrap_or(false),
                can_play: proxy.property("CanPlay").unwrap_or(false),
            };
            (metadata, status, controls)
        });
        let (metadata, status, controls) = match fetched {
            Deadline::Answered(fields) => fields,
            Deadline::Expired => {
                self.stopped_answering(name);
                return None;
            }
            // Not asked is not the player's failure — see [`Worker::probe`].
            Deadline::Unspawned(error) => {
                tracing::warn!("mpris: {name} could not be asked: no deadline thread: {error}");
                return None;
            }
        };
        let art = Self::cover_art(&metadata);
        Self::from_metadata(name, metadata, art, status, controls)
    }

    /// The cover art a player published, as something the shell can draw.
    ///
    /// On a thread under a deadline of its own, because this is the one step of
    /// a read that is not a bus call: `mpris:artUrl` names a file, and reading
    /// it — plus canonicalising it, see [`art_url`] — happens on whatever
    /// filesystem that file lives on. The player chooses the path and this
    /// compositor does not know the mount, so a cover on a spun-down disk or a
    /// hung network share could hold the worker for as long as the kernel felt
    /// like it. It was read after the bus deadline returned, which bounded
    /// every call but this one.
    ///
    /// A cover that misses the deadline is dropped, not the player: a widget
    /// with no picture is a state the shell draws, and one slow album cover
    /// must not cost the track that is playing. The abandoned thread is
    /// collected the same way the bus ones are — by the read itself ending.
    fn cover_art(metadata: &HashMap<String, zbus::OwnedVariant>) -> String {
        let url = metadata_text(metadata, "mpris:artUrl");
        if url.is_empty() {
            return String::new();
        }
        match crate::dbus_util::with_deadline(PLAYER_TIMEOUT, "mpris-art", move || art_url(&url)) {
            Deadline::Answered(art) => art,
            Deadline::Expired => {
                tracing::warn!(
                    "media controls: cover art did not resolve within {PLAYER_TIMEOUT:?}; dropped"
                );
                String::new()
            }
            Deadline::Unspawned(error) => {
                tracing::warn!(
                    "media controls: cover art could not be resolved: no deadline thread: {error}; dropped"
                );
                String::new()
            }
        }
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
        proxy_for(&self.connection, name)
    }
}

/// A proxy to one player's interface.
///
/// A free function as well as a method, because a status probe runs on a
/// thread of its own with nothing but a connection (see [`Worker::probe`]) —
/// and a probe that built its proxy some other way would be a second copy of
/// the path, interface and caching rules.
fn proxy_for(
    connection: &crate::dbus::sync::Connection,
    name: &str,
) -> Option<crate::dbus::sync::Proxy<'static>> {
    crate::dbus::sync::proxy::Builder::new(connection)
        .destination(name.to_owned())
        .path(PATH)
        .interface(PLAYER)
        // The properties change constantly and the signal is what this
        // listens to; a cache would be a second subscription per player.
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build_blocking()
        .ok()
}

/// What one player answered when asked what it is playing.
#[derive(Debug)]
enum Answer {
    /// The playback status it reported.
    Status(String),
    /// It answered, with an error: a property it does not carry, or a
    /// refusal. Ranked with everything else nobody recognises, but not held
    /// against it — it is alive, and it may be the only thing playing.
    Refused,
}

/// One player's playback status, asked over `connection`.
///
/// Free-standing for the reason [`proxy_for`] is: the caller is a probe thread
/// that has a connection and a name, and nothing else of the worker.
fn status_of(connection: &crate::dbus::sync::Connection, name: &str) -> Answer {
    let Some(proxy) = proxy_for(connection, name) else {
        return Answer::Refused;
    };
    match proxy.property::<String>("PlaybackStatus") {
        Ok(status) => Answer::Status(status),
        Err(_) => Answer::Refused,
    }
}

/// The candidates ranked, and the ones that never answered, from a probe.
///
/// The gathering half of [`Worker::probe`], split out so the deadline and the
/// wedged/answered distinction are tested without a bus: `answers` is whatever
/// the probe threads send, and a name with no answer by `timeout` is a player
/// that has stopped answering. The budget is one for the whole call — see
/// [`PROBE_TIMEOUT`] — because the probes run at the same time.
fn gather_probes(
    names: Vec<String>,
    answers: mpsc::Receiver<(usize, Answer)>,
    timeout: std::time::Duration,
) -> (Vec<(u8, String)>, Vec<String>) {
    let mut answered: Vec<Option<Answer>> = names.iter().map(|_| None).collect();
    let deadline = std::time::Instant::now() + timeout;
    while answered.iter().any(Option::is_none) {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match answers.recv_timeout(left) {
            Ok((index, answer)) => {
                if let Some(slot) = answered.get_mut(index) {
                    *slot = Some(answer);
                }
            }
            // Either the budget is spent or every probe thread has ended
            // without answering for itself, and both mean the same thing to
            // the names still waiting.
            Err(_) => break,
        }
    }
    let mut ranked = Vec::with_capacity(names.len());
    let mut wedged = Vec::new();
    for (name, answer) in names.into_iter().zip(answered) {
        match answer {
            Some(Answer::Status(status)) => ranked.push((status_rank(&status), name)),
            // Ranked last, as the empty status a failed read used to give.
            Some(Answer::Refused) => ranked.push((status_rank(""), name)),
            None => wedged.push(name),
        }
    }
    (ranked, wedged)
}

/// The candidates in the order they should be tried.
///
/// Best status first, and the bus's list order within a rank: a stable sort,
/// so two players that are both playing keep the order the bus listed them in
/// rather than being reordered by their names.
fn preference_order(mut ranked: Vec<(u8, String)>) -> Vec<String> {
    ranked.sort_by_key(|(rank, _)| *rank);
    ranked.into_iter().map(|(_, name)| name).collect()
}

/// A metadata value as text, or the empty string where the player sent none —
/// or sent a value of another type, which counts as none.
fn metadata_text(metadata: &HashMap<String, zbus::OwnedVariant>, key: &str) -> String {
    metadata
        .get(key)
        .and_then(|value| <&str>::try_from(value).ok())
        .unwrap_or_default()
        .to_owned()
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
/// requests on a desktop's behalf. The third is passed through only when it is
/// a picture — see [`is_art_data_url`].
///
/// A `file://` path is an instruction to open a file, published by whoever
/// could speak on the session bus, and what comes back is base64ed straight
/// into a page that may have been loaded over plain http. So the instruction
/// is taken only within narrow limits: not out of the pseudo-filesystems,
/// and only for names that claim to be pictures — which is also what keeps
/// the legitimate case working, since cover caches live under `~/.cache` and
/// `~/.local/share` and hold files called `folder.jpg`. [`icon::art_data_url`]
/// applies the rest of the discipline: regular files only, and a size cap.
///
/// The path checked is the path opened, because it is canonicalised first: a
/// player writes a name, and the name is not what `open` follows. Two ways of
/// leaving the limits above were reachable through that gap — `..` walked the
/// check off the root (`/tmp/../proc/self/environ` is `/proc`, and the name
/// that was checked began with `tmp`), and a symlink pointed the check at one
/// file and the read at another. [`std::fs::canonicalize`] resolves both, and
/// what comes back is the path handed on, so the pseudo-filesystem check and
/// the `open` after it are about the same inode. A path that cannot be
/// canonicalised has no cover on it, so nothing is read at all — the
/// `/nonexistent/cover.png` case, which used to fail in the reader.
fn art_url(url: &str) -> String {
    if url.is_empty() || url.starts_with("https://") {
        return url.to_owned();
    }
    if url.starts_with("data:") {
        // A data URL is passed through whole or not at all — truncating it
        // would be invalid base64 — but only when it is a picture: the shell
        // puts it into an `img` element, and the type is whatever a player on
        // the session bus typed.
        if is_art_data_url(url) {
            return url.to_owned();
        }
        tracing::debug!("cover art data URL is not a picture; dropped");
        return String::new();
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
    // `file://` names an absolute path; anything else would be resolved
    // against whatever directory the compositor happens to run in.
    if !path.is_absolute() {
        tracing::debug!(
            "cover art from the relative path {} refused",
            path.display()
        );
        return String::new();
    }
    let Ok(path) = std::fs::canonicalize(path) else {
        tracing::debug!("cover art from {} refused: no such file", path.display());
        return String::new();
    };
    if in_pseudo_filesystem(&path) {
        tracing::debug!("cover art from {} refused", path.display());
        return String::new();
    }
    crate::icon::art_data_url(&path).unwrap_or_default()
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
///
/// The name is folded lexically first, because `.` and `..` are components a
/// path may be written with and `/tmp/../proc/self/environ` lives in `/proc`,
/// not under `/tmp`. Folding alone would not be enough — `..` after a symlink
/// means the link's target's parent, which is not what a fold of the name
/// says — so [`art_url`] asks this about the canonicalised path it is about to
/// open; this is the check, and that is the path it has to be asked about.
///
/// Only an absolute path names one of these directories: `sounds/dev/…`
/// relative to the working directory is a directory someone made, not
/// `/dev`, and refusing it by name would be a false positive. An absolute
/// path folds with its root dropped, so the check below is the same one
/// either way once the leading root is required.
pub(crate) fn in_pseudo_filesystem(path: &std::path::Path) -> bool {
    use std::path::Component;
    if path.components().next() != Some(Component::RootDir) {
        return false;
    }
    matches!(
        folded_components(path).first().map(String::as_str),
        Some("proc" | "sys" | "dev")
    )
}

/// The names in a path, with `.` and `..` resolved as far as a name can be
/// resolved without touching the filesystem.
///
/// `/tmp/../proc/x` folds to `/proc/x`, and `/proc/../home/x` to `/home/x`.
/// A `..` at the root, where there is nothing to go up to, is dropped: the
/// root's parent is the root.
fn folded_components(path: &std::path::Path) -> Vec<String> {
    use std::path::Component;
    let mut folded: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => folded.push(name.to_string_lossy().into_owned()),
            Component::ParentDir => {
                folded.pop();
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    folded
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
    /// them in. Sorting on the tuple would compare their names as a tiebreaker
    /// and silently switch the widget to the alphabetically first player.
    #[test]
    fn equal_status_keeps_the_first_player_in_bus_order() {
        let ranked = vec![
            (0, "z-player".to_owned()),
            (0, "a-player".to_owned()),
            (1, "paused-player".to_owned()),
        ];
        assert_eq!(
            preference_order(ranked),
            ["z-player", "a-player", "paused-player"]
        );
        assert!(preference_order(Vec::new()).is_empty());
        let reversed = vec![(1, "paused".to_owned()), (0, "playing".to_owned())];
        assert_eq!(preference_order(reversed), ["playing", "paused"]);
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

    /// The four capability flags, in the order the bar draws them.
    fn controls(
        can_go_next: bool,
        can_go_previous: bool,
        can_pause: bool,
        can_play: bool,
    ) -> Controls {
        Controls {
            can_go_next,
            can_go_previous,
            can_pause,
            can_play,
        }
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
            String::new(),
            "Playing".to_owned(),
            controls(true, false, true, true),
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
            // The resolved art, as `read` hands it over: a remote URL is
            // passed through, so this is what the page would be given.
            "https://cdn/cover.jpg".to_owned(),
            "Paused".to_owned(),
            controls(false, true, false, false),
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
            String::new(),
            "Stopped".to_owned(),
            controls(false, false, false, false),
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
            String::new(),
            controls(false, false, false, false),
        )
        .is_none());

        let by_status = Worker::from_metadata(
            "org.mpris.MediaPlayer2.browser",
            empty(),
            String::new(),
            "Playing".to_owned(),
            controls(false, false, false, false),
        )
        .expect("a status alone");
        assert_eq!(by_status.title, "");
        assert_eq!(by_status.status, "playing");

        let by_title = Worker::from_metadata(
            "org.mpris.MediaPlayer2.browser",
            meta(vec![("xesam:title", text_variant("Tab audio"))]),
            String::new(),
            String::new(),
            controls(false, false, false, false),
        )
        .expect("a title alone");
        assert_eq!(by_title.status, "");

        let by_artist = Worker::from_metadata(
            "org.mpris.MediaPlayer2.browser",
            meta(vec![("xesam:artist", artists_variant(vec!["Someone"]))]),
            String::new(),
            String::new(),
            controls(false, false, false, false),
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
            String::new(),
            controls(false, false, false, false),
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

    /// A cover art URL from an `http://` player is not passed to the page:
    /// the resolution step drops every scheme but `https:`, `data:` and
    /// `file:`, so what reaches the widget is nothing. The metadata is
    /// resolved the way `read` resolves it, not by hand, so this pins the
    /// real path rather than a paraphrase of it.
    #[test]
    fn an_http_art_url_is_dropped_not_passed_through() {
        let metadata = meta(vec![
            ("xesam:title", text_variant("Stream")),
            ("mpris:artUrl", text_variant("http://cdn/x.jpg")),
        ]);
        let art = Worker::cover_art(&metadata);
        assert_eq!(art, "", "an http cover was handed to the page");
        let player = Worker::from_metadata(
            "org.mpris.MediaPlayer2.streamer",
            metadata,
            art,
            "Playing".to_owned(),
            controls(false, false, false, false),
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

    /// A `data:` cover reaches the page only when it is a raster picture. The
    /// type is whatever a player on the session bus typed, and the shell puts
    /// the string straight into an `img` element: `image/svg+xml` can carry
    /// script and external references, and `text/html` is not an image at all,
    /// so neither is let through. Casing is the MIME type's own and does not
    /// change the answer.
    #[test]
    fn a_data_url_cover_is_passed_only_when_it_is_a_picture() {
        for picture in [
            "data:image/png;base64,AA==",
            "data:image/jpeg;base64,AA==",
            "data:IMAGE/PNG;base64,AA==",
            "data:image/webp,AA==",
        ] {
            assert_eq!(art_url(picture), picture, "{picture} is a raster cover");
        }
        for other in [
            "data:text/html,<script>alert(1)</script>",
            "data:image/svg+xml;base64,PHN2Zy8+",
            "data:image/pngx;base64,AA==",
            "data:image/",
            "data:",
        ] {
            assert_eq!(art_url(other), "", "{other} must not reach the page");
        }
    }

    /// A `data:` cover over the cap is dropped whole rather than truncated:
    /// half a base64 document is a broken image, and the cap is what stops a
    /// player making the shell parse a picture larger than any this desktop
    /// can hold.
    #[test]
    fn an_oversized_data_url_cover_is_dropped_whole() {
        let header = "data:image/png;base64,";
        let fits = format!("{header}{}", "A".repeat(MAX_ART_DATA - header.len()));
        assert_eq!(bound_art(fits).len(), MAX_ART_DATA);
        let over = format!("{header}{}", "A".repeat(MAX_ART_DATA));
        assert_eq!(bound_art(over), "");
    }

    /// `..` and a symlink are both ways of naming a file in a pseudo-
    /// filesystem while the published URL does not say so. The check runs on
    /// the canonicalised path — the one actually opened — so both are refused
    /// by the name of where the file really is.
    #[test]
    fn a_cover_cannot_walk_or_link_into_a_pseudo_filesystem() {
        // The name says `tmp`; the path is `/proc` and `/dev`.
        assert_eq!(art_url("file:///tmp/../proc/self/environ"), "");
        assert_eq!(art_url("file:///tmp/../dev/zero"), "");

        let dir = scratch("symlink");
        let link = dir.join("cover.png");
        std::os::unix::fs::symlink("/dev/zero", &link).expect("a symlink to a pseudo-file");
        let art = art_url(&format!("file://{}", link.display()));
        assert_eq!(art, "", "a symlink into /dev was followed and read");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `file://` URL names an absolute path; a relative one would resolve
    /// against whatever directory the compositor happened to start in.
    #[test]
    fn a_relative_file_url_is_refused() {
        assert_eq!(art_url("file://covers/cover.png"), "");
        assert_eq!(art_url("file://./cover.png"), "");
    }

    /// Probes answered out of order are gathered by index, and a candidate
    /// that never answers within the shared budget is reported as wedged
    /// rather than ranked. One budget for the whole probe is the point: a
    /// session of wedged players costs one timeout, not one each.
    #[test]
    fn gather_probes_ranks_answers_and_reports_the_silent() {
        let names = vec![
            "org.mpris.MediaPlayer2.slow".to_owned(),
            "org.mpris.MediaPlayer2.playing".to_owned(),
            "org.mpris.MediaPlayer2.wedged".to_owned(),
        ];
        let (answers, replies) = mpsc::channel();
        // Out of order on purpose: the second name answers first.
        answers
            .send((1, Answer::Status("Playing".to_owned())))
            .expect("a reply");
        answers
            .send((0, Answer::Status("Paused".to_owned())))
            .expect("a reply");
        drop(answers);
        let (ranked, wedged) = gather_probes(names, replies, std::time::Duration::from_millis(50));
        assert_eq!(wedged, ["org.mpris.MediaPlayer2.wedged"]);
        assert_eq!(
            preference_order(ranked),
            [
                "org.mpris.MediaPlayer2.playing",
                "org.mpris.MediaPlayer2.slow"
            ]
        );
    }

    /// A refused property still ranks — the player is alive and may be the
    /// only thing playing — while a name with no answer at all is not ranked,
    /// so a wedged player is never what the bar shows.
    #[test]
    fn a_refused_probe_ranks_last_but_is_not_wedged() {
        let names = vec!["org.mpris.MediaPlayer2.refused".to_owned()];
        let (answers, replies) = mpsc::channel();
        answers.send((0, Answer::Refused)).expect("a reply");
        drop(answers);
        let (ranked, wedged) = gather_probes(names, replies, std::time::Duration::from_millis(50));
        assert!(wedged.is_empty());
        assert_eq!(ranked, [(2, "org.mpris.MediaPlayer2.refused".to_owned())]);
    }

    /// A feed reporting its end is the one command the worker acts on while
    /// the widget is off; every other command is dropped there, so the
    /// predicate has to be exactly this narrow.
    #[test]
    fn only_a_feed_end_ends_the_worker() {
        assert!(stream_ended(&Command::StreamEnded));
        for command in [
            Command::Refresh,
            Command::OwnerChanged,
            Command::Control("next".to_owned()),
            Command::Enable(true),
        ] {
            assert!(!stream_ended(&command), "not a feed end");
        }
    }
}
