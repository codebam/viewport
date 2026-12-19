// SPDX-License-Identifier: GPL-3.0-or-later
//
// The wireless radio: what it can see, and joining one of them.
//
// The bar has always reported link throughput, which says a network is being
// used and nothing about which one or how to get on it. NetworkManager is the
// thing that knows: it is on the system bus, it holds the saved connections
// and the secrets for them, and every other desktop's applet is a client of
// it. So this is a client of it too, rather than a second thing with an
// opinion about networking — a compositor that drove wpa_supplicant directly
// would be fighting whatever the distribution already started.
//
// A thread of its own with a channel back, like MPRIS and UPower. The reason
// is the same and slightly worse here: reading the access point list is a
// `GetAll` per access point on a bus, and a coffee shop has forty of
// them. A compositor that did that on its own loop would drop a second of
// frames every time somebody walked past a router.
//
// Idle until something asks. The worker is started by the first request and the
// reads NetworkManager's own signals ask for stop the moment the picker says it
// has gone away; only a verb somebody sent by name — a connect, a disconnect, a
// radio toggle, from a picker's button or from `viewport msg` with no picker
// open at all — is still acted on. That matters more than it does for the
// battery — a scan is the radio transmitting, and a scan nobody is looking at
// is a battery cost with nothing on screen to show for it.

use crate::dbus::sync::connection::BuildBlocking as _;
use crate::dbus::sync::proxy::BuildBlocking as _;
use crate::dbus::sync::ProxyExt as _;
use crate::dbus_util::Deadline;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use viewport_ipc::event::{AccessPoint, NetworkSnapshot};

/// The bus name, and the manager object under it. Named once: every proxy
/// below is built against the same daemon and a typo in one of them is a
/// feature that quietly does nothing.
const NM: &str = "org.freedesktop.NetworkManager";
const MANAGER_PATH: &str = "/org/freedesktop/NetworkManager";
const SETTINGS_PATH: &str = "/org/freedesktop/NetworkManager/Settings";

/// How long the bus gets to answer before this worker gives up on it.
///
/// None of the calls here takes a deadline of its own: the connection, the
/// scan request, and a read that is a `GetAll` per access point on a bus —
/// forty of them at a coffee shop. A wedged NetworkManager therefore parked
/// the worker for the session, with nothing in the log and no way back,
/// which is the failure `power.rs` already prevented for UPower.
/// Four seconds is the same order as that worker's and long enough for an
/// honest bus.
const BUS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

/// How long any single call on the connection may run.
///
/// What collects a thread [`crate::dbus_util::with_deadline`] walked away
/// from: this worker gives up at [`BUS_TIMEOUT`], but the thread handed the
/// proxy keeps trying until zbus gives up. Without this bound the loser of
/// that race is abandoned forever, and a daemon that wedges accumulates one
/// per read.
const CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// `NMDeviceType`, of which two matter here: a radio to join networks with,
/// and a cable that explains why the machine is online without one.
const DEVICE_ETHERNET: u32 = 1;
const DEVICE_WIFI: u32 = 2;

/// `NM_DEVICE_STATE_ACTIVATED`. The states below it are stages of getting
/// there and the ones above are stages of coming apart; only this one means a
/// device is carrying traffic.
const DEVICE_ACTIVATED: u32 = 100;

/// `NM802_11ApFlags` and `NM802_11ApSecurityFlags`, which together are the
/// only way to tell what an access point wants.
///
/// The privacy bit alone — set, with neither WPA nor RSN saying anything — is
/// WEP, because that is the only thing it could be: WPA and WPA2 both
/// advertise a key management scheme, and an open network sets no bit at all.
const AP_PRIVACY: u32 = 0x1;
const KEY_MGMT_PSK: u32 = 0x100;
const KEY_MGMT_802_1X: u32 = 0x200;
const KEY_MGMT_SAE: u32 = 0x400;
/// Enhanced Open: encryption with no credential at all, so the passphrase box
/// is as wrong a question as it is for enterprise. The transition-mode bit
/// names the same scheme from an access point that also serves open clients.
const KEY_MGMT_OWE: u32 = 0x800;
const KEY_MGMT_OWE_TM: u32 = 0x1000;
/// EAP Suite B 192: the same identity and certificate as plain enterprise
/// with a stronger cipher. Key management says how to authenticate, and it
/// is not with a passphrase. Any other bit — FILS, FT, or one this does not
/// know by name — is still encrypted, so it falls through to the locked
/// default below rather than to an open row.
const KEY_MGMT_SUITE_B_192: u32 = 0x2000;

/// `NMState`, as the whole machine rather than one device. Only the four
/// answers a picker draws differently are named.
const STATE_CONNECTING: u32 = 40;
const STATE_CONNECTED_LOCAL: u32 = 50;
const STATE_CONNECTED_GLOBAL: u32 = 70;

/// What the thread sends the compositor.
#[derive(Debug)]
pub enum Message {
    Snapshot(NetworkSnapshot),
}

/// The half the compositor keeps.
///
/// No `set_enabled` from the config, unlike [`crate::power::Power`]: there is
/// no widget whose presence decides whether this is wanted, and the answer to
/// "does anybody want the network list" is only ever known by the picker that
/// is drawing it. So the worker is started by the first request that arrives
/// and the shell says when to stop reading.
#[derive(Default)]
pub struct Network {
    worker: Option<mpsc::Sender<Command>>,
    events: Option<smithay::reexports::calloop::channel::Sender<Message>>,
}

impl Network {
    /// Where updates go. Called once, when the event loop has a source.
    pub fn attach(&mut self, events: smithay::reexports::calloop::channel::Sender<Message>) {
        self.events = Some(events);
    }

    /// Watch, or stop watching. The picker opening and closing.
    ///
    /// Watching means both halves of what a picker wants: the list is read and
    /// sent now, a scan is asked for so that it is read again in a moment with
    /// whatever the radio found, and NetworkManager's own signals keep it up
    /// to date until the picker says it has gone.
    pub fn watch(&mut self, on: bool) {
        // Not started on the way out. A shell that closes a picker it never
        // opened — a reload while one was up, which sends the close and not the
        // open — should not be what stands the worker up.
        if !on && self.worker.is_none() {
            return;
        }
        self.send(Command::Watch(on));
    }

    /// Join a network, with a passphrase for one that is not already known.
    ///
    /// Validation happens on the worker (see `validate_ssid`): an empty SSID
    /// is reported through the next snapshot's `error` rather than sent to
    /// NetworkManager as a connection named nothing. Quotes, backslashes,
    /// spaces and non-ASCII names are legitimate SSIDs and travel as D-Bus
    /// variants — never through a shell or formatted command line — so no
    /// escaping is applied or needed.
    pub fn connect(&mut self, ssid: String, passphrase: Option<String>) {
        self.send(Command::Connect { ssid, passphrase });
    }

    /// Leave the network in use.
    pub fn disconnect(&mut self) {
        self.send(Command::Disconnect);
    }

    /// Switch the radio on or off; `None` toggles.
    pub fn radio(&mut self, enabled: Option<bool>) {
        self.send(Command::Radio(enabled));
    }

    /// Hand a command to the worker, starting it if none is running or if the
    /// previous worker ended because its bus stream closed.
    fn send(&mut self, command: Command) {
        if self.worker.is_none() {
            if !worth_a_replacement(&command) {
                return;
            }
            let Some(events) = self.events.clone() else {
                return;
            };
            NETWORK_REFRESH_PENDING.store(false, Ordering::Release);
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
            Err(mpsc::SendError(command)) => command,
        };
        if !worth_a_replacement(&command) {
            tracing::debug!(
                "network: the worker had ended; ignoring command that needs no replacement"
            );
            return;
        }
        tracing::warn!("network: the worker had ended; starting another");
        let Some(events) = self.events.clone() else {
            return;
        };
        NETWORK_REFRESH_PENDING.store(false, Ordering::Release);
        let worker = start(events);
        let _ = worker.send(command);
        self.worker = Some(worker);
    }
}

enum Command {
    /// Read everything and send it if it changed.
    Refresh,
    Watch(bool),
    Connect {
        ssid: String,
        passphrase: Option<String>,
    },
    Disconnect,
    Radio(Option<bool>),
    /// The signal feed ended: the bus connection is gone, so stop the worker
    /// and let the compositor's next command respawn it on a fresh connection.
    StreamEnded,
}

impl Command {
    /// Whether this is the read the worker asks for on its own behalf.
    ///
    /// The signal pump turns every NetworkManager property change into a
    /// [`Command::Refresh`], and while no picker is up those are dropped
    /// rather than reading a list nobody is looking at. Nothing else in this
    /// enum arrives that way: a connect, a disconnect and a radio toggle are
    /// named requests — from a picker's button or from `viewport msg
    /// network.connect|disconnect|radio`, which has no picker to open — so
    /// they are acted on whether or not anything is watching.
    fn is_signal_read(&self) -> bool {
        matches!(self, Command::Refresh)
    }
}

/// Whether a signal-driven refresh is already queued.
///
/// The match rule covers every `PropertiesChanged` NetworkManager emits — each
/// access point's strength, each device's state, the manager's own — and a
/// scan answers it with one message per access point it found. A read is a
/// `GetAll` per access point on a bus, so one `Refresh` per message is a
/// channel that grows faster than the worker drains it: a scan burst
/// leaves a backlog that a `Watch(false)` from a closing picker sits behind,
/// and the radio goes on being read for a picker that has gone. The bit is the
/// only queue there is. A burst becomes one read, and the one command it queues
/// is swallowed whole by the not-watching arm if the picker closed first.
///
/// `dbus_util::pump` takes a plain `fn`, so this is a static rather than a
/// captured flag; there is one network worker per process.
static NETWORK_REFRESH_PENDING: AtomicBool = AtomicBool::new(false);

/// Note that something changed, coalescing a burst into one queued refresh.
fn note_refresh(commands: &mpsc::Sender<Command>) {
    if !NETWORK_REFRESH_PENDING.swap(true, Ordering::AcqRel) {
        let _ = commands.send(Command::Refresh);
    }
}

/// Tell the worker its signal feed ended so it exits and the compositor's next
/// command respawns it on a fresh connection. Matches `bluetooth.rs`.
fn note_feed_ended(commands: &mpsc::Sender<Command>) {
    let _ = commands.send(Command::StreamEnded);
}

fn stream_ended(command: &Command) -> bool {
    matches!(command, Command::StreamEnded)
}

fn worth_a_replacement(command: &Command) -> bool {
    !matches!(
        command,
        Command::Watch(false) | Command::Refresh | Command::StreamEnded
    )
}

/// Take the coalescing bit for the `Refresh` that [`note_refresh`] queued,
/// answering whether the worker should read.
///
/// Cleared before the read rather than after it: a signal that arrives while
/// `read` is on the bus is about something that read may not have seen, and
/// arming the bit again is what gets it a second read. Cleared whether or not
/// anything is watching, because the command is taken whether or not anything
/// is watching — a bit left set by a refresh nobody wanted would silence every
/// signal until the picker was reopened.
fn take_refresh(watching: bool) -> bool {
    NETWORK_REFRESH_PENDING.store(false, Ordering::Release);
    watching
}

fn start(events: smithay::reexports::calloop::channel::Sender<Message>) -> mpsc::Sender<Command> {
    let (commands, inbox) = mpsc::channel();

    // Connecting happens here and not on the thread that called `start` —
    // which is the compositor's event loop, on the way out of the first
    // keystroke in a picker. A round trip to a wedged bus daemon must not
    // stall a frame, and a session with no bus at all is reported through the
    // events channel, the way an empty answer is.
    let (worker_events, worker_commands) = (events.clone(), commands.clone());
    let spawned = std::thread::Builder::new()
        .name("network".to_owned())
        .spawn(move || {
            // Under a deadline like everything else here. A daemon that
            // accepts the socket and never answers `Hello` would otherwise
            // leave this thread stuck before it reached its first command,
            // with nothing in the log to say so. `method_timeout` is the other
            // half: it is what bounds the calls made after this one, so a
            // thread abandoned by the deadline above ends by itself.
            let connection =
                match crate::dbus_util::with_deadline(BUS_TIMEOUT, "network-connect", || {
                    crate::dbus::sync::connection::Builder::system()
                        .method_timeout(CALL_TIMEOUT)
                        .build_blocking()
                }) {
                    Deadline::Answered(Ok(connection)) => connection,
                    Deadline::Answered(Err(e)) => {
                        tracing::warn!("network: NetworkManager is unavailable: {e:#}");
                        let _ = worker_events.send(Message::Snapshot(NetworkSnapshot::default()));
                        return;
                    }
                    Deadline::Expired => {
                        tracing::warn!(
                            "network: the system bus did not answer within {BUS_TIMEOUT:?}"
                        );
                        let _ = worker_events.send(Message::Snapshot(NetworkSnapshot::default()));
                        return;
                    }
                    // A thread this process could not start is not the bus
                    // failing to answer, and the log must not say it was.
                    Deadline::Unspawned(error) => {
                        tracing::warn!(
                        "network: the system bus could not be asked: no deadline thread: {error}"
                    );
                        let _ = worker_events.send(Message::Snapshot(NetworkSnapshot::default()));
                        return;
                    }
                };

            // One match rule for the whole daemon rather than one per object.
            // The manager's properties, each device's, each access point's and
            // each saved connection's all arrive on it, and every one of them
            // is a reason to read again: a strength that moved, a device that
            // associated, a connection somebody added from nmcli.
            // Over-receiving costs a read that finds nothing changed and is
            // dropped by the comparison in `refresh`, and `note_refresh`
            // collapses a burst of them into one; missing one is a picker
            // that says a network is still there after the radio was switched
            // off.
            if let Err(e) = crate::dbus_util::pump(
                connection.clone(),
                worker_commands.clone(),
                "network-signals",
                format!("type='signal',interface='org.freedesktop.DBus.Properties',sender='{NM}'"),
                |_, commands| note_refresh(commands),
                note_feed_ended,
            ) {
                tracing::warn!("network: could not follow NetworkManager's signals: {e:#}");
            }

            Worker::new(connection, worker_events).run(&inbox);
        });

    if spawned.is_err() {
        tracing::warn!("network: the worker could not start");
        let _ = events.send(Message::Snapshot(NetworkSnapshot::default()));
    }
    commands
}

struct Worker {
    connection: crate::dbus::sync::Connection,
    events: smithay::reexports::calloop::channel::Sender<Message>,
    /// The last snapshot sent, or `None` when the next read is owed an
    /// answer regardless of what it says.
    ///
    /// `None` on open is what makes a picker opening on a machine with no
    /// NetworkManager get `available: false` instead of silence: the empty
    /// snapshot equals the initial one, so an unconditional comparison would
    /// drop the only answer the picker ever needed.
    last: Option<NetworkSnapshot>,
    /// Whether a picker is up. While it is not, a signal is still received —
    /// the match rule stays — and the refresh it asks for is dropped; a
    /// command somebody sent by name is still acted on, and reports itself in
    /// the snapshot that follows it.
    watching: bool,
    /// What the last attempt to join something said, carried on the next
    /// snapshot. Kept here rather than read back off the daemon because
    /// NetworkManager reports a refused passphrase as an activation that
    /// ended, with the reason on an object that is gone by the time anything
    /// could ask.
    error: Option<String>,
    /// What the reads fill in and what they are read against — see [`Cache`].
    cache: Cache,
}

/// What the worker keeps between reads, and what a read fills in.
///
/// A read runs on the throwaway thread [`crate::dbus_util::with_deadline`]
/// hands it, so the state it touches travels with it rather than sitting on
/// the worker that is waiting: [`Worker::read`] copies this into the closure,
/// the read on the other thread works on that copy, and the answer is put back
/// when it arrives. A read that times out puts nothing back, which leaves
/// these as they were — the same rule the snapshot follows.
#[derive(Clone, Default)]
struct Cache {
    /// How the networks of the last read classify themselves, by SSID.
    ///
    /// The picker draws a row per network from the snapshot, and joining one
    /// has to tell NetworkManager what the access point advertised rather
    /// than guess: WPA3 wants `sae`, and `wpa-psk` against a WPA3-only
    /// network is a passphrase rejected without ever being tried. Kept from
    /// `read` so that the join can say so without the shell having to send
    /// the answer back.
    security: HashMap<String, String>,
    /// Saved wireless connections by SSID, and when they were read.
    ///
    /// Rebuilding this costs one `ListConnections` plus a `GetSettings` per
    /// connection, and `read` runs on every NetworkManager property signal —
    /// most of which are a single access point's strength moving. The cache
    /// bounds that to one rebuild per [`KNOWN_TTL`], and opening the picker
    /// clears it so the list is fresh when it matters.
    known: HashMap<String, zbus::OwnedObjectPath>,
    known_at: Option<std::time::Instant>,
    /// What a scan is waiting on, or `None` when this compositor has not asked
    /// for one since the picker opened. See [`Worker::scan`] and [`scanning`].
    scan_asked: Option<ScanAsk>,
}

/// How long [`Cache::known`] is believed without re-reading NetworkManager.
///
/// A saved connection can be edited in place — same object path, new SSID — and
/// nothing this worker subscribes to says so, so the cache expires rather than
/// living until the picker reopens.
const KNOWN_TTL: std::time::Duration = std::time::Duration::from_secs(30);

/// What one `RequestScan` from this compositor is waiting on.
///
/// `LastScan` moving past [`ScanAsk::last_seen`] is the only completion signal
/// the interface offers, so the ask carries the number it read before the
/// request — and when the request was made, because that number does not always
/// move. See [`scan_running`].
#[derive(Clone, Copy, Debug)]
struct ScanAsk {
    /// What `LastScan` read immediately before `RequestScan` was sent.
    last_seen: i64,
    /// When the scan was asked for.
    at: std::time::Instant,
}

impl ScanAsk {
    /// How much of [`SCAN_TIMEOUT`] is left.
    ///
    /// What the worker may block for before it has to read and send again;
    /// zero once the bound is up.
    fn left(&self, now: std::time::Instant) -> std::time::Duration {
        SCAN_TIMEOUT.saturating_sub(now.duration_since(self.at))
    }
}

/// How long a scan this compositor asked for is believed to be running.
///
/// A scan is the radio hopping a couple of dozen channels, so this is generous
/// on purpose: being wrong towards "still looking" only costs the picker the
/// word. It exists because `LastScan` is not guaranteed to move — a driver
/// refuses to scan while associated, a device can be removed mid-scan, and
/// NetworkManager can come back with a device whose `LastScan` never advances —
/// and without a bound the latch left an empty picker saying "Looking…" until
/// it was closed.
const SCAN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

impl Worker {
    fn new(
        connection: crate::dbus::sync::Connection,
        events: smithay::reexports::calloop::channel::Sender<Message>,
    ) -> Self {
        Self {
            connection,
            events,
            last: None,
            watching: false,
            error: None,
            cache: Cache::default(),
        }
    }

    fn run(mut self, inbox: &mpsc::Receiver<Command>) {
        loop {
            let command = match self.cache.scan_asked {
                // Nothing is waiting on the daemon: block until something is.
                None => match inbox.recv() {
                    Ok(command) => command,
                    Err(_) => return,
                },
                // A scan is in flight, so wake at its bound even if the daemon
                // never says it finished. Nothing else would read again while
                // no access point changed, and the picker would keep saying
                // "Looking…" — see [`scan_running`] and [`Worker::scan`].
                Some(ask) => {
                    match inbox.recv_timeout(ask.left(std::time::Instant::now())) {
                        Ok(command) => command,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            // Forget it, and read once more so the snapshot the
                            // shell draws from says it is not running.
                            self.cache.scan_asked = None;
                            self.refresh();
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                }
            };
            // Checked before the not-watching gate: a bus disconnect while no
            // picker is open still must stop the worker so the next command
            // starts a replacement on a fresh connection.
            if stream_ended(&command) {
                tracing::warn!(
                    "network: the bus connection is gone; the next request restarts the worker"
                );
                self.error = None;
                self.cache.scan_asked = None;
                let _ = self
                    .events
                    .send(Message::Snapshot(NetworkSnapshot::default()));
                return;
            }
            match command {
                Command::Watch(on) => {
                    self.watching = on;
                    if on {
                        // The list as it stands, then a scan so that it is
                        // read again with whatever the radio finds. Both,
                        // because a scan takes a couple of seconds and a
                        // picker that showed nothing until it finished would
                        // look broken every time it opened.
                        //
                        // The saved connections are re-read too: the picker is
                        // where their one-click-join flag is shown, and a
                        // connection added since it was last open should not
                        // wait out the cache.
                        //
                        // The last snapshot is forgotten first so the open
                        // always answers, even when the honest answer is the
                        // empty default snapshot (a machine with no
                        // NetworkManager). Without this the picker waits for
                        // an update that was equal to `last` and never sent.
                        self.last = None;
                        self.cache.known_at = None;
                        self.refresh();
                        self.scan();
                    } else {
                        // Forgotten, so that the next open sends a snapshot
                        // rather than comparing against a list from an hour
                        // ago and deciding nothing changed.
                        self.last = None;
                        self.cache.security.clear();
                        self.error = None;
                        self.cache.scan_asked = None;
                    }
                }
                // Only the read the signal pump asks for is dropped while no
                // picker is up: a property changing on the daemon is not a
                // reason to read a list nobody can see. Everything below it
                // is a named request — a picker's button, or the documented
                // `viewport msg network.connect|disconnect|radio` verbs — and
                // gating those on `watching`, which starts false, made the
                // CLI silently inert unless a picker happened to be open.
                command if !self.watching && command.is_signal_read() => {
                    // The command is taken even though the read is not: that
                    // is what brings the coalescing bit down. A bit left set
                    // by a refresh nobody wanted would silence every later
                    // signal until the picker was reopened.
                    take_refresh(false);
                }
                Command::Refresh => {
                    take_refresh(true);
                    self.refresh();
                }
                Command::Connect { ssid, passphrase } => {
                    // An empty SSID is a usage error from the caller, not a
                    // NetworkManager failure: report it the same way (next
                    // snapshot's `error`) without touching the daemon, so a
                    // hidden network that publishes "" cannot be "joined"
                    // into a connection named nothing.
                    if let Err(e) = validate_ssid(&ssid) {
                        self.error = Some(e);
                        self.refresh();
                        continue;
                    }
                    // `Some` only when the scan classified this name in a
                    // read this compositor made; `None` is a by-name join
                    // (`viewport msg`) with no row behind it. The join needs
                    // the distinction — see `connect` — because a no-passphrase
                    // join for a never-seen name must not be assumed open.
                    let security = self.cache.security.get(&ssid).cloned();
                    self.error = self
                        .connect(&ssid, passphrase.as_deref(), security.as_deref())
                        .err()
                        .map(connect_error);
                    if let Some(e) = self.error.as_ref() {
                        tracing::info!("network: joining {ssid:?} failed: {e}");
                    }
                    self.refresh();
                }
                Command::Disconnect => {
                    self.error = self.disconnect().err();
                    self.refresh();
                }
                Command::Radio(enabled) => {
                    self.error = self.set_radio(enabled).err();
                    self.refresh();
                }
                // Handled before the match above; kept for exhaustiveness.
                Command::StreamEnded => {}
            }
        }
    }

    /// Read everything and send it, if it is not what was sent last.
    fn refresh(&mut self) {
        let snapshot = self.read();
        if self.last.as_ref() == Some(&snapshot) {
            return;
        }
        self.last = Some(snapshot.clone());
        let _ = self.events.send(Message::Snapshot(snapshot));
    }

    /// Read everything, giving up on a bus that does not answer.
    ///
    /// A read is a `GetAll` per access point on a bus, so a wedged
    /// daemon is not a slow answer but no answer at all — and it used to park
    /// this worker for the session, with nothing in the log and no way back.
    /// The read runs on a throwaway thread and this one gives up at
    /// [`BUS_TIMEOUT`], keeping the last snapshot rather than inventing an
    /// empty one: a picker that says nothing is there is worse than one
    /// showing the list from a minute ago, and the next signal reads again.
    fn read(&mut self) -> NetworkSnapshot {
        let connection = self.connection.clone();
        let error = self.error.clone();
        let mut cache = self.cache.clone();
        let answered = crate::dbus_util::with_deadline(BUS_TIMEOUT, "network-read", move || {
            let snapshot = read_snapshot(&connection, &mut cache, error);
            (snapshot, cache)
        });
        let (snapshot, cache) = match answered {
            Deadline::Answered(answered) => answered,
            Deadline::Expired => {
                tracing::warn!(
                    "network: the bus did not answer within {BUS_TIMEOUT:?}; keeping the last snapshot"
                );
                return self.last.clone().unwrap_or_default();
            }
            Deadline::Unspawned(error) => {
                tracing::warn!(
                    "network: the bus could not be asked: no deadline thread: {error}; keeping the last snapshot"
                );
                return self.last.clone().unwrap_or_default();
            }
        };
        // Nothing comes back from a read that timed out, which leaves the
        // caches as they were rather than half-filled.
        self.cache = cache;
        snapshot
    }

    /// Ask the radio to look around.
    ///
    /// The answer is not waited for and there is nothing to wait for: the
    /// device publishes what it found as it finds it, and every one of those
    /// is a `PropertiesChanged` that comes back here as a refresh. A scan
    /// already in progress is refused with `AlreadyScanning`, which is not
    /// worth reporting — it means the thing that was asked for is happening.
    ///
    /// Under the same deadline as a read, and for the same reason: the
    /// `LastScan` read and the `RequestScan` that follows it are two more
    /// round trips to a daemon that may have stopped answering.
    fn scan(&mut self) {
        let connection = self.connection.clone();
        let asked = crate::dbus_util::with_deadline(BUS_TIMEOUT, "network-scan", move || {
            scan_now(&connection)
        });
        match asked {
            Deadline::Answered(Some(before)) => {
                self.cache.scan_asked = Some(ScanAsk {
                    last_seen: before,
                    at: std::time::Instant::now(),
                })
            }
            // Refused — `AlreadyScanning`, or a radio that is switched off —
            // and `scan_now` has said which at debug.
            Deadline::Answered(None) => {}
            Deadline::Expired => {
                tracing::warn!("network: a scan did not answer within {BUS_TIMEOUT:?}");
            }
            Deadline::Unspawned(error) => {
                tracing::warn!("network: a scan could not be asked: no deadline thread: {error}");
            }
        }
    }

    /// Join a network, one of the two ways there are to.
    ///
    /// A network NetworkManager already has a connection for is activated:
    /// that is the saved passphrase, the saved 802.1X identity and whatever
    /// else somebody configured with nmcli or another desktop's applet, and
    /// making a second connection beside it would leave two entries for one
    /// network and only one of them right.
    ///
    /// A network it does not know is `AddAndActivateConnection`, which is what
    /// `nmcli device wifi connect` does: a connection is created from the
    /// passphrase and activated in one call, and NetworkManager keeps the
    /// secret in the store the rest of the desktop already reads. Nothing here
    /// writes it down — the string arrives in a request, goes out in a method
    /// call and is dropped with the command.
    ///
    /// `security` is what the access point advertised, as `security_of`
    /// classified it when the list was read — which is how the connection
    /// document knows to ask for SAE on a WPA3 network rather than trying the
    /// passphrase against a scheme the network does not speak.
    fn connect(
        &mut self,
        ssid: &str,
        passphrase: Option<&str>,
        security: Option<&str>,
    ) -> Result<(), String> {
        validate_ssid(ssid)?;
        let connection = self.connection.clone();
        let mut cache = self.cache.clone();
        let ssid_owned = ssid.to_owned();
        let passphrase_owned = passphrase.map(str::to_owned);
        let security_owned = security.map(str::to_owned);
        let answered = crate::dbus_util::with_deadline(BUS_TIMEOUT, "network-join", move || {
            let result = connect_now(
                &connection,
                &mut cache,
                &ssid_owned,
                passphrase_owned.as_deref(),
                security_owned.as_deref(),
            );
            (result, cache)
        });
        match answered {
            Deadline::Answered((result, cache)) => {
                self.cache = cache;
                result
            }
            Deadline::Expired => {
                tracing::warn!("network: joining did not answer within {BUS_TIMEOUT:?}");
                Err(format!(
                    "NetworkManager is not answering within {BUS_TIMEOUT:?}"
                ))
            }
            Deadline::Unspawned(error) => {
                tracing::warn!("network: joining could not be asked: no deadline thread: {error}");
                Err(format!(
                    "NetworkManager is not answering: no deadline thread: {error}"
                ))
            }
        }
    }

    /// Leave the network in use.
    ///
    /// The device is disconnected rather than the connection deleted or
    /// deactivated by name: what somebody means by leaving a network is that
    /// the radio should stop being on it, and `Disconnect` is the one call
    /// that says exactly that whatever is currently active.
    fn disconnect(&self) -> Result<(), String> {
        let connection = self.connection.clone();
        let answered =
            crate::dbus_util::with_deadline(BUS_TIMEOUT, "network-disconnect", move || {
                disconnect_now(&connection)
            });
        match answered {
            Deadline::Answered(result) => result,
            Deadline::Expired => {
                tracing::warn!("network: disconnect did not answer within {BUS_TIMEOUT:?}");
                Err(format!(
                    "NetworkManager is not answering within {BUS_TIMEOUT:?}"
                ))
            }
            Deadline::Unspawned(error) => {
                tracing::warn!(
                    "network: disconnect could not be asked: no deadline thread: {error}"
                );
                Err(format!(
                    "NetworkManager is not answering: no deadline thread: {error}"
                ))
            }
        }
    }

    /// Switch the radio on or off. `None` is a toggle, read from what the
    /// daemon says now rather than from the last snapshot — an rfkill switch
    /// flicked on the side of a laptop changes this without anything on screen
    /// hearing about it first.
    fn set_radio(&self, enabled: Option<bool>) -> Result<(), String> {
        let connection = self.connection.clone();
        let answered = crate::dbus_util::with_deadline(BUS_TIMEOUT, "network-radio", move || {
            set_radio_now(&connection, enabled)
        });
        match answered {
            Deadline::Answered(result) => result,
            Deadline::Expired => {
                tracing::warn!("network: radio toggle did not answer within {BUS_TIMEOUT:?}");
                Err(format!(
                    "NetworkManager is not answering within {BUS_TIMEOUT:?}"
                ))
            }
            Deadline::Unspawned(error) => {
                tracing::warn!(
                    "network: radio toggle could not be asked: no deadline thread: {error}"
                );
                Err(format!(
                    "NetworkManager is not answering: no deadline thread: {error}"
                ))
            }
        }
    }
}

fn connect_now(
    connection: &crate::dbus::sync::Connection,
    cache: &mut Cache,
    ssid: &str,
    passphrase: Option<&str>,
    security: Option<&str>,
) -> Result<(), String> {
    let manager = proxy(connection, MANAGER_PATH, NM)
        .ok_or_else(|| "NetworkManager is not answering".to_owned())?;
    let device =
        wireless_device(connection).ok_or_else(|| "there is no wireless device".to_owned())?;

    // Read or re-read before the join: the answer is which saved
    // connection this network already has, if any.
    known_networks(connection, cache);
    if let Some(saved) = cache.known.get(ssid).cloned() {
        // A passphrase was supplied for a network that already has a
        // saved connection. Activating the saved profile as-is would
        // ignore it, so a corrected secret could never replace a wrong
        // one stored by a failed first join — the only way back would
        // be deleting the profile by hand. The new secret is written
        // into the saved connection and then activated; the scheme it
        // goes under is the one the saved profile already uses, so an
        // enterprise profile (which has no PSK slot to write) is
        // refused rather than silently keeping its stored secret.
        if let Some(passphrase) = passphrase {
            if !passphrase.is_empty() {
                update_saved_secret(connection, &saved, ssid, passphrase)?;
            }
        }
        // `"/"` for the specific object: any access point publishing this
        // network will do, which is the whole point of a mesh.
        let root = zbus::ObjectPath::try_from("/").expect("\"/\" is an object path");
        return manager
            .method::<_, zbus::OwnedObjectPath>(
                "ActivateConnection",
                &(saved.as_ref(), device.as_ref(), root),
            )
            .map(|_| ())
            .map_err(crate::dbus_util::complaint);
    }

    // No saved connection. A join with no passphrase for a name the scan
    // never classified is refused here rather than handed to
    // NetworkManager as an open profile (see `new_connection`): with no
    // row behind it, this compositor does not know whether the network
    // is open at all, and storing an open one under a secured name would
    // shadow the real join for that name. A classified-open name
    // (`Some("")`) and a name with a passphrase are both fine.
    let passphrase = passphrase.unwrap_or_default();
    let settings = new_connection(ssid, passphrase, security)?;
    let root = zbus::ObjectPath::try_from("/").expect("\"/\" is an object path");
    // The `Ok` here is the daemon storing a connection for this network.
    manager
        .method::<_, (zbus::OwnedObjectPath, zbus::OwnedObjectPath)>(
            "AddAndActivateConnection",
            &(settings, device.as_ref(), root),
        )
        .map_err(crate::dbus_util::complaint)?;
    // ...and the map this join was decided from was read before that, so
    // for `KNOWN_TTL` it keeps saying the network is not saved: the row
    // the join was clicked from would still read `known: false`, and a
    // second click would come back here and call
    // `AddAndActivateConnection` again, leaving two profiles for one
    // network. Dropped rather than patched by hand so that the next read
    // takes the daemon's answer — including whatever name it gave the
    // connection it just created.
    cache.known_at = None;
    Ok(())
}

/// Write a supplied passphrase into a saved connection, so that
/// activating it uses the corrected secret instead of the stored one.
///
/// The scheme the secret goes under is the one the saved profile
/// already uses, read back out of it: an `802.11` profile's key
/// management says which secret slot there is (`psk` for wpa-psk and
/// sae, `wep-key0` for WEP), and writing the same slot keeps the
/// profile the same kind of connection it was. A profile with no
/// passphrase slot — enterprise, or open — has nowhere for the secret
/// to go, so the update is refused with a sentence rather than
/// silently leaving the stored secret in place to fail again.
///
/// The length rules are the same ones a fresh join takes
/// ([`passphrase_ok_for`]), checked against the profile's scheme, so a
/// corrected secret is held to what a first secret is.
fn update_saved_secret(
    connection: &crate::dbus::sync::Connection,
    saved: &zbus::OwnedObjectPath,
    ssid: &str,
    passphrase: &str,
) -> Result<(), String> {
    let saved_proxy = proxy(
        connection,
        saved.as_str(),
        "org.freedesktop.NetworkManager.Settings.Connection",
    )
    .ok_or_else(|| "NetworkManager is not answering".to_owned())?;
    type Settings = HashMap<String, HashMap<String, zbus::OwnedVariant>>;
    let sections: Settings = saved_proxy
        .method("GetSettings", &())
        .map_err(crate::dbus_util::complaint)?;
    let scheme = sections
        .get("802-11-wireless-security")
        .and_then(|section| section.get("key-mgmt"))
        .and_then(|value| String::try_from(value.clone()).ok())
        .unwrap_or_default();
    let (slot, scheme_security) = match secret_slot_for(scheme.as_str()) {
        Some(pair) => pair,
        None => {
            return Err(format!(
                "failed to join {ssid:?}: the saved connection for it takes no \
                 passphrase (key management {scheme:?}); a typed passphrase cannot \
                 replace its secret"
            ));
        }
    };
    if !passphrase_ok_for(passphrase, scheme_security) {
        let what = if scheme_security == "wep" {
            "a WEP key must be 5, 13, 16 or 29 characters, or 10, 26, 32 or 58 hex digits"
        } else {
            "a passphrase must be between 8 and 63 characters"
        };
        return Err(format!("failed to join {ssid:?}: {what}"));
    }
    let mut section: HashMap<&str, zbus::Variant> = HashMap::new();
    section.insert(slot, zbus::Variant::from(passphrase));
    // `Update` takes the whole connection; a partial write is
    // `Update2` with a flags argument. The daemon merges a settings
    // document given here into the stored one, so the one section is
    // enough — the same shape `AddAndActivateConnection` took above.
    let mut document: HashMap<&str, HashMap<&str, zbus::Variant>> = HashMap::new();
    document.insert("802-11-wireless-security", section);
    saved_proxy
        .method::<_, ()>("Update", &(document,))
        .map_err(crate::dbus_util::complaint)
}

fn disconnect_now(connection: &crate::dbus::sync::Connection) -> Result<(), String> {
    let device =
        wireless_device(connection).ok_or_else(|| "there is no wireless device".to_owned())?;
    let device_proxy = proxy(
        connection,
        device.as_str(),
        "org.freedesktop.NetworkManager.Device",
    )
    .ok_or_else(|| "NetworkManager is not answering".to_owned())?;
    device_proxy
        .method::<(), ()>("Disconnect", &())
        .map_err(crate::dbus_util::complaint)
}

fn set_radio_now(
    connection: &crate::dbus::sync::Connection,
    enabled: Option<bool>,
) -> Result<(), String> {
    let manager = proxy(connection, MANAGER_PATH, NM)
        .ok_or_else(|| "NetworkManager is not answering".to_owned())?;
    let enabled = match enabled {
        Some(enabled) => enabled,
        None => !manager.property::<bool>("WirelessEnabled").unwrap_or(false),
    };
    manager
        .put_property("WirelessEnabled", enabled)
        .map_err(crate::dbus_util::complaint)
}

/// Read the daemon, on the thread [`Worker::read`] hands the work to.
///
/// Free rather than a method so it can run where there is a connection, a copy
/// of the caches and no worker — the same shape `read_snapshot` has in
/// `power.rs`. Everything in it is bus I/O, which is what the deadline around
/// it is for.
fn read_snapshot(
    connection: &crate::dbus::sync::Connection,
    cache: &mut Cache,
    error: Option<String>,
) -> NetworkSnapshot {
    let Some(manager) = proxy(connection, MANAGER_PATH, NM) else {
        return NetworkSnapshot::default();
    };

    // `available` is the answer to "did NetworkManager answer", so nothing
    // is filled in until a read has. Building a proxy is local — it
    // introspects nothing and talks to nobody — and the reads below were
    // `unwrap_or(false)`/`unwrap_or(0)`, so a daemon that accepted the
    // connection and then wedged drew as a radio switched off: the picker
    // said "Wi-Fi is switched off" behind an On switch, offering to turn
    // on a radio whose state was never learned. An unanswered read is the
    // snapshot with nothing in it, which the picker already says the
    // honest thing about.
    let (Ok(enabled), Ok(state)) = (
        manager.property::<bool>("WirelessEnabled"),
        manager.property::<u32>("State"),
    ) else {
        tracing::debug!("network: NetworkManager did not answer");
        return NetworkSnapshot {
            error,
            ..NetworkSnapshot::default()
        };
    };

    let mut snapshot = NetworkSnapshot {
        available: true,
        enabled,
        state: match state {
            STATE_CONNECTED_LOCAL..=STATE_CONNECTED_GLOBAL => "connected",
            STATE_CONNECTING => "connecting",
            0 => "unknown",
            _ => "disconnected",
        }
        .to_owned(),
        error,
        ..NetworkSnapshot::default()
    };

    // The device list is the other answer a snapshot is drawn from, and a
    // failure here is again an unanswered question rather than a machine
    // with no radio: reporting `wireless: false` would have the picker say
    // "No wireless device" about one it never asked.
    let Ok(devices) = manager.property::<Vec<zbus::OwnedObjectPath>>("Devices") else {
        tracing::debug!("network: NetworkManager did not answer its device list");
        return NetworkSnapshot {
            error: snapshot.error.clone(),
            ..NetworkSnapshot::default()
        };
    };
    known_networks(connection, cache);

    for path in &devices {
        let Some(device) = proxy(
            connection,
            path.as_str(),
            "org.freedesktop.NetworkManager.Device",
        ) else {
            continue;
        };
        let kind = device.property::<u32>("DeviceType").unwrap_or(0);
        let state = device.property::<u32>("State").unwrap_or(0);
        if kind == DEVICE_ETHERNET && state == DEVICE_ACTIVATED {
            snapshot.wired = true;
            continue;
        }
        if kind != DEVICE_WIFI {
            continue;
        }
        // The first wireless device and no other. A machine with two is a
        // laptop with a USB adapter plugged in, and a picker that listed
        // both radios' views of the same room would offer every network
        // twice with no way to tell which row was which.
        if snapshot.wireless {
            continue;
        }
        snapshot.wireless = true;
        read_wireless(connection, path, cache, &mut snapshot);
    }

    snapshot
}

/// One wireless device: what it can see, and what it is on.
fn read_wireless(
    connection: &crate::dbus::sync::Connection,
    path: &zbus::OwnedObjectPath,
    cache: &mut Cache,
    snapshot: &mut NetworkSnapshot,
) {
    let Some(wireless) = proxy(
        connection,
        path.as_str(),
        "org.freedesktop.NetworkManager.Device.Wireless",
    ) else {
        return;
    };

    // The path of the access point in use, so the row for it can say so.
    // `"/"` is the object path that means none, which is what this
    // property is while the radio is associating or off.
    let active: String = wireless
        .property::<zbus::OwnedObjectPath>("ActiveAccessPoint")
        .map(|path| path.as_str().to_owned())
        .unwrap_or_default();

    let points: Vec<zbus::OwnedObjectPath> = wireless.property("AccessPoints").unwrap_or_default();
    // Capped: a wedged daemon could hand back an unbounded list, and
    // the merge below is O(n^2) in it. A few hundred is far past any
    // real radio's view.
    const MAX_ACCESS_POINTS: usize = 512;
    let points = &points[..points.len().min(MAX_ACCESS_POINTS)];

    // Merged by name rather than listed by radio. A house with a mesh
    // publishes the same SSID from three access points and joining it is
    // joining the network; three rows that all say "kitchen" is a choice
    // that is not one. The strongest of them is the one whose strength the
    // row shows, because that is the one the radio would use.
    let mut observations: Vec<Observed> = Vec::with_capacity(points.len());
    for point in points {
        // One `GetAll` per access point rather than five property gets:
        // at forty access points with caching off, the per-property reads
        // were some two hundred bus round trips per refresh, where the
        // whole property set is one call — the same trade tray.rs makes
        // for a tray item. An answer that omits a property (a daemon
        // publishing none of them) defaults exactly as a failed per-
        // property get used to: no SSID, no row.
        let Some(properties) = proxy(
            connection,
            point.as_str(),
            "org.freedesktop.DBus.Properties",
        ) else {
            continue;
        };
        let Ok(values) = properties.method::<_, HashMap<String, zbus::OwnedVariant>>(
            "GetAll",
            &("org.freedesktop.NetworkManager.AccessPoint",),
        ) else {
            continue;
        };
        let raw: Vec<u8> = values
            .get("Ssid")
            .and_then(|v| Vec::<u8>::try_from(v.clone()).ok())
            .unwrap_or_default();
        // A hidden network publishes an empty SSID and a non-UTF-8 one
        // cannot be written into JSON, drawn in a list or typed back.
        // Neither is a row somebody could act on.
        let Ok(ssid) = String::from_utf8(raw) else {
            continue;
        };
        if ssid.is_empty() {
            continue;
        }

        observations.push(Observed {
            ssid,
            strength: values
                .get("Strength")
                .and_then(|v| u8::try_from(v.clone()).ok())
                .unwrap_or(0),
            security: security_of(
                values
                    .get("Flags")
                    .and_then(|v| u32::try_from(v.clone()).ok())
                    .unwrap_or(0),
                values
                    .get("WpaFlags")
                    .and_then(|v| u32::try_from(v.clone()).ok())
                    .unwrap_or(0),
                values
                    .get("RsnFlags")
                    .and_then(|v| u32::try_from(v.clone()).ok())
                    .unwrap_or(0),
            ),
            active: !active.is_empty() && active != "/" && active == point.as_str(),
        });
    }
    let merged = merge_access_points(observations, &cache.known);

    // Remembered for the join: what each network advertised is what the
    // connection document has to ask for. See `new_connection`. Pruned
    // to the current scan — networks that have gone away should not
    // linger for the session, only to be joined by a name the picker
    // no longer shows.
    let current: HashSet<&str> = merged.iter().map(|row| row.ssid.as_str()).collect();
    cache
        .security
        .retain(|ssid, _| current.contains(ssid.as_str()));
    for row in &merged {
        cache
            .security
            .insert(row.ssid.clone(), row.security.to_owned());
    }

    snapshot.ssid = merged
        .iter()
        .find(|row| row.active)
        .map(|row| row.ssid.clone());
    snapshot.access_points = merged;
    snapshot.scanning = scanning(cache.scan_asked, &wireless);
}

/// Whether the scan this compositor asked for is still running.
///
/// There is no "scanning" property, and `LastScan` — the one thing the
/// interface offers — is a `CLOCK_BOOTTIME` timestamp in milliseconds,
/// which this process cannot read: `Instant` is `CLOCK_MONOTONIC` and the
/// two differ by however long the machine has been suspended. So the
/// comparison is against the daemon's own previous answer rather than
/// against a clock. `RequestScan` records what `LastScan` was when it was
/// asked, and the scan is running until that number moves — or until
/// [`SCAN_TIMEOUT`] says it should have, whichever comes first.
///
/// It only ever says a word on the picker, so the one case it gets wrong —
/// a scan somebody else asked for, which this never saw begin — costs
/// nothing but the word.
fn scanning(asked: Option<ScanAsk>, wireless: &crate::dbus::sync::Proxy<'static>) -> bool {
    let Some(ask) = asked else {
        return false;
    };
    let last_scan = wireless.property::<i64>("LastScan").unwrap_or(-1);
    scan_running(ask, std::time::Instant::now(), last_scan)
}

/// Whether `ask` is the scan still running, given what `LastScan` reads now.
///
/// Two things finish it: the daemon's number moving past what the request read
/// before it, and the bound running out. The second is not a nicety — nothing
/// guarantees the first happens (a scan refused off-channel, a device removed
/// mid-scan, NetworkManager restarted onto a device whose `LastScan` never
/// advances), and a latch that waits on one signal that never comes left the
/// picker saying "Looking…" for the rest of the session.
fn scan_running(ask: ScanAsk, now: std::time::Instant, last_scan: i64) -> bool {
    ask.left(now) > std::time::Duration::ZERO && ask.last_seen == last_scan
}

/// Every saved wireless connection, by the network it is for.
///
/// This is what tells a row that can be joined with one click from one
/// that has to ask for a passphrase first, and it is also how a known
/// network is activated: the connection object is what
/// `ActivateConnection` takes.
///
/// Cached, because the answer changes only when a connection is added,
/// removed or edited, and this is called on every NetworkManager property
/// signal. The caller reads the map back out of the cache it was handed,
/// which is cheaper than the `GetSettings` round trip per connection this
/// replaces — and it is a copy of that cache, so a read that times out
/// leaves the last answer standing.
fn known_networks(connection: &crate::dbus::sync::Connection, cache: &mut Cache) {
    if cache.known_at.is_some_and(|at| at.elapsed() < KNOWN_TTL) {
        return;
    }

    let mut known: HashMap<String, zbus::OwnedObjectPath> = HashMap::new();
    let Some(settings) = proxy(
        connection,
        SETTINGS_PATH,
        "org.freedesktop.NetworkManager.Settings",
    ) else {
        // Settings is unavailable but the daemon is not: keep the last
        // answer rather than telling the picker no network is saved, which
        // would make every row look like it needs a passphrase.
        return;
    };
    let connections: Vec<zbus::OwnedObjectPath> = match settings.method("ListConnections", &()) {
        Ok(connections) => connections,
        Err(_) => {
            // Transient failure: keep the last answer without
            // extending the cache, mirroring the Settings branch
            // above — an empty list cached here would poison
            // `KNOWN_TTL` with "nothing saved".
            return;
        }
    };
    for path in connections {
        let Some(saved) = proxy(
            connection,
            path.as_str(),
            "org.freedesktop.NetworkManager.Settings.Connection",
        ) else {
            continue;
        };
        type Settings = HashMap<String, HashMap<String, zbus::OwnedVariant>>;
        let Ok(sections) = saved.method::<(), Settings>("GetSettings", &()) else {
            continue;
        };
        let Some(wireless) = sections.get("802-11-wireless") else {
            continue;
        };
        let Some(raw) = wireless.get("ssid").and_then(as_bytes) else {
            continue;
        };
        if let Ok(ssid) = String::from_utf8(raw) {
            // Several connections can share one SSID (created by different
            // tools, or a duplicate a failed join left behind), and
            // `ListConnections` order is unspecified — a last-insert-wins
            // map would make which profile a join activates depend on it.
            // The lowest object path wins instead, deterministically, so
            // the same daemon state always activates the same profile.
            let replace = match known.get(&ssid) {
                Some(existing) => path.as_str() < existing.as_str(),
                None => true,
            };
            if replace {
                known.insert(ssid, path);
            }
        }
    }

    cache.known = known;
    cache.known_at = Some(std::time::Instant::now());
}

/// Ask the radio to look around, on the thread [`Worker::scan`] hands it to.
///
/// Returns what `LastScan` said before the request when the daemon took it,
/// so that "the number has not moved" is a question about this scan rather
/// than about one that finished a minute ago, and `None` when the request was
/// refused. `AlreadyScanning` is not a failure — what was asked for is
/// happening — and neither is a radio that is switched off, which is a picker
/// that already says so.
fn scan_now(connection: &crate::dbus::sync::Connection) -> Option<i64> {
    let path = wireless_device(connection)?;
    let wireless = proxy(
        connection,
        path.as_str(),
        "org.freedesktop.NetworkManager.Device.Wireless",
    )?;
    // Read before asking, so that "the number has not moved" is a question
    // about this scan and not about one that finished a minute ago.
    let before = wireless.property::<i64>("LastScan").unwrap_or(-1);
    let options: HashMap<&str, zbus::Variant> = HashMap::new();
    match wireless.method::<(HashMap<&str, zbus::Variant>,), ()>("RequestScan", &(options,)) {
        Ok(()) => Some(before),
        Err(e) => {
            tracing::debug!("network: a scan was refused: {e}");
            None
        }
    }
}

/// The first wireless device, which is the one everything acts on.
fn wireless_device(connection: &crate::dbus::sync::Connection) -> Option<zbus::OwnedObjectPath> {
    let manager = proxy(connection, MANAGER_PATH, NM)?;
    let devices: Vec<zbus::OwnedObjectPath> = manager.property("Devices").unwrap_or_default();
    devices.into_iter().find(|path| {
        proxy(
            connection,
            path.as_str(),
            "org.freedesktop.NetworkManager.Device",
        )
        .and_then(|device| device.property::<u32>("DeviceType").ok())
            == Some(DEVICE_WIFI)
    })
}

/// A proxy onto one NetworkManager object, with property caching off.
///
/// Free rather than a method because [`read_snapshot`] runs on the throwaway
/// thread [`crate::dbus_util::with_deadline`] hands it, where there is a
/// connection and no worker.
fn proxy(
    connection: &crate::dbus::sync::Connection,
    path: &str,
    interface: &str,
) -> Option<crate::dbus::sync::Proxy<'static>> {
    crate::dbus::sync::proxy::Builder::new(connection)
        .destination(NM.to_owned())
        .path(path.to_owned())
        .interface(interface.to_owned())
        // Uncached for the reason power.rs gives: these properties are
        // read once each and thrown away, and a cache is a second
        // subscription per object — one per access point, here.
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build_blocking()
        .ok()
}

/// One access point as the radio reported it, before de-duplication.
///
/// Kept separate from [`AccessPoint`] (the snapshot row) so that
/// [`merge_access_points`] can be tested without a bus: the read path
/// collects these from D-Bus and the merge is pure.
struct Observed {
    ssid: String,
    strength: u8,
    security: &'static str,
    active: bool,
}

/// Merge raw scan observations into one row per SSID.
///
/// A mesh publishes the same SSID from several access points and joining it
/// is joining the network, so the picker shows one row: the strongest
/// radio's strength and security classification (a WPA2 radio seen before a
/// stronger WPA3-only one under the same SSID must not yield `wpa-psk`
/// against an SAE-only network), `active` if any radio is the one in use,
/// and `known` if NetworkManager has a saved connection for the name.
/// Sorted strongest-first with the active row above everything, then by
/// SSID, so the order is deterministic for equal strengths.
fn merge_access_points(
    observations: Vec<Observed>,
    known: &HashMap<String, zbus::OwnedObjectPath>,
) -> Vec<AccessPoint> {
    let mut merged: Vec<AccessPoint> = Vec::new();
    for observed in observations {
        let Observed {
            ssid,
            strength,
            security,
            active,
        } = observed;
        match merged.iter_mut().find(|row| row.ssid == ssid) {
            Some(row) => {
                // A tie keeps the strongest classification rather than the
                // first-seen: two radios at the same strength advertising
                // different schemes are one network seen through both, and
                // the weaker answer can name a scheme the join cannot use
                // (wpa-psk against a WPA3-only radio sharing the SSID).
                if strength > row.strength
                    || (strength == row.strength
                        && security_rank(security) > security_rank(&row.security))
                {
                    row.security = security.to_owned();
                }
                row.strength = row.strength.max(strength);
                row.active |= active;
            }
            None => merged.push(AccessPoint {
                known: known.contains_key(&ssid),
                ssid,
                strength,
                security: security.to_owned(),
                active,
            }),
        }
    }
    merged.sort_by(|a, b| {
        b.active
            .cmp(&a.active)
            .then(b.strength.cmp(&a.strength))
            .then(a.ssid.cmp(&b.ssid))
    });
    merged
}

/// How strong a security classification is, for choosing between two
/// advertisements of one SSID.
///
/// The order is the one `security_of` reports within a single access
/// point — enterprise over SAE over WPA2 over WPA over WEP, with
/// Enhanced Open below those it would otherwise be mistaken for and
/// open last — extended to a tie between two radios: the classification
/// that asks for the most (a certificate, then a passphrase, then
/// nothing) is the one the join has to satisfy.
fn security_rank(security: &str) -> u8 {
    match security {
        "enterprise" => 6,
        "wpa3" => 5,
        "wpa2" => 4,
        "wpa" => 3,
        "wep" => 2,
        "owe" => 1,
        _ => 0,
    }
}

/// Whether `ssid` may be joined at all.
///
/// Only the empty name is refused, and it is refused as a usage error: a
/// hidden network publishes an empty SSID, the read path already drops
/// those rows, and a caller that sends one back has nothing to join — an
/// `AddAndActivateConnection` named "" would create a nameless connection.
/// Everything else is a legitimate SSID however hostile it looks: spaces,
/// quotes, backslashes and non-ASCII all travel as D-Bus variant bytes /
/// strings (see `new_connection`), never through a shell, so no quoting or
/// escaping is applied on the way out.
fn validate_ssid(ssid: &str) -> Result<(), String> {
    if ssid.is_empty() {
        return Err("no network name given: an SSID is required to join a network".to_owned());
    }
    // An 802.11 SSID is at most 32 octets. The frame layer admits far
    // larger payloads, so a name past the limit reaches NetworkManager
    // only to fail there opaquely; refused here it is a usage error with
    // a sentence. Octets, not characters: a multibyte name hits the wall
    // in bytes, and it is the bytes the radio has room for.
    if ssid.len() > 32 {
        return Err(
            "that network name is longer than 32 bytes, the most an SSID can be".to_owned(),
        );
    }
    Ok(())
}

/// Whether a passphrase is long enough for the scheme it will be used
/// with, before NetworkManager is asked to store one it would refuse:
///
/// - WPA/WPA2/WPA3 PSKs are 8–63 characters (POSIX locale, per
///   802.11-2020), and a shorter one is a secret no WPA network accepts.
/// - WEP keys are 5/13/16/29 ASCII characters or 10/26/32/58 hex digits.
/// - `owe` takes no passphrase, and a passphrase supplied for it is
///   refused at the join, not here; the empty string is its shape.
///
/// An unknown classification (`""`) is the by-name fallback and is joined
/// as `wpa-psk`, so it takes the WPA limits. Returning the rule's answer
/// rather than an error keeps the refusal in `new_connection`'s sentences.
fn passphrase_ok_for(passphrase: &str, security: &str) -> bool {
    match security {
        "wep" => {
            let bytes = passphrase.as_bytes();
            let hex = bytes.iter().all(|b| b.is_ascii_hexdigit());
            [10usize, 26, 32, 58].contains(&bytes.len()) && hex
                || [5usize, 13, 16, 29].contains(&passphrase.chars().count())
                    && passphrase.is_ascii()
        }
        "owe" => passphrase.is_empty(),
        _ => {
            let len = passphrase.chars().count();
            (8..=63).contains(&len)
        }
    }
}

/// Which secret slot a saved profile's key management uses, and which
/// [`passphrase_ok_for`] classification that slot is checked against.
///
/// `wpa-psk` and `sae` both carry their secret under `psk`; WEP's is
/// `wep-key0`. Anything else — enterprise, owe, open, or a scheme this
/// does not know — has no passphrase slot to write a corrected secret
/// into, so the update is refused rather than silently keeping the
/// stored one.
fn secret_slot_for(key_mgmt: &str) -> Option<(&'static str, &'static str)> {
    match key_mgmt {
        "sae" => Some(("psk", "wpa3")),
        "wpa-psk" => Some(("psk", "wpa2")),
        "none" => Some(("wep-key0", "wep")),
        _ => None,
    }
}

/// Map a join failure to the sentence the picker shows.
///
/// NetworkManager's own messages already name the cause ("Secrets were
/// required…", `InvalidArgument` descriptions from `complaint`); what the
/// picker needs beyond them is a stable prefix so a usage error and a bus
/// error read differently, and the daemon's text preserved verbatim when it
/// has one. An empty complaint (a method error with no message) still says
/// something happened rather than showing a blank row.
fn connect_error(message: String) -> String {
    let message = message.trim();
    if message.is_empty() {
        return "failed to join the network".to_owned();
    }
    // Already-mapped sentences (our own errors above) pass through; daemon
    // text is prefixed so the picker can tell "you sent something wrong"
    // from "NetworkManager refused".
    if message.starts_with("no network name")
        || message.starts_with("NetworkManager is not answering")
        || message.starts_with("NetworkManager refused")
        || message.starts_with("there is no wireless device")
        || message.starts_with("failed to join")
    {
        return message.to_owned();
    }
    format!("NetworkManager refused: {message}")
}

/// The connection document `AddAndActivateConnection` takes for a network
/// nobody has joined before.
///
/// Deliberately minimal: an id, the network's name, and how to authenticate.
/// Everything else — DHCP, the route metric, whether to connect automatically
/// — is left for NetworkManager to default, because its defaults are what the
/// rest of the desktop's tools produce and a connection that looks different
/// from the ones nmcli writes is one somebody has to debug later.
///
/// The key management is chosen from what the access point advertised rather
/// than guessed, because getting it wrong is a passphrase that is rejected
/// without ever being tried: WPA3 wants `sae`, WPA and WPA2 want `wpa-psk`,
/// WEP is a different key entirely — `none` with the passphrase as
/// `wep-key0`, which is what "no key management" has meant since 1999 — and
/// Enhanced Open wants `owe` and no secret at all. The classification comes
/// from `security_of`, by way of the snapshot the picker drew its rows from;
/// anything it did not see falls through as `wpa-psk`, which is what the
/// overwhelming majority of networks ask for.
///
/// A **secured network with no passphrase is refused** rather than given a
/// document. The security section is what carries the secret, so leaving it
/// out for a network that advertised one builds an *open* profile under a
/// secured name; `AddAndActivateConnection` stores the connection even when
/// the activation that follows cannot associate, the next read then marks the
/// row `known` from that stored profile, and every later join takes the
/// `ActivateConnection` path instead of asking for the passphrase again — the
/// real join is shadowed for that name until somebody deletes the profile by
/// hand. Refusing here, before anything is sent, leaves NetworkManager with
/// nothing to mis-store.
///
/// A name with **no classification at all and no passphrase is refused for
/// the same reason**: `security` is `None` for a name nobody has scanned —
/// a `viewport msg` join by name — and `Some("")` for a known-open network
/// the scan classified. Joining the first as open stores an open profile
/// under whatever the name actually is, secured or not, with the same
/// shadowing. The two are told apart by the `Option`: `None` has never been
/// seen, so nothing here can say it is open.
fn new_connection<'a>(
    ssid: &'a str,
    passphrase: &'a str,
    security: Option<&str>,
) -> Result<HashMap<&'a str, HashMap<&'a str, zbus::Variant<'a>>>, String> {
    // `None` is a name this compositor has never classified — a by-name
    // join. With no passphrase there is no way to say it is open (see the
    // doc comment), so it is refused before the normalization below loses
    // the distinction. With a passphrase it falls through as `wpa-psk`.
    let unclassified = security.is_none();
    // Normalized for the scheme checks below: `None` is the unclassified
    // by-name fallback, which is joined as `wpa-psk` when a passphrase was
    // supplied — and refused without one, just above. `Some("")` is a
    // classified open network and keeps its shape.
    let security = security.unwrap_or_default();
    // Empty `security` is an open network, and also a name this compositor has
    // no classification for (a network joined by name rather than from a scan
    // row); with a passphrase it is joined as the `wpa-psk` fallback below,
    // and without one it is refused further down — the open case there is
    // only the *known* open network, classified open by a scan read that
    // happened while this compositor was watching. Enhanced Open is
    // classified and wants no secret — the key is exchanged in the
    // association — so it is not a network whose passphrase is missing either.
    // An enterprise network takes a certificate and an identity, never a
    // passphrase: one supplied here is not a secret this scheme can use, so
    // it is refused rather than falling through to the `wpa-psk` document
    // below, which would store a pre-shared-key profile for an 802.1X
    // network that could only ever pick up a wrong passphrase. The picker
    // guards this at the row (it offers no box), but the verb is reachable
    // by name from the CLI — see `docs/ipc.md`.
    if security == "enterprise" && !passphrase.is_empty() {
        return Err(format!(
            "failed to join {ssid:?}: that network needs an enterprise profile; \
             a passphrase cannot join it, set it up with nmcli"
        ));
    }
    // A secured network with a passphrase too short for its scheme is
    // refused before NetworkManager stores a secret no network accepts:
    // a stored profile under a too-short PSK would mark the row `known`
    // and shadow the real join exactly as the passphrase-less one below
    // does. The by-name fallback (`""`) is joined as `wpa-psk`, so it
    // takes the WPA limits; OWE takes none and is exempt.
    if !passphrase.is_empty() && security != "owe" && !passphrase_ok_for(passphrase, security) {
        let what = if security == "wep" {
            "a WEP key must be 5, 13, 16 or 29 characters, or 10, 26, 32 or 58 hex digits"
        } else {
            "a passphrase must be between 8 and 63 characters"
        };
        return Err(format!("failed to join {ssid:?}: {what}"));
    }
    if passphrase.is_empty() && !security.is_empty() && security != "owe" {
        let what = if security == "enterprise" {
            // A passphrase is not what an 802.1X network is missing, so telling
            // somebody to type one sends them to a secret that cannot work.
            "that network needs an enterprise profile; set it up with nmcli"
        } else {
            "a secured network needs its passphrase"
        };
        return Err(format!("failed to join {ssid:?}: {what}"));
    }
    // A name never classified, joined without a passphrase, is refused for
    // the same reason a secured one is: joining it as open would store an
    // open profile under a name that may well be secured, and the stored
    // profile would then shadow the real join (see the doc comment). A
    // classified-open name (`Some("")`) is the only no-passphrase shape
    // that reaches the document below.
    if passphrase.is_empty() && unclassified {
        return Err(format!(
            "failed to join {ssid:?}: that network was never seen, so it is \
             unknown whether it needs a passphrase; open the picker or \
             supply one"
        ));
    }

    let mut connection: HashMap<&str, zbus::Variant> = HashMap::new();
    connection.insert("id", zbus::Variant::from(ssid));
    connection.insert("type", zbus::Variant::from("802-11-wireless"));

    let mut wireless: HashMap<&str, zbus::Variant> = HashMap::new();
    // As bytes, because that is what an SSID is: the string is this
    // compositor's rendering of it and the wire format is the octets.
    wireless.insert("ssid", zbus::Variant::from(ssid.as_bytes().to_vec()));

    let mut document: HashMap<&str, HashMap<&str, zbus::Variant>> = HashMap::new();
    document.insert("connection", connection);
    document.insert("802-11-wireless", wireless);

    // Enhanced Open has no secret to carry, but it does need its section:
    // without one NetworkManager reads the connection as an open network and
    // associates to an access point that will not accept that. Every other
    // scheme below is chosen by the passphrase, and a secure one with no
    // passphrase was refused above, so an empty passphrase here means the
    // profile genuinely has no secret to record.
    if !passphrase.is_empty() || security == "owe" {
        let mut security_section: HashMap<&str, zbus::Variant> = HashMap::new();
        match security {
            // Enhanced Open: encryption with a key exchanged in the
            // association, so there is nothing to record but the scheme.
            "owe" => {
                security_section.insert("key-mgmt", zbus::Variant::from("owe"));
            }
            // A WPA3-only network. `wpa-psk` here would be SAE refused at
            // association — which reads to the user as "wrong passphrase"
            // when the passphrase is right.
            "wpa3" => {
                security_section.insert("key-mgmt", zbus::Variant::from("sae"));
                security_section.insert("psk", zbus::Variant::from(passphrase));
            }
            // WEP predates key management, and NetworkManager spells that
            // `none`; the secret goes under its own key rather than `psk`,
            // with the index saying it is the one in use.
            "wep" => {
                security_section.insert("key-mgmt", zbus::Variant::from("none"));
                security_section.insert("wep-key0", zbus::Variant::from(passphrase));
                security_section.insert("wep-tx-keyidx", zbus::Variant::from(0u32));
            }
            _ => {
                security_section.insert("key-mgmt", zbus::Variant::from("wpa-psk"));
                security_section.insert("psk", zbus::Variant::from(passphrase));
            }
        }
        document.insert("802-11-wireless-security", security_section);
    }
    Ok(document)
}

/// What an access point wants, from the three flag words that say it.
///
/// The order matters and is not the order the constants are numbered in. An
/// access point in a transition mode sets several at once — WPA3 networks
/// advertise SAE alongside PSK so that older radios can still associate, and a
/// WPA2 network with an enterprise profile sets both key management bits — so
/// this reports the strongest thing offered rather than the first bit found.
/// The two a picker acts on are `enterprise` and `owe`, which are the answers
/// that mean a passphrase is the wrong question — one wants a certificate and
/// an identity, the other wants nothing.
pub fn security_of(flags: u32, wpa: u32, rsn: u32) -> &'static str {
    let key_mgmt = wpa | rsn;
    // Enterprise comes first: a transition radio can advertise 802.1X and SAE
    // together, and 802.1X is the answer that means a passphrase is the wrong
    // question rather than merely a different authentication method. The
    // 802.1X suites belong here for the same reason: the identity and the
    // certificate are what they want, not a key.
    if key_mgmt & (KEY_MGMT_802_1X | KEY_MGMT_SUITE_B_192) != 0 {
        return "enterprise";
    }
    if rsn & KEY_MGMT_SAE != 0 {
        return "wpa3";
    }
    if rsn & KEY_MGMT_PSK != 0 {
        return "wpa2";
    }
    if wpa & KEY_MGMT_PSK != 0 {
        return "wpa";
    }
    // Enhanced Open: encrypted, and keyed by nothing at all. It gets the lock
    // of a secured network and none of the questions, which is a distinction
    // the picker acts on — see `network.js` and `new_connection`.
    if key_mgmt & (KEY_MGMT_OWE | KEY_MGMT_OWE_TM) != 0 {
        return "owe";
    }
    // Privacy with nothing else: see the note on the constants above.
    if flags & AP_PRIVACY != 0 && key_mgmt == 0 {
        return "wep";
    }
    // Privacy, or a scheme this does not recognise by name. The network is
    // still encrypted, and `""` would draw it as an open one and join it with
    // no security section at all — an association an access point that set
    // the privacy bit refuses. A classification this does not know is joined
    // by the documented `wpa-psk` fallback, so it reads as the value that
    // asks for the passphrase that join takes.
    if flags & AP_PRIVACY != 0 || key_mgmt != 0 {
        return "wpa2";
    }
    ""
}

/// An `ay` out of a settings document, whichever way zvariant happens to have
/// wrapped it.
///
/// A connection's `ssid` arrives as a variant inside a dictionary, and what is
/// inside that variant is an array of bytes — but a document that came back
/// through another variant (which `GetSettings` does for some keys) is a
/// variant inside a variant. Unwrapping once and trying again is cheaper than
/// caring which.
fn as_bytes(value: &zbus::OwnedVariant) -> Option<Vec<u8>> {
    if let Ok(bytes) = <Vec<u8>>::try_from(value.clone()) {
        return Some(bytes);
    }
    match zbus::Variant::from(value.clone()) {
        zbus::Variant::Variant(inner) => {
            <Vec<u8>>::try_from(zbus::OwnedVariant::try_from(*inner).ok()?).ok()
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead as _;

    /// The strongest thing an access point offers, not the first bit set.
    ///
    /// Every one of these is a real combination: a WPA3 transition network
    /// advertises SAE and PSK together so older radios can still join, and an
    /// enterprise network sets 802.1X in whichever of the two words its
    /// generation uses.
    #[test]
    fn security_reports_the_strongest_scheme_offered() {
        assert_eq!(security_of(0, 0, 0), "", "an open network wants nothing");
        assert_eq!(
            security_of(AP_PRIVACY, 0, 0),
            "wep",
            "privacy with no key management left is the only thing WEP looks like"
        );
        assert_eq!(security_of(AP_PRIVACY, KEY_MGMT_PSK, 0), "wpa");
        assert_eq!(security_of(AP_PRIVACY, 0, KEY_MGMT_PSK), "wpa2");
        assert_eq!(
            security_of(AP_PRIVACY, KEY_MGMT_PSK, KEY_MGMT_PSK | KEY_MGMT_SAE),
            "wpa3",
            "a transition-mode network is WPA3, not the WPA2 it also offers"
        );
        assert_eq!(
            security_of(AP_PRIVACY, 0, KEY_MGMT_802_1X | KEY_MGMT_PSK),
            "enterprise",
            "a passphrase is the wrong question here and the picker must know"
        );
        assert_eq!(
            security_of(AP_PRIVACY, KEY_MGMT_802_1X, KEY_MGMT_SAE | KEY_MGMT_802_1X),
            "enterprise",
            "enterprise still wins when a transition radio also offers SAE"
        );
    }

    /// An encrypted network is never classified as open.
    ///
    /// `""` is what the picker draws without a lock and joins with no security
    /// section at all, so anything that set the privacy bit and named a key
    /// management scheme this does not know has to come back as something
    /// else. Enhanced Open is the case that matters most: it is encrypted, and
    /// it has no passphrase to ask for.
    #[test]
    fn security_never_calls_an_encrypted_network_open() {
        assert_eq!(
            security_of(AP_PRIVACY, 0, KEY_MGMT_OWE),
            "owe",
            "enhanced open is encrypted, and a passphrase is not what it wants"
        );
        assert_eq!(
            security_of(AP_PRIVACY, 0, KEY_MGMT_OWE_TM),
            "owe",
            "the transition-mode bit names the same encryption"
        );
        assert_eq!(
            security_of(AP_PRIVACY, 0, KEY_MGMT_SUITE_B_192),
            "enterprise",
            "suite-b authenticates 802.1X, so a passphrase is the wrong question"
        );
        assert_ne!(
            // A key management bit this classifies no further (the FT and
            // FILS families are real ones), so the row must still be locked.
            security_of(AP_PRIVACY, 0, 0x40000),
            "",
            "an unrecognised scheme is still encrypted, so the row must be locked"
        );
    }

    /// A network nobody has joined before, as NetworkManager is asked to
    /// create it. The three sections are what `nmcli device wifi connect`
    /// produces, the SSID is bytes in both places it appears, and a plain
    /// WPA2-style network asks for `wpa-psk`.
    #[test]
    fn a_new_connection_names_the_network_twice_and_the_secret_once() {
        let document =
            new_connection("kitchen", "correct horse", Some("wpa2")).expect("a wpa2 join");
        assert_eq!(document["connection"]["id"], zbus::Variant::from("kitchen"));
        assert_eq!(
            document["802-11-wireless"]["ssid"],
            zbus::Variant::from(b"kitchen".to_vec())
        );
        assert_eq!(
            document["802-11-wireless-security"]["psk"],
            zbus::Variant::from("correct horse")
        );
        assert_eq!(
            document["802-11-wireless-security"]["key-mgmt"],
            zbus::Variant::from("wpa-psk")
        );
    }

    /// A WPA3-only network wants SAE. `wpa-psk` here is association refused —
    /// which the person joining reads as "wrong passphrase" when theirs is
    /// right, which is worse than not offering the join at all.
    #[test]
    fn a_wpa3_network_is_joined_with_sae() {
        let document =
            new_connection("kitchen", "correct horse", Some("wpa3")).expect("a wpa3 join");
        let security = &document["802-11-wireless-security"];
        assert_eq!(security["key-mgmt"], zbus::Variant::from("sae"));
        assert_eq!(security["psk"], zbus::Variant::from("correct horse"));
    }

    /// Enhanced Open is joined with the scheme named and no secret. The
    /// section has to be there — an absent one is an open connection, which
    /// the access point refuses — and it must not carry a `psk` nobody typed.
    #[test]
    fn an_enhanced_open_network_is_joined_with_owe_and_no_secret() {
        let document = new_connection("library", "", Some("owe")).expect("an enhanced open join");
        let security = &document["802-11-wireless-security"];
        assert_eq!(security["key-mgmt"], zbus::Variant::from("owe"));
        assert!(
            !security.contains_key("psk"),
            "there is no passphrase to record"
        );
    }

    /// And an unknown classification falls through to the common case, which
    /// is what a hidden network joined by name gets too.
    #[test]
    fn an_unclassified_network_is_joined_as_wpa2() {
        let document =
            new_connection("hidden", "correct horse", Some("")).expect("a hidden network join");
        assert_eq!(
            document["802-11-wireless-security"]["key-mgmt"],
            zbus::Variant::from("wpa-psk")
        );
    }

    /// WEP predates key management, and NetworkManager spells that `none`,
    /// with the secret under its own key rather than `psk`.
    #[test]
    fn a_wep_network_takes_the_passphrase_as_a_wep_key() {
        let document = new_connection("ancient", "hunter2hunter", Some("wep")).expect("a wep join");
        let security = &document["802-11-wireless-security"];
        assert_eq!(security["key-mgmt"], zbus::Variant::from("none"));
        assert_eq!(security["wep-key0"], zbus::Variant::from("hunter2hunter"));
        assert_eq!(security["wep-tx-keyidx"], zbus::Variant::from(0u32));
    }

    /// An open network is joined with no security section at all. With one —
    /// even an empty one — NetworkManager asks for a secret that does not
    /// exist and the activation fails with a prompt nothing can answer.
    #[test]
    fn an_open_network_carries_no_security_section() {
        let document = new_connection("cafe", "", Some("")).expect("an open network join");
        assert!(!document.contains_key("802-11-wireless-security"));
    }

    /// A secured network with no passphrase is refused before a document
    /// exists. Handed over anyway it went out with no security section, so
    /// NetworkManager stored an *open* profile under a secured SSID; the next
    /// read then marks that row `known` and every later join activates the
    /// passphrase-less profile instead of asking again (see `new_connection`).
    #[test]
    fn a_secured_network_with_no_passphrase_is_refused() {
        for security in ["wpa", "wpa2", "wpa3", "wep"] {
            let refused = new_connection("kitchen", "", Some(security))
                .expect_err("a secured network must not be persisted without its secret");
            assert!(
                refused.contains("passphrase"),
                "the refusal for {security} names the missing secret: {refused}"
            );
            // Shown as written: the picker's mapping passes our own sentences
            // through rather than crediting NetworkManager with a refusal it
            // was never asked to make.
            assert_eq!(
                connect_error(refused.clone()),
                refused,
                "the picker shows the refusal un-prefixed"
            );
        }
        // Enterprise is refused as well, but not by asking for a passphrase:
        // it wants a certificate and an identity, and a secret typed into the
        // passphrase box cannot work.
        let refused =
            new_connection("corp", "", Some("enterprise")).expect_err("an enterprise network");
        assert!(
            refused.contains("enterprise profile"),
            "the refusal names what the network needs: {refused}"
        );
        assert!(
            !refused.contains("passphrase"),
            "it must not ask for a passphrase it cannot use: {refused}"
        );
    }

    /// An enterprise join carrying a passphrase is refused rather than
    /// falling through to a `wpa-psk` document: the picker never offers a
    /// box for one, but the verb is reachable by name, and a stored
    /// pre-shared-key profile for an 802.1X network could only ever hold
    /// a wrong secret.
    #[test]
    fn an_enterprise_join_with_a_passphrase_is_refused() {
        let refused = new_connection("corp", "correct horse", Some("enterprise"))
            .expect_err("an enterprise network takes no passphrase");
        assert!(
            refused.contains("enterprise profile"),
            "the refusal names what the network needs: {refused}"
        );
        assert!(
            refused.contains("passphrase cannot join"),
            "and says a passphrase is the wrong secret: {refused}"
        );
    }

    /// A name nobody has classified — `None`, a by-name join — with no
    /// passphrase is refused rather than persisted as an open profile,
    /// while a classified-open name (`Some("")`) is joined open. The two
    /// used to share the empty string, so a CLI join stored an open
    /// profile under whatever the name was.
    #[test]
    fn an_unclassified_network_with_no_passphrase_is_refused() {
        let refused = new_connection("mystery", "", None)
            .expect_err("a never-seen network must not be assumed open");
        assert!(
            refused.contains("never seen"),
            "the refusal says why nothing was joined: {refused}"
        );
        let document = new_connection("cafe", "", Some(""))
            .expect("a classified-open network joins with no passphrase");
        assert!(!document.contains_key("802-11-wireless-security"));
    }

    /// Passphrase lengths are the scheme's, checked before NetworkManager
    /// is asked to store a secret no network would accept.
    #[test]
    fn passphrase_lengths_follow_the_scheme() {
        // WPA/WPA2/WPA3: 8–63 characters, multibyte counted as characters.
        assert!(
            !passphrase_ok_for("1234567", "wpa2"),
            "seven is too short for WPA"
        );
        assert!(
            passphrase_ok_for("12345678", "wpa2"),
            "eight is the minimum"
        );
        assert!(passphrase_ok_for(&"a".repeat(63), "wpa3"));
        assert!(!passphrase_ok_for(&"a".repeat(64), "wpa3"));
        assert!(
            passphrase_ok_for("café☕☕☕☕", "wpa2"),
            "eight characters, however wide: {}",
            "café☕☕☕☕".chars().count()
        );
        // WEP: 5/13/16/29 ASCII characters, or 10/26/32/58 hex digits.
        assert!(passphrase_ok_for("abcde", "wep"));
        assert!(passphrase_ok_for("0123456789", "wep"), "ten hex digits");
        assert!(
            !passphrase_ok_for("hunter2", "wep"),
            "seven is no WEP key shape"
        );
        assert!(
            !passphrase_ok_for("012345678", "wep"),
            "nine hex digits is neither shape"
        );
        // And `new_connection` refuses the short one rather than storing it.
        let refused = new_connection("kitchen", "short", Some("wpa2"))
            .expect_err("a sub-8 WPA passphrase must not be stored");
        assert!(
            refused.contains("between 8 and 63"),
            "the refusal names the length: {refused}"
        );
    }

    /// Where a corrected secret for a saved profile goes: the slot the
    /// profile's own key management uses, and nothing for the schemes
    /// that take no passphrase at all.
    #[test]
    fn a_saved_profile_secret_goes_under_its_own_scheme() {
        assert_eq!(secret_slot_for("wpa-psk"), Some(("psk", "wpa2")));
        assert_eq!(secret_slot_for("sae"), Some(("psk", "wpa3")));
        assert_eq!(secret_slot_for("none"), Some(("wep-key0", "wep")));
        for scheme in ["owe", "802.1x", "wpa-eap", ""] {
            assert_eq!(
                secret_slot_for(scheme),
                None,
                "{scheme:?} has no passphrase slot to correct"
            );
        }
    }

    /// An SSID past 32 octets is refused before NetworkManager is asked:
    /// the frame layer admits far larger payloads, and past the limit the
    /// name cannot be joined at all.
    #[test]
    fn an_ssid_longer_than_32_octets_is_refused() {
        assert!(
            validate_ssid(&"a".repeat(32)).is_ok(),
            "thirty-two octets fit"
        );
        let err = validate_ssid(&"a".repeat(33)).expect_err("thirty-three do not");
        assert!(
            err.contains("32 bytes"),
            "the refusal names the limit: {err}"
        );
        // Octets, not characters: eleven CJK characters are thirty-three.
        assert!(
            validate_ssid("日本語ネットワークです").is_err(),
            "bytes, not chars"
        );
    }

    /// Two radios at the same strength advertising different schemes are
    /// one network: the strongest classification wins the tie, so a
    /// WPA3-only radio sharing the SSID is not joined as `wpa-psk`
    /// because NetworkManager happened to list the WPA2 one first.
    #[test]
    fn a_strength_tie_prefers_the_strongest_security() {
        for (first, second) in [("wpa2", "wpa3"), ("wpa3", "wpa2")] {
            let merged = merge_access_points(
                vec![
                    Observed {
                        ssid: "kitchen".into(),
                        strength: 50,
                        security: first,
                        active: false,
                    },
                    Observed {
                        ssid: "kitchen".into(),
                        strength: 50,
                        security: second,
                        active: false,
                    },
                ],
                &HashMap::new(),
            );
            assert_eq!(merged.len(), 1);
            assert_eq!(
                merged[0].security, "wpa3",
                "the tie between {first} and {second} keeps the stronger classification"
            );
        }
        // And enterprise over everything, open last.
        let merged = merge_access_points(
            vec![
                Observed {
                    ssid: "corp".into(),
                    strength: 50,
                    security: "wpa3",
                    active: false,
                },
                Observed {
                    ssid: "corp".into(),
                    strength: 50,
                    security: "enterprise",
                    active: false,
                },
                Observed {
                    ssid: "open".into(),
                    strength: 50,
                    security: "owe",
                    active: false,
                },
                Observed {
                    ssid: "open".into(),
                    strength: 50,
                    security: "",
                    active: false,
                },
            ],
            &HashMap::new(),
        );
        let corp = merged.iter().find(|r| r.ssid == "corp").expect("row");
        assert_eq!(corp.security, "enterprise");
        let open = merged.iter().find(|r| r.ssid == "open").expect("row");
        assert_eq!(open.security, "owe", "enhanced open outranks open on a tie");
    }

    /// SSIDs are bytes on the wire and a string in the connection id, never
    /// a quoted command line: a name with spaces, quotes, a backslash or
    /// non-ASCII must round-trip byte-for-byte, with nothing escaped,
    /// stripped or re-quoted. This is the injection regression test — the
    /// old failure mode would be a formatted `nmcli ... connect "<ssid>"`
    /// where a quote ends the argument; the D-Bus variant has no such
    /// surface, and these names pin that it stays that way.
    #[test]
    fn ssids_with_spaces_quotes_backslashes_and_non_ascii_survive_verbatim() {
        for ssid in [
            "my home wifi",
            " leading and trailing ",
            "say \"hi\"",
            "back\\slash",
            "C:\\path\\to\\net",
            "café ☕",
            "日本語ネットワーク",
            "emoji 🔐 net",
            "\"; rm -rf /; echo \"",
            "$(touch /tmp/pwned)",
        ] {
            let document =
                new_connection(ssid, "correct horse", Some("wpa2")).expect("a wpa2 join");
            assert_eq!(
                document["802-11-wireless"]["ssid"],
                zbus::Variant::from(ssid.as_bytes().to_vec()),
                "ssid bytes for {ssid:?}"
            );
            assert_eq!(
                document["connection"]["id"],
                zbus::Variant::from(ssid),
                "connection id for {ssid:?}"
            );
            // And the bytes decode back to exactly the name that went in,
            // including through JSON (the picker's round-trip back to a
            // `network.connect` request).
            let json = serde_json::to_string(ssid).expect("json");
            assert_eq!(
                serde_json::from_str::<String>(&json).expect("round-trip"),
                ssid
            );
        }
    }

    /// A passphrase with the same characters is a secret, not a command:
    /// it travels as a D-Bus string variant and must not be escaped or
    /// truncated at a quote or backslash.
    #[test]
    fn passphrases_with_special_characters_survive_verbatim() {
        let passphrase = "p@ss \"word\" \\ with spaces ☕";
        let document = new_connection("kitchen", passphrase, Some("wpa2")).expect("a wpa2 join");
        assert_eq!(
            document["802-11-wireless-security"]["psk"],
            zbus::Variant::from(passphrase)
        );
    }

    /// The missing-SSID usage error: joining nothing is refused before
    /// NetworkManager is asked, with a message that names the problem.
    /// (The IPC layer separately refuses a request with no `ssid` field at
    /// all; this is the empty string that field can still carry.)
    #[test]
    fn an_empty_ssid_is_a_usage_error() {
        let err = validate_ssid("").expect_err("empty ssid must be refused");
        assert!(
            err.contains("SSID is required"),
            "usage error names the missing name: {err}"
        );
        // Everything else — even a single space, which is a legal (if odd)
        // SSID — is accepted: validation is emptiness, not politeness.
        for ssid in [" ", "\"", "\\", "café", "a b"] {
            assert!(validate_ssid(ssid).is_ok(), "{ssid:?} must be accepted");
        }
    }

    /// Scan de-duplication: a mesh publishing one SSID from three radios is
    /// one picker row, showing the strongest radio's strength and security
    /// (not the first encountered), active if any radio is in use, and
    /// known if a saved connection exists for the name.
    #[test]
    fn scan_results_deduplicate_by_ssid_keeping_the_strongest_radio() {
        let known: HashMap<String, zbus::OwnedObjectPath> = [(
            "kitchen".to_owned(),
            zbus::OwnedObjectPath::try_from("/org/freedesktop/NetworkManager/Settings/1")
                .expect("path"),
        )]
        .into_iter()
        .collect();
        let merged = merge_access_points(
            vec![
                Observed {
                    ssid: "kitchen".to_owned(),
                    strength: 40,
                    security: "wpa2",
                    active: false,
                },
                Observed {
                    ssid: "kitchen".to_owned(),
                    strength: 85,
                    security: "wpa3",
                    active: false,
                },
                Observed {
                    ssid: "kitchen".to_owned(),
                    strength: 60,
                    security: "wpa2",
                    active: true,
                },
                Observed {
                    ssid: "cafe".to_owned(),
                    strength: 70,
                    security: "",
                    active: false,
                },
            ],
            &known,
        );
        assert_eq!(merged.len(), 2, "one row per SSID: {merged:?}");
        let kitchen = merged
            .iter()
            .find(|row| row.ssid == "kitchen")
            .expect("row");
        assert_eq!(kitchen.strength, 85, "the strongest radio's strength");
        assert_eq!(kitchen.security, "wpa3", "the strongest radio's scheme");
        assert!(kitchen.active, "any radio in use marks the row active");
        assert!(kitchen.known, "a saved connection marks the row known");
        let cafe = merged.iter().find(|row| row.ssid == "cafe").expect("row");
        assert!(!cafe.known && !cafe.active);
    }

    /// Ordering: the active network first regardless of strength, then
    /// strongest-first, SSID as the tiebreak so equal strengths are stable.
    #[test]
    fn merged_rows_sort_active_first_then_strongest() {
        let merged = merge_access_points(
            vec![
                Observed {
                    ssid: "weak".to_owned(),
                    strength: 10,
                    security: "",
                    active: false,
                },
                Observed {
                    ssid: "strong".to_owned(),
                    strength: 95,
                    security: "",
                    active: false,
                },
                Observed {
                    ssid: "current".to_owned(),
                    strength: 30,
                    security: "",
                    active: true,
                },
                Observed {
                    ssid: "also-strong".to_owned(),
                    strength: 95,
                    security: "",
                    active: false,
                },
            ],
            &HashMap::new(),
        );
        let order: Vec<&str> = merged.iter().map(|row| row.ssid.as_str()).collect();
        assert_eq!(order, ["current", "also-strong", "strong", "weak"]);
    }

    /// Distinct SSIDs that differ only in case, whitespace or quoting are
    /// distinct networks: de-duplication is by exact name, never by a
    /// normalised one (a normalising merge would join the wrong network).
    #[test]
    fn similarly_named_ssids_are_not_merged() {
        let merged = merge_access_points(
            vec![
                Observed {
                    ssid: "Kitchen".to_owned(),
                    strength: 50,
                    security: "wpa2",
                    active: false,
                },
                Observed {
                    ssid: "kitchen".to_owned(),
                    strength: 60,
                    security: "wpa2",
                    active: false,
                },
                Observed {
                    ssid: "kitchen ".to_owned(),
                    strength: 70,
                    security: "wpa2",
                    active: false,
                },
            ],
            &HashMap::new(),
        );
        assert_eq!(merged.len(), 3);
    }

    /// Connect error mapping: the daemon's sentence is preserved (prefixed
    /// so the picker can tell a refusal from a usage error), our own
    /// sentences pass through un-prefixed, and an empty complaint still
    /// produces a sentence rather than a blank picker error row.
    #[test]
    fn connect_errors_map_daemon_text_and_own_errors() {
        assert_eq!(
            connect_error("Secrets were required, but not provided".to_owned()),
            "NetworkManager refused: Secrets were required, but not provided"
        );
        assert_eq!(
            connect_error("NetworkManager is not answering".to_owned()),
            "NetworkManager is not answering"
        );
        assert_eq!(
            connect_error("there is no wireless device".to_owned()),
            "there is no wireless device"
        );
        assert_eq!(
            connect_error(
                "no network name given: an SSID is required to join a network".to_owned()
            ),
            "no network name given: an SSID is required to join a network"
        );
        assert_eq!(connect_error(String::new()), "failed to join the network");
        assert_eq!(connect_error("  ".to_owned()), "failed to join the network");
        // Idempotent: mapping an already-mapped error does not stack prefixes.
        assert_eq!(
            connect_error(connect_error("Secrets were required".to_owned())),
            "NetworkManager refused: Secrets were required"
        );
    }

    /// The gate that keeps a NetworkManager property change from reading a
    /// list nobody is looking at must not swallow the verbs somebody sent by
    /// name.
    ///
    /// `watching` starts `false` and only a picker sets it, so gating Connect,
    /// Disconnect and Radio on it along with Refresh made every `viewport msg
    /// network.connect|disconnect|radio` silently do nothing unless a picker
    /// happened to be open — the shell's own buttons worked, and the CLI was
    /// inert with no sign that it had been ignored.
    #[test]
    fn only_the_signal_driven_refresh_waits_for_a_picker() {
        let connect = |passphrase: Option<&str>| Command::Connect {
            ssid: "kitchen".to_owned(),
            passphrase: passphrase.map(str::to_owned),
        };
        assert!(
            Command::Refresh.is_signal_read(),
            "a property change is the read that waits for a picker"
        );
        assert!(
            !connect(None).is_signal_read(),
            "joining a saved network is a request by name"
        );
        assert!(
            !connect(Some("hunter2")).is_signal_read(),
            "so is joining a new one"
        );
        assert!(!Command::Disconnect.is_signal_read());
        assert!(!Command::Radio(None).is_signal_read());
        assert!(!Command::Radio(Some(false)).is_signal_read());
    }

    /// A scan the daemon never reports back must not be "running" forever.
    ///
    /// `LastScan` is the only completion signal this interface offers, and it is
    /// not guaranteed: a driver refuses to scan while associated, a device can
    /// be removed mid-scan, and NetworkManager can come back with a device
    /// whose `LastScan` never advances. The old latch was that number and
    /// nothing else, so an empty picker said "Looking…" until it was closed.
    /// This is the bound, and the moment it is up is the moment the word goes.
    #[test]
    fn a_scan_the_daemon_never_reports_stops_running_at_the_bound() {
        let at = std::time::Instant::now();
        let ask = ScanAsk { last_seen: 41, at };
        assert!(
            scan_running(ask, at + std::time::Duration::from_secs(2), 41),
            "two seconds in, a scan whose number has not moved is the one running"
        );
        assert!(
            !scan_running(ask, at + SCAN_TIMEOUT, 41),
            "the bound is up: the picker has to stop saying Looking…"
        );
        assert!(
            !scan_running(ask, at + std::time::Duration::from_secs(60), 41),
            "and it stays stopped — nothing else moves the latch"
        );
    }

    /// The signal the latch was built on still ends a scan early: waiting out
    /// the bound with `LastScan` already moved would keep "Looking…" over a
    /// scan that has plainly finished.
    #[test]
    fn a_scan_whose_last_scan_moved_has_finished() {
        let at = std::time::Instant::now();
        let ask = ScanAsk { last_seen: 41, at };
        assert!(!scan_running(
            ask,
            at + std::time::Duration::from_secs(1),
            42
        ));
    }

    /// How long the worker may block: the rest of the bound, then nothing.
    ///
    /// It is the wake-up that matters — with no property signal coming, this is
    /// the only thing that makes the worker read again and send the snapshot
    /// that retracts "Looking…".
    #[test]
    fn an_ask_wakes_the_worker_when_its_bound_runs_out() {
        let at = std::time::Instant::now();
        let ask = ScanAsk { last_seen: 41, at };
        assert_eq!(
            ask.left(at + std::time::Duration::from_secs(10)),
            SCAN_TIMEOUT - std::time::Duration::from_secs(10)
        );
        assert_eq!(
            ask.left(at + std::time::Duration::from_secs(45)),
            std::time::Duration::ZERO,
            "past the bound there is nothing left to wait for"
        );
    }

    /// A signal burst is one queued read, and taking that command brings the
    /// coalescing bit back down whether or not anything was watching.
    ///
    /// This is the burst a scan produces — `PropertiesChanged` per access
    /// point, each of which used to put its own `Refresh` behind the previous
    /// one, so a closing picker's `Watch(false)` waited out the whole backlog
    /// while the worker kept reading the radio. Collapsing the burst is only
    /// half of it: the bit left set by a refresh the not-watching arm swallowed
    /// would silence every later signal for the life of the session.
    #[test]
    fn a_signal_burst_queues_one_refresh_and_does_not_go_quiet() {
        let (commands, inbox) = mpsc::channel();
        NETWORK_REFRESH_PENDING.store(false, Ordering::Release);
        note_refresh(&commands);
        note_refresh(&commands);
        note_refresh(&commands);
        assert!(
            matches!(inbox.try_recv(), Ok(Command::Refresh)),
            "the first signal of a burst queues a read"
        );
        assert!(
            inbox.try_recv().is_err(),
            "a scan burst must coalesce into one command, not one per access point"
        );
        assert!(
            NETWORK_REFRESH_PENDING.load(Ordering::Acquire),
            "the burst is coalesced, not dropped"
        );
        // The worker takes the command with no picker up: it reads nothing,
        // and the next signal must still be heard.
        assert!(
            !take_refresh(false),
            "nothing watching means the queued read must not happen"
        );
        assert!(
            !NETWORK_REFRESH_PENDING.load(Ordering::Acquire),
            "taking the command is what brings the bit down"
        );
        note_refresh(&commands);
        assert!(
            matches!(inbox.try_recv(), Ok(Command::Refresh)),
            "a refresh swallowed while nothing watched silenced the next signal"
        );
        // And with the picker up, taking the command is the read.
        NETWORK_REFRESH_PENDING.store(false, Ordering::Release);
        note_refresh(&commands);
        assert!(matches!(inbox.try_recv(), Ok(Command::Refresh)));
        assert!(
            take_refresh(true),
            "a picker up means the queued refresh is read"
        );
    }

    /// A message bus of this test's own, killed on drop.
    ///
    /// The manager is reached over D-Bus and nothing here fakes that: the
    /// read path is the thing under test, so it is given a real bus with
    /// either no NetworkManager on it or a stand-in that answers. `dbus-daemon`
    /// is not on every machine the tests run on, so the two tests below skip
    /// loudly where it is missing, the way `tests/global_shortcuts.rs` does.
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
            let stdout = child.stdout.take().expect("piped");
            let mut address = String::new();
            if std::io::BufReader::new(stdout)
                .read_line(&mut address)
                .is_err()
                || address.trim().is_empty()
            {
                let _ = child.kill();
                return None;
            }
            Some(Self {
                child,
                address: address.trim().to_owned(),
            })
        }

        fn connect(&self) -> crate::dbus::sync::Connection {
            crate::dbus::sync::block_on(async {
                crate::dbus::sync::connection::Builder::address(self.address.as_str())
                    .build()
                    .await
                    .expect("connecting to the test bus")
            })
        }
    }

    /// A worker reading the given bus, as the compositor's own would.
    fn worker_on(bus: &Bus) -> Worker {
        let (events, _inbox) = smithay::reexports::calloop::channel::channel();
        Worker::new(bus.connect(), events)
    }

    /// Put `manager` on the bus under NetworkManager's name, where the worker
    /// above will find it. The connection is returned because it *is* the
    /// daemon: dropped, it takes the name and the object with it.
    fn serve(bus: &Bus, manager: StandIn) -> crate::dbus::sync::Connection {
        let server = bus.connect();
        crate::dbus::sync::block_on(async {
            server
                .object_server()
                .at(MANAGER_PATH, manager)
                .await
                .expect("serving the stand-in manager");
            server
                .request_name(NM)
                .await
                .expect("taking NetworkManager's bus name");
        });
        server
    }

    /// A stand-in daemon: the manager's two state properties and an empty
    /// device list, which is all `read` asks a manager for before it starts
    /// on the devices themselves.
    struct StandIn {
        enabled: bool,
        state: u32,
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager")]
    impl StandIn {
        #[zbus(property)]
        fn wireless_enabled(&self) -> bool {
            self.enabled
        }

        #[zbus(property)]
        fn state(&self) -> u32 {
            self.state
        }

        #[zbus(property)]
        fn devices(&self) -> Vec<zbus::OwnedObjectPath> {
            Vec::new()
        }
    }

    /// A daemon that accepts the connection and answers nothing is *not* a
    /// radio that is switched off.
    ///
    /// Every failed read used to be `unwrap_or(false)`/`unwrap_or(0)`, and
    /// `available` was asserted before any read at all, so a wedged
    /// NetworkManager drew as "Wi-Fi is switched off" behind an On switch: an
    /// offer to switch on a radio whose state had never been learned. The
    /// honest answer is the one the picker already has a word for — nobody to
    /// ask.
    #[test]
    fn a_manager_that_does_not_answer_is_not_available() {
        let Some(bus) = Bus::start() else {
            eprintln!("skipped: no dbus-daemon to start a private bus with");
            return;
        };
        // Nothing has taken `org.freedesktop.NetworkManager`, so every read
        // this worker makes fails — the wedged daemon without the wedging.
        let snapshot = worker_on(&bus).read();
        assert!(
            !snapshot.available,
            "a manager that did not answer must not be reported as available: {snapshot:?}"
        );
        assert!(
            !snapshot.enabled,
            "the radio's state was never learned, so it cannot be reported as off"
        );
        assert_eq!(snapshot.state, "", "no state was read, so none is reported");
        assert!(!snapshot.wireless && snapshot.access_points.is_empty());
    }

    /// And a manager that does answer is available, with what it said — the
    /// half that would be broken by simply never setting the flag. Both
    /// answers are checked, because "the radio is off" and "nobody answered"
    /// are the two things this file must not confuse.
    #[test]
    fn a_manager_that_answers_is_available_and_reports_what_it_said() {
        let Some(on) = Bus::start() else {
            eprintln!("skipped: no dbus-daemon to start a private bus with");
            return;
        };
        let _on = serve(
            &on,
            StandIn {
                enabled: true,
                state: STATE_CONNECTED_GLOBAL,
            },
        );
        let snapshot = worker_on(&on).read();
        assert!(snapshot.available, "a manager that answered is available");
        assert!(snapshot.enabled, "`WirelessEnabled` answered true");
        assert_eq!(snapshot.state, "connected", "`State` was read, not assumed");

        // The same daemon answering that the radio is off is still an answer:
        // a picker that showed this as "not running" would be no better than
        // one that showed a wedged daemon as switched off.
        let Some(off) = Bus::start() else {
            eprintln!("skipped: no dbus-daemon to start a private bus with");
            return;
        };
        let _off = serve(
            &off,
            StandIn {
                enabled: false,
                // `NM_DEVICE_STATE`-independent: 20 is `NM_STATE_DISCONNECTED`.
                state: 20,
            },
        );
        let snapshot = worker_on(&off).read();
        assert!(snapshot.available, "answering false is still answering");
        assert!(!snapshot.enabled, "`WirelessEnabled` answered false");
        assert_eq!(snapshot.state, "disconnected");
    }

    #[test]
    fn stream_ended_queues_and_drives_respawn_policy() {
        let (commands, inbox) = mpsc::channel();
        note_feed_ended(&commands);
        let command = inbox.recv().expect("StreamEnded queued");
        assert!(stream_ended(&command));
        assert!(!stream_ended(&Command::Refresh));
        assert!(!stream_ended(&Command::Watch(true)));

        assert!(!worth_a_replacement(&Command::Watch(false)));
        assert!(!worth_a_replacement(&Command::Refresh));
        assert!(!worth_a_replacement(&Command::StreamEnded));
        assert!(worth_a_replacement(&Command::Watch(true)));
        assert!(worth_a_replacement(&Command::Disconnect));
        assert!(worth_a_replacement(&Command::Radio(None)));
        assert!(worth_a_replacement(&Command::Connect {
            ssid: "wifi".to_owned(),
            passphrase: None,
        }));

        // Timeout wording passes through `connect_error` without being
        // mislabelled as a daemon refusal.
        let timeout_err = format!("NetworkManager is not answering within {BUS_TIMEOUT:?}");
        assert_eq!(connect_error(timeout_err.clone()), timeout_err);
    }
}
