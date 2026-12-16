use crate::dbus::sync::ObjectServerExt as _;
// SPDX-License-Identifier: GPL-3.0-or-later
//
// The Bluetooth adapter: what is near it, and pairing with one of them.
//
// BlueZ is the only Bluetooth stack on Linux and it is a bus service, so this
// is a client of it for the reason network.rs is a client of NetworkManager:
// the daemon owns the adapter, the pairing keys and the device database, and a
// compositor that talked to the kernel's sockets directly would be a second
// thing fighting over one radio.
//
// The shape of the interface is the part worth knowing before reading this.
// There is no list of devices anywhere: adapters and devices are objects under
// `/org/bluez`, and the only way to enumerate them is
// `org.freedesktop.DBus.ObjectManager.GetManagedObjects`, which returns the
// whole tree with every interface and every property in one call. That is
// convenient — one round trip rather than four per device, which is what the
// network worker pays — and it is why this file reads a nested map rather than
// building a proxy per object.
//
// A thread of its own with a channel back, like UPower and NetworkManager. The
// reads BlueZ's own signals ask for stop the moment the picker says it has gone
// away — discovery is the radio transmitting, and one left running is a battery
// cost with nothing on screen to account for it. A verb somebody sent by name —
// a power toggle, or one of the device actions, from a picker's button or from
// `viewport msg` with no picker open at all — is still acted on, and reports
// itself in the snapshot that follows it while a picker is up, and in the log
// when none is: a snapshot nobody draws is not a report, and a failure kept
// for one was drawn on the next open as if the open had failed.

use crate::dbus::sync::connection::BuildBlocking as _;
use crate::dbus::sync::proxy::BuildBlocking as _;
use crate::dbus::sync::ProxyExt as _;
use crate::dbus_util::Deadline;
use crate::text::truncate;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use viewport_ipc::event::{BluetoothDevice, BluetoothSnapshot};

/// How long the worker waits for one short bus exchange before giving up.
///
/// The blocking zbus calls take no deadline of their own, so a wedged
/// bluetoothd parked this sole worker thread for the session: the
/// picker-close stop queued behind whatever call had hung, power and device
/// commands queued behind that, and discovery kept transmitting unseen —
/// the failure network.rs already prevented for NetworkManager. Four
/// seconds is the same order as that worker's and long enough for an honest
/// bus. `Pair` and `Connect` are not under this bound: they exchange keys
/// and open profiles, and legitimately take longer than a read, so they
/// get [`LONG_CALL_TIMEOUT`] instead — bounded, never unbounded.
const BUS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

/// How long the worker waits for a pairing or a connect before giving up.
///
/// Longer than [`BUS_TIMEOUT`] because `Pair` and `Connect` are not reads:
/// they wait on the device answering, on key exchange, on BlueZ opening
/// profiles. Still far short of unbounded — a daemon that never answers
/// must not park the worker, with the picker-close stop queuing behind it,
/// forever. The connection's [`CALL_TIMEOUT`] is the backstop that ends the
/// abandoned thread afterwards, which is why it is set above this bound.
const LONG_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// How long zbus lets any one call on the worker's connection run.
///
/// This is what collects a thread [`crate::dbus_util::with_deadline`] walked
/// away from: the worker gives up at its own deadline, but the thread handed
/// the proxy keeps trying until zbus gives up, so without a connection-wide
/// bound a daemon that wedges accumulates one abandoned thread per call.
///
/// It is a backstop and nothing else, so it has to outlast every deadline the
/// worker sets — [`LONG_CALL_TIMEOUT`] is the longest — by enough that the
/// worker's own deadline is always the one that fires first, with the message
/// that names the call. A flat fifteen seconds here was shorter than the
/// pairing deadline, and zbus enforces this on every call on the connection:
/// `Pair` and `Connect` were cut off at fifteen seconds while the worker was
/// still waiting the sixty it had given them, and the long deadline could
/// never be reached. Every pairing that legitimately took longer than a read
/// failed, and the abandoned thread was killed before BlueZ had answered.
const CALL_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(LONG_CALL_TIMEOUT.as_secs() + 5);

/// The bus name, and the two well-known objects under it.
const BLUEZ: &str = "org.bluez";
/// Where the tree hangs, which is the bus's root rather than `/org/bluez`:
/// `GetManagedObjects` is served at `/` and answers for everything below it.
const ROOT: &str = "/";
/// The adapter manager, which is also where the pairing agent is registered.
const AGENT_MANAGER_PATH: &str = "/org/bluez";

/// Where this compositor's pairing agent is served.
///
/// A path of its own under the project's own name, because it is an object
/// this process publishes on the system bus and BlueZ keeps it by path: two
/// programs that chose the same one could not both be registered.
const AGENT_PATH: &str = "/org/viewport/bluetooth/agent";

/// Ceilings on one Bluetooth snapshot: how many device rows it carries, and
/// how much of each string.
///
/// `assemble` copies `Device1` objects out of `GetManagedObjects` into a
/// `bluetooth.update` event that crosses the control socket for the shell to
/// parse and turn into rows, and both the number of objects and the strings on
/// them are things a radio peer can grow: an advertisement flood can fill the
/// tree with thousands of devices, each with an `Alias` or `Icon` as long as
/// BlueZ is willing to pass on. Uncapped, one snapshot is an IPC event that
/// grows without limit. The figures are generous next to real hardware — a
/// Bluetooth name is at most 248 bytes, an address seventeen characters, an
/// icon a short freedesktop name — so an honest device is never cut, and a
/// flooding one cannot outgrow the snapshot.
const MAX_DEVICES: usize = 256;
/// A device's (or the adapter's) `Alias`, in bytes.
const MAX_NAME: usize = 256;
/// A device's `Icon`, in bytes.
const MAX_ICON: usize = 64;
/// A device's `Address`, in bytes.
const MAX_ADDRESS: usize = 32;

/// What the thread sends the compositor.
#[derive(Debug)]
pub enum Message {
    Snapshot(BluetoothSnapshot),
}

/// The half the compositor keeps. The same shape as [`crate::network::Network`]
/// and for the same reasons — see the note on that type.
#[derive(Default)]
pub struct Bluetooth {
    worker: Option<mpsc::Sender<Command>>,
    events: Option<smithay::reexports::calloop::channel::Sender<Message>>,
    /// Whether the worker is meant to be watching, kept here as well as on the
    /// worker thread. A thread that died took its `watching` with it, and a
    /// replacement starts not watching — which is a state that drops every
    /// command the open picker sends. The compositor's own copy is what the
    /// replacement is told from.
    watching: bool,
    /// The pairing state, kept here because it is the one piece of worker
    /// state that must outlive the worker: the `Arc` the served agent object
    /// holds, with BlueZ's bonds in it. A thread that died took its copy of
    /// the pointer with it; handing the replacement this same `Arc` is what
    /// keeps the agent BlueZ calls answering the state the replacement
    /// writes — as it already must within one worker, where a registration
    /// retry reuses the published object rather than publishing a second,
    /// disconnected one that authorizes nothing. Made by the compositor the
    /// first time a pairing action is sent and handed to every worker from
    /// then on, so its being `Some` is also the record that an agent stands:
    /// a replacement is told to re-register it, and the idle refreshes that
    /// keep its bonds current come back with it (see `Worker::run`'s gate).
    /// Never cleared: bonds are re-seeded from BlueZ's own record on the
    /// restore path, so a stale set costs a refusal rather than a wrongful
    /// consent.
    pairing: Option<std::sync::Arc<std::sync::Mutex<SharedPairing>>>,
}

impl Bluetooth {
    /// Where updates go. Called once, when the event loop has a source.
    pub fn attach(&mut self, events: smithay::reexports::calloop::channel::Sender<Message>) {
        self.events = Some(events);
    }

    /// Watch and look for devices, or stop doing both: the picker opening and
    /// closing.
    ///
    /// One call rather than two, because there is no useful state where they
    /// differ: reading the device list without discovering shows only what
    /// BlueZ already remembers, and discovering with nobody watching is a
    /// laptop quietly warming in a bag. Stopping is the half that matters, and
    /// it is why this is a message the shell sends rather than something
    /// inferred here.
    pub fn watch(&mut self, on: bool) {
        self.watching = on;
        if !on && self.worker.is_none() {
            return;
        }
        self.send(Command::Watch(on));
    }

    /// Stop what a picker asked for, because the page that opened it is gone.
    ///
    /// The shell says `bluetooth.scan enabled=false` when its picker closes,
    /// and that is the only thing that ends a scan. A page that crashes,
    /// reloads or is restarted never gets to say anything, so without this the
    /// worker keeps `watching` set: discovery — the radio transmitting — runs
    /// on for a picker that is not on screen, which is the battery cost the
    /// header of this file exists to prevent, and every property BlueZ emits
    /// is answered with a fresh reading of the tree for nobody. The page that
    /// comes back starts with no picker open, so nothing else would ever send
    /// the stop.
    ///
    /// Safe when no picker was open: a worker nobody started is not started
    /// for this, and one already stopped asks BlueZ for the state it is
    /// already in — `set_discovery` returns before the bus is touched.
    pub fn forget_picker(&mut self) {
        self.watch(false);
    }

    /// Switch the adapter on or off; `None` toggles.
    pub fn power(&mut self, enabled: Option<bool>) {
        self.send(Command::Power(enabled));
    }

    /// Do one thing to one device. The verb is checked on the worker, where
    /// the list of what BlueZ will be asked lives.
    ///
    /// The pairing state is made here, on the compositor side, the first
    /// time an action that can pair is sent — this is the only half of
    /// `Bluetooth` that can see a `Pair` coming, and a state made by the
    /// worker would die with it, which is what left a replacement authorizing
    /// nothing. An action that cannot pair (`forget`, `disconnect`, …) does
    /// not make it: a session that never pairs publishes nothing on the bus
    /// and has no agent requests to answer.
    pub fn device(&mut self, address: String, action: String) {
        if self.pairing.is_none() && DeviceAction::parse(&action).is_ok_and(|action| action.pairs())
        {
            self.pairing = Some(std::sync::Arc::new(std::sync::Mutex::new(
                SharedPairing::default(),
            )));
        }
        // The state travels with the command that needs it, so whichever
        // worker thread receives it — the standing one or a replacement —
        // is the one that publishes the agent from it.
        let pairing = self.pairing.clone();
        self.send(Command::Device {
            address,
            action,
            pairing,
        });
    }

    /// Hand a command to the worker, starting it if this is the first one.
    ///
    /// A worker that has gone is replaced rather than kept. [`start`] hands
    /// the receiver to the thread it spawns, so the one way `send` fails is
    /// that the thread has ended — and a thread that ended by panicking is
    /// the panic paths this file had: the pairing state's lock, and the agent
    /// path parsed for publication. Keeping the dead sender made every later
    /// picker action a no-op for the rest of the session — the picker still
    /// opened, onto the snapshot the last close left — which is Bluetooth
    /// support ending with nothing in front of anybody to say so.
    ///
    /// The one command that replacement is not made for is the stop: see
    /// [`worth_a_replacement`]. It is the picker's close, it has nothing to
    /// stop on a worker that has already ended, and the only reason to start
    /// a worker for it would be the pairing agent the replacement restores.
    ///
    /// The replacement is told first what the dead thread knew and it does
    /// not: that a picker is up (a fresh thread is not watching, and a worker
    /// that is not watching drops every `Device` command, which is exactly
    /// the one somebody is waiting on when they tap a row), and that a
    /// pairing agent stands with its bonds (see [`Command::Restore`]). Both
    /// go before the command that found the corpse — and a `Watch(true)`
    /// that found it is the restore itself, needing no second one.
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
        // A replacement is a thread and a system bus connection, and one
        // command has nothing to put in front of either: a `Watch(false)` —
        // the picker closing, or `forget_picker` on behalf of a page that
        // went away — asks a worker to stop a scan, and a worker that has
        // ended is not scanning, holds no picker, and has no connection left
        // to stop anything on. Starting one only to hand it that spent both
        // on a command that acted on nothing, and it did so on every page
        // death after the worker's. `restore` is the other half of the
        // question and is asked first: with a pairing agent standing there
        // is something a replacement *is* needed for, and it answers `Some`
        // for exactly that reason.
        let restore = self.restore(&command);
        if restore.is_none() && !worth_a_replacement(&command) {
            tracing::debug!(
                "bluetooth: the worker had ended; {} has nothing to tell a replacement",
                command.kind()
            );
            return;
        }
        tracing::warn!("bluetooth: the worker had ended; starting another");
        let Some(events) = self.events.clone() else {
            return;
        };
        let worker = start(events);
        // The dead thread's signal pumps are the other casualty: a refresh
        // they coalesced into the process-wide bit (see `REFRESH_PENDING`)
        // was queued to a channel nobody reads, and its bit stays set, so
        // every signal the replacement's pumps see is folded into that
        // phantom and silenced. Bring the bit down before the replacement's
        // pumps start producing — `start` has already spawned them, but
        // their first signal still races the queue below, and a signal that
        // lands before this store queues against the replacement's own
        // channel with the bit set by its own swap, which the restore's
        // read then clears; one that lands after queues normally.
        REFRESH_PENDING.store(false, Ordering::Release);
        if let Some(restore) = restore {
            let _ = worker.send(restore);
        }
        let _ = worker.send(command);
        self.worker = Some(worker);
    }

    /// What a replacement worker must be told before the command that found
    /// its predecessor gone, or `None` when it needs nothing.
    ///
    /// One command carrying both halves — the picker being up and the agent
    /// standing — rather than two, because they are told at the same moment
    /// for the same reason and splitting them would only double the channel
    /// traffic on the path that already failed once. The `command` that
    /// triggered the restart is the second half of the comparison: a `Watch`
    /// is itself the picker half — it sets `watching` and runs the open's
    /// read-and-discover or the close's stop — so replaying it here as well
    /// would run that sequence twice, once from the restore and once from
    /// the command queued right behind it.
    fn restore(&self, command: &Command) -> Option<Command> {
        let pairing = self.pairing.clone();
        let watching_command = matches!(command, Command::Watch(_));
        if pairing.is_some() {
            // The `Arc` itself travels: it is the state the served agent
            // object holds, and the replacement publishing a second,
            // disconnected one would leave BlueZ's calls answering a state
            // nobody writes — the same failure a registration retry inside
            // one worker already has to avoid. The watching half is left to
            // the command when that command is the watch: telling the
            // replacement to open too would run the same read, snapshot and
            // `StartDiscovery` a second time.
            return Some(Command::Restore {
                watching: self.watching && !watching_command,
                pairing,
            });
        }
        if self.watching && !watching_command {
            return Some(Command::Watch(true));
        }
        None
    }
}

enum Command {
    Refresh,
    Watch(bool),
    /// A replacement worker being told what its predecessor knew: that a
    /// picker is up, and that a pairing agent stands with its bonds. Sent
    /// only on the restart path, before the command that found the
    /// predecessor gone, and never from a picker — the shell has no verb
    /// for it. `pairing` is the `Arc` itself rather than a copy of its
    /// contents, for the reason [`Bluetooth::pairing`] gives.
    Restore {
        /// Whether the replacement still has to run the picker half itself:
        /// false when the command that triggered the restart is a `Watch`,
        /// which sets `watching` and does the open or the stop itself.
        watching: bool,
        pairing: Option<std::sync::Arc<std::sync::Mutex<SharedPairing>>>,
    },
    Power(Option<bool>),
    Device {
        address: String,
        action: String,
        /// The pairing state, when an agent stands. Carried on the command
        /// rather than made by the worker, so the standing worker and any
        /// replacement publish the agent from the one `Arc` the compositor
        /// keeps (see [`Bluetooth::device`]).
        pairing: Option<std::sync::Arc<std::sync::Mutex<SharedPairing>>>,
    },
    /// A signal feed ended: the bus connection its stream was reading is
    /// gone, so the worker's connection is dead with it. Sent by the pump
    /// threads when their stream ends or errors — see [`note_feed_ended`].
    StreamEnded,
}

impl Command {
    /// Whether this is the read BlueZ's signal pumps ask the worker for on
    /// its own behalf, and so the one command that waits for a picker.
    ///
    /// A property changing on the daemon is not a reason to read a tree
    /// nobody can see, so a [`Command::Refresh`] that arrives while no picker
    /// is up is dropped — unless a pairing agent is registered, whose copy of
    /// BlueZ's bonds is kept current by that same read (see the worker's run
    /// loop). Nothing else in this enum gets here that way: a power toggle and
    /// a device action are named requests — from a picker's button, or from
    /// `viewport msg bluetooth.power|device`, which has no picker to open — so
    /// they are acted on whether or not anything is watching, and report
    /// themselves in the snapshot that follows them.
    fn is_signal_read(&self) -> bool {
        matches!(self, Command::Refresh)
    }

    /// Whether this is the signal feed's own report that the bus is gone.
    ///
    /// Not a signal read — it is acted on with no picker open, and it is the
    /// only command that is: a stream that ended while no picker is up still
    /// means a dead connection, and leaving the worker in place would strand
    /// the next picker on it. It is the one command the worker has to hear
    /// to know to end, so the gate in [`Worker::run`] checks it ahead of the
    /// refresh it would otherwise drop just like one.
    fn is_stream_end(&self) -> bool {
        matches!(self, Command::StreamEnded)
    }

    /// Whether the worker hears this command with no picker open.
    ///
    /// The picker's own opening and closing, and the requests somebody named:
    /// a power toggle or a device action, from a picker's button or from
    /// `viewport msg` with no picker at all. The one that waits is the read a
    /// BlueZ signal asks for — a property changing on the daemon is not a
    /// reason to read a tree nobody can see.
    ///
    /// A predicate of its own because this half of the gate is about the
    /// command alone: [`Worker::run`] asks it once per command, and the tests
    /// pin which ones it lets through without a bus, a thread, or a picker.
    /// The other half is the worker's own state — whether a picker is open,
    /// and whether a pairing agent is registered whose copy of BlueZ's bonds
    /// that same read keeps current (see [`Self::is_signal_read`]).
    fn heard_while_idle(&self) -> bool {
        !self.is_signal_read() && !self.is_stream_end()
    }

    /// What a log line calls this command.
    ///
    /// Dropping one is not a failure, but a reader looking at a refresh that
    /// did nothing needs to know the worker heard it and refused, which is
    /// what the debug line in [`Worker::run`] says.
    fn kind(&self) -> &'static str {
        match self {
            Self::Refresh => "refresh",
            Self::Watch(_) => "watch",
            Self::Restore { .. } => "restore",
            Self::Power(_) => "power",
            Self::Device { .. } => "device",
            Self::StreamEnded => "stream-ended",
        }
    }
}

/// Whether a refresh is already queued, so a signal burst is one refresh.
///
/// A `PropertiesChanged` arrives once per property per device, and a scan in
/// progress moves `RSSI` on every device in range twice a second, so these two
/// feeds deliver bursts rather than single messages. Each `Refresh` costs a
/// full `GetManagedObjects` — the whole tree, every interface, every property —
/// and the command channel has no bound, so a burst that arrived while the
/// worker was inside the previous read used to buy one read per message. The
/// flag is what keeps the channel from growing one command per signal.
///
/// Cleared by the worker the moment it takes the command, before the read that
/// command meant: a signal that arrives during that read must queue the next
/// one, because it describes a tree the read in flight has not seen. A burst
/// is folded into one read; the last signal of a burst is never lost.
static REFRESH_PENDING: AtomicBool = AtomicBool::new(false);

/// Note a signal, coalescing a burst into one queued refresh.
fn note_refresh(commands: &mpsc::Sender<Command>) {
    if !REFRESH_PENDING.swap(true, Ordering::AcqRel) {
        let _ = commands.send(Command::Refresh);
    }
}

/// A signal feed's stream ended, so the bus connection it was reading is
/// gone.
///
/// Passed to [`crate::dbus_util::pump`] as the feed's-end report. Both feeds
/// share one connection with the worker, so either one ending is that
/// connection ending: the worker acts on it by ending — see
/// [`Command::StreamEnded`] — and the compositor's next command starts
/// another on a fresh connection. Two feeds ending at once queue two of
/// these, which is harmless: the first ends the worker, and the second has
/// nowhere to go.
fn note_feed_ended(commands: &mpsc::Sender<Command>) {
    let _ = commands.send(Command::StreamEnded);
}

/// What an ended signal feed costs the worker: the end of its run.
///
/// A feed ending is the connection ending — both feeds read the worker's own
/// connection — so there is nothing left for the worker to do but stop, and
/// stopping is what makes the compositor's next command start a replacement
/// on a fresh connection ([`Bluetooth::send`]). The alternative was a worker
/// that stayed alive over a dead connection, answering every picker action
/// with the unavailable snapshot and never being replaced, because the send
/// that would have replaced it kept succeeding into a channel nobody was
/// reading any more usefully than before.
///
/// Pure so the decision is tested without a bus: `true` for a feed's end, and
/// `false` for every command a picker or a named request sends, which are
/// the ones the worker goes on answering. [`Worker::run`] acts on it ahead of
/// the not-watching gate, because a feed can end with no picker open — the
/// bus going away while nobody is looking — and that is exactly when the
/// worker has to go.
fn stream_ended(command: &Command) -> bool {
    command.is_stream_end()
}

/// Whether a command that found its worker gone is worth a replacement worker
/// for its own sake.
///
/// Everything the compositor sends by name is something somebody is waiting
/// on — a picker opening, a power toggle, a device action — so a replacement
/// has a reason to exist. The stop does not: `Watch(false)` is the picker
/// closing, or `forget_picker` on behalf of a page that never got to say it,
/// and it asks a worker to end a scan. A worker that has ended is not
/// scanning, so there is nothing behind the command to do and nothing to
/// report; a thread and a system bus connection spent delivering it deliver
/// nothing.
///
/// [`Bluetooth::send`] asks this only after a send to the dead worker failed,
/// and treats a `restore` that is `Some` as reason enough on its own — a
/// standing pairing agent is real work for a replacement, even when the
/// command that found the corpse is the stop.
///
/// Pure, so the decision is pinned without a thread, a bus, or a picker.
fn worth_a_replacement(command: &Command) -> bool {
    !matches!(command, Command::Watch(false))
}

/// The verbs a picker may send for one device, as `bluetooth.device` names
/// them.
///
/// Parsed once rather than matched on at each use: a string from a page is
/// checked against this list and nothing else reaches `org.bluez.Device1`,
/// which has methods a picker has no business calling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceAction {
    Pair,
    Connect,
    Disconnect,
    Trust,
    Untrust,
    Forget,
}

impl DeviceAction {
    fn parse(action: &str) -> Result<Self, String> {
        match action {
            "pair" => Ok(Self::Pair),
            "connect" => Ok(Self::Connect),
            "disconnect" => Ok(Self::Disconnect),
            "trust" => Ok(Self::Trust),
            "untrust" => Ok(Self::Untrust),
            "forget" => Ok(Self::Forget),
            _ => Err(format!("no such action {action:?}")),
        }
    }

    /// Whether this action can make BlueZ ask the agent — `pair`, and
    /// `connect` against a device that is not paired yet, which pairs
    /// first (see [`Self::calls`]).
    ///
    /// The compositor's half of the pairing state is made on the first
    /// action for which this holds (see [`Bluetooth::device`]): whether the
    /// device turns out to need the pairing is the worker's to read off the
    /// device itself, and making an unused state costs nothing, while
    /// discovering the need on the worker would recreate the state where a
    /// restart loses it.
    fn pairs(self) -> bool {
        matches!(self, Self::Pair | Self::Connect)
    }

    /// What BlueZ is asked, in order, for this verb against a device that
    /// is or is not already paired.
    ///
    /// `connect` is the compound one, because it is the only one a picker
    /// sends for a row somebody tapped: an unpaired device is paired first,
    /// then trusted so that BlueZ brings it back on its own when it is
    /// switched on again, and then connected. Doing that here rather than
    /// making the shell send three messages keeps the order in one place —
    /// connecting before pairing fails, and trusting after connecting leaves
    /// a headset that has to be paired again tomorrow. `pair` on a device
    /// that is already paired asks for nothing: it is already what was
    /// asked for.
    fn calls(self, paired: bool) -> Vec<DeviceCall> {
        match self {
            Self::Trust => vec![DeviceCall::SetTrusted(true)],
            Self::Untrust => vec![DeviceCall::SetTrusted(false)],
            Self::Forget => vec![DeviceCall::Remove],
            Self::Disconnect => vec![DeviceCall::Disconnect],
            Self::Pair if paired => Vec::new(),
            Self::Pair => vec![DeviceCall::Pair, DeviceCall::Trust],
            Self::Connect if paired => vec![DeviceCall::Connect],
            Self::Connect => {
                vec![DeviceCall::Pair, DeviceCall::Trust, DeviceCall::Connect]
            }
        }
    }
}

/// One thing [`Worker::act`] asks BlueZ to do to the one device the action
/// named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceCall {
    /// `Device1.Pair`, with the pairing agent registered first.
    Pair,
    /// `Trusted=true` straight after a pairing this compositor started, and
    /// only then: this is the bit that lets a headset reconnect by itself,
    /// and a device that was never paired has nothing to be trusted for.
    Trust,
    /// `Device1.Connect`.
    Connect,
    /// `Device1.Disconnect`.
    Disconnect,
    /// `Trusted` set to the given value, as the whole action.
    SetTrusted(bool),
    /// `Adapter1.RemoveDevice` for this device, as the whole action.
    Remove,
}

/// What the pairing agent remembers about the pairing this compositor
/// started most recently.
///
/// Shared between the worker thread, which alone knows the device it is
/// pairing, and the agent object BlueZ calls on the bus thread. `Cancel`
/// arrives with no device attached at all, so without this the agent
/// cannot tell a cancellation for the pairing in flight from one for
/// anything else — and a `RequestAuthorization` for a pairing that was
/// already cancelled would be answered as if somebody had still chosen it.
#[derive(Debug, Default)]
struct SharedPairing {
    /// The device being paired, by its object path, and whether BlueZ is
    /// still waiting on an answer for it. `None` when no pairing this
    /// compositor started is in flight.
    pending: Option<zbus::OwnedObjectPath>,
    /// The device whose pairing BlueZ cancelled, until the worker has
    /// charged that cancellation to the pairing it ends. The worker reads
    /// it when `Pair` returns: a cancelled pairing must not be trusted or
    /// connected as if it had succeeded.
    cancelled: Option<zbus::OwnedObjectPath>,
    /// The devices BlueZ holds a bond for, by object path.
    ///
    /// A device that asks to use a profile — audio, input, a serial port —
    /// is not always the one being paired: it is usually a device that was
    /// paired earlier, and often in an earlier session. The consent behind
    /// that request is the pairing that created the bond, and BlueZ's own
    /// device database is the record of it, so the worker copies the list
    /// here on every read. Remembering only the pairing in flight refused
    /// every device that had been paired for longer than the `Pair` call,
    /// which BlueZ reads as a denial and drops the profile for.
    bonded: HashSet<zbus::OwnedObjectPath>,
}

impl SharedPairing {
    /// BlueZ asked whether this device may pair. Only the device this
    /// compositor started pairing is answered yes, and only while that
    /// pairing is still live: anything else — another device, or this one
    /// after a cancellation — is refused rather than consented to sight
    /// unseen.
    fn authorize(&self, device: &zbus::OwnedObjectPath) -> bool {
        self.pending.as_ref() == Some(device)
    }

    /// BlueZ asked whether this device may use a profile it is connecting —
    /// the audio sink, the HID host, a serial port.
    ///
    /// Answered yes for the pairing in flight, whose consent is the picker,
    /// and for anything BlueZ holds a bond for, whose consent is the
    /// pairing that made the bond. Only a device in neither is refused: an
    /// agent that authorizes any connection request authorizes a stranger
    /// that never paired at all.
    fn authorize_service(&self, device: &zbus::OwnedObjectPath) -> bool {
        self.authorize(device) || self.bonded.contains(device)
    }

    /// Record a bond for `device`, so a service request that arrives before
    /// the next read of BlueZ's devices is answered for it.
    ///
    /// A `Pair` that returns is a device that now has a link key, and the
    /// `Trust`/`Connect` that follow in the same action can be what makes
    /// BlueZ ask this agent — the wait for a fresh `GetManagedObjects` is a
    /// window in which the answer would still be "never paired".
    fn bond(&mut self, device: &zbus::OwnedObjectPath) {
        self.bonded.insert(device.clone());
    }

    /// Replace what is known to be bonded with a fresh read of BlueZ's
    /// devices, so a bond that was forgotten, unpaired or removed is no
    /// longer authorized here either.
    fn replace_bonded(&mut self, bonded: HashSet<zbus::OwnedObjectPath>) {
        self.bonded = bonded;
    }

    /// BlueZ abandoned the pairing. Recorded by device so the worker can
    /// tell a cancellation of the pairing it started from one for some
    /// other pairing entirely, which must not end this one.
    fn cancel(&mut self) {
        if let Some(device) = self.pending.take() {
            self.cancelled = Some(device);
        }
    }

    /// Whether the pairing of `path` was cancelled while it was in flight.
    fn was_cancelled(&self, path: &zbus::OwnedObjectPath) -> bool {
        self.cancelled.as_ref() == Some(path)
    }
}

/// The agent BlueZ asks when a pairing needs a human.
///
/// Pairing does not work without one. `Device1.Pair` looks up the agent
/// belonging to the connection that called it and fails outright when there is
/// none, which is why `bluetoothctl` makes you type `agent on` before anything
/// will pair — and why an applet that skips this looks like a pairing that is
/// always refused.
///
/// Registered with the `NoInputNoOutput` capability, which is the honest
/// description of a compositor: there is no dialog here to display a six-digit
/// code in and nothing to type one on. It is also what makes the pairing
/// mode every headset, mouse and speaker uses — "just works" — go through
/// without a prompt. A device that insists on a displayed code cannot pair
/// this way, and BlueZ says so rather than hanging.
///
/// **Not the default agent.** `RequestDefaultAgent` would make this the
/// session's answer to *incoming* pairing requests as well, and auto-accepting
/// those is how a stranger on a train pairs with your laptop. Registered
/// without it, BlueZ uses this agent only for the pairings this process
/// started — which are exactly the ones somebody chose in the picker — and
/// leaves whatever else the session runs to answer for the rest.
struct PairingAgent(std::sync::Arc<std::sync::Mutex<SharedPairing>>);

#[zbus::interface(name = "org.bluez.Agent1")]
impl PairingAgent {
    /// BlueZ is done with the agent. Nothing to release: this object has no
    /// state of its own, and unregistering is the worker's business.
    fn release(&self) {}

    /// A device with no display asked to be allowed to pair. Accepted by
    /// returning — but only for the pairing this compositor started, which
    /// is the consent: the picker is where somebody chose it. Any other
    /// pairing, and this device's once BlueZ has cancelled it, is refused
    /// rather than waved through: an agent that says yes to everything is
    /// a pairing prompt that never shows.
    fn request_authorization(&self, device: zbus::OwnedObjectPath) -> Result<(), zbus::fdo::Error> {
        if crate::dbus_util::lock_unpoisoned(&self.0).authorize(&device) {
            Ok(())
        } else {
            Err(zbus::fdo::Error::Failed(
                "pairing was not requested".to_owned(),
            ))
        }
    }

    /// A paired device asked to use a profile — audio, input, a serial port.
    ///
    /// The consent is the pairing, not this call: BlueZ asks only for a
    /// device it does not treat as trusted (`adapter.c`'s auth queue
    /// short-circuits a trusted one), and a device it asks about is one it
    /// already holds a link key for — usually paired in an earlier session
    /// than the one this agent is running in. Answering `Failed` here is
    /// what BlueZ reads as a denial, which drops the profile, so a headset
    /// that has been paired for months would never get its audio back.
    /// Only a device that is neither being paired nor bonded is refused:
    /// any other device asking for a profile is a stranger.
    fn authorize_service(
        &self,
        device: zbus::OwnedObjectPath,
        _uuid: String,
    ) -> Result<(), zbus::fdo::Error> {
        if crate::dbus_util::lock_unpoisoned(&self.0).authorize_service(&device) {
            Ok(())
        } else {
            Err(zbus::fdo::Error::Failed("device is not paired".to_owned()))
        }
    }

    /// The pairing was abandoned from the other end. Recorded against the
    /// device it was for, so the worker does not go on to trust and connect
    /// a pairing that never happened.
    fn cancel(&self) {
        crate::dbus_util::lock_unpoisoned(&self.0).cancel();
    }
}

fn start(events: smithay::reexports::calloop::channel::Sender<Message>) -> mpsc::Sender<Command> {
    let (commands, inbox) = mpsc::channel();
    // A feed that ends while a stale `Refresh` is still queued would leave
    // the coalescing bit set for the replacement worker, silencing its first
    // signals. Cleared when the worker starts, so the new worker's bit is
    // its own — the same hygiene `run` does for a dropped refresh.
    REFRESH_PENDING.store(false, Ordering::Release);

    // Connecting happens here and not on the thread that called `start`, for
    // the reason network.rs gives: the caller is the compositor's event loop,
    // and a round trip to a wedged bus daemon must not stall a frame. A
    // machine with no bus at all is reported through the events channel, as
    // an empty snapshot with `available` false — so the picker says there is
    // nobody to ask rather than drawing an empty list that reads as "no
    // devices".
    let (worker_events, worker_commands) = (events.clone(), commands.clone());
    let spawned = std::thread::Builder::new()
        .name("bluetooth".to_owned())
        .spawn(move || {
            // Under a deadline like everything else here. A daemon that
            // accepts the socket and never answers `Hello` would otherwise
            // leave this thread stuck before it reached its first command,
            // with nothing in the log to say so. `method_timeout` is the
            // other half: it bounds every call made afterwards, so a thread
            // abandoned by the deadline below ends by itself instead of
            // leaking one per wedged read.
            let connection =
                match crate::dbus_util::with_deadline(BUS_TIMEOUT, "bluetooth-connect", || {
                    crate::dbus::sync::connection::Builder::system()
                        .method_timeout(CALL_TIMEOUT)
                        .build_blocking()
                }) {
                    Deadline::Answered(Ok(connection)) => connection,
                    Deadline::Answered(Err(e)) => {
                        tracing::warn!("bluetooth: BlueZ is unavailable: {e:#}");
                        let _ = worker_events.send(Message::Snapshot(BluetoothSnapshot::default()));
                        return;
                    }
                    Deadline::Expired => {
                        tracing::warn!(
                            "bluetooth: the system bus did not answer within {BUS_TIMEOUT:?}"
                        );
                        let _ = worker_events.send(Message::Snapshot(BluetoothSnapshot::default()));
                        return;
                    }
                    // Not the bus's failure: no thread could be made to ask.
                    Deadline::Unspawned(error) => {
                        tracing::warn!(
                        "bluetooth: the system bus could not be asked: no deadline thread: {error}"
                    );
                        let _ = worker_events.send(Message::Snapshot(BluetoothSnapshot::default()));
                        return;
                    }
                };

            // Two rules rather than one. A property that changed — a device
            // that connected, an adapter that was powered on — arrives as
            // `PropertiesChanged`, but a device that has only just been
            // *seen* is a new object, and a new object is announced on the
            // object manager instead. A picker subscribed to only the first
            // would show the devices that were already known and never grow a
            // row for the one somebody just switched on, which is the one
            // they are waiting for.
            //
            // Both report their end the same way: a feed ending is this
            // connection ending, and the worker ends with it, so the
            // compositor's next command starts another on a fresh connection
            // rather than answering the picker from a dead bus for the rest
            // of the session. A feed that could not be set up in the first
            // place is the same fact from the other end — logged, and the
            // other feed and the worker go on without it.
            if let Err(e) = crate::dbus_util::pump(
                connection.clone(),
                worker_commands.clone(),
                "bluetooth-signals",
                format!(
                    "type='signal',interface='org.freedesktop.DBus.Properties',sender='{BLUEZ}'"
                ),
                |_, commands| note_refresh(commands),
                note_feed_ended,
            ) {
                tracing::warn!("bluetooth: could not follow BlueZ's properties: {e:#}");
            }
            if let Err(e) = crate::dbus_util::pump(
                connection.clone(),
                worker_commands.clone(),
                "bluetooth-signals",
                format!(
                    "type='signal',interface='org.freedesktop.DBus.ObjectManager',sender='{BLUEZ}'"
                ),
                |_, commands| note_refresh(commands),
                note_feed_ended,
            ) {
                tracing::warn!("bluetooth: could not follow BlueZ's objects: {e:#}");
            }

            Worker::new(connection, worker_events).run(&inbox);
        });

    if spawned.is_err() {
        tracing::warn!("bluetooth: the worker could not start");
        let _ = events.send(Message::Snapshot(BluetoothSnapshot::default()));
    }
    commands
}

/// What a [`Worker::set_discovery`] caller knows about BlueZ's object tree.
///
/// One read of `GetManagedObjects` answers both questions a scan start or stop
/// asks — whether the cached `Discovering` is stale, and which adapter to send
/// `StartDiscovery`/`StopDiscovery` to — so the callers that already read it
/// for a snapshot (the picker's open and the replacement's restore) hand over
/// what the read returned. A read that failed or timed out is
/// [`Tree::Unanswered`] and not the same thing as [`Tree::Unread`]: the former
/// already spent [`BUS_TIMEOUT`] on a daemon that gave no tree, and reading it
/// again through `Worker::adapter` was a second deadline for the same silence;
/// the latter is the picker's close, which has read nothing and lets
/// `set_discovery` read once if it needs the adapter.
enum Tree<'a> {
    /// The tree the caller just read.
    Known(&'a Objects),
    /// The caller's read did not answer — refused, timed out, or no BlueZ.
    /// There is no tree, and no point in reading one again for this action.
    Unanswered,
    /// The caller has not read anything; `set_discovery` may read for the
    /// adapter.
    Unread,
}

impl<'a> Tree<'a> {
    /// What a caller that has just read the tree hands over: the tree when
    /// the read answered, [`Tree::Unanswered`] when it did not — the two must
    /// not collapse into one `None`, because one is a tree without an adapter
    /// and the other is a bus that already did not answer.
    fn of(objects: Option<&'a Objects>) -> Self {
        match objects {
            Some(objects) => Tree::Known(objects),
            None => Tree::Unanswered,
        }
    }
}

struct Worker {
    connection: crate::dbus::sync::Connection,
    events: smithay::reexports::calloop::channel::Sender<Message>,
    last: BluetoothSnapshot,
    /// Whether a picker is up. While it is not, a signal is still received —
    /// the match rules stay — and the refresh it asks for is dropped; a
    /// command somebody sent by name is still acted on, and reports itself in
    /// the snapshot that follows it.
    watching: bool,
    /// Whether this compositor started the discovery that is running. Only
    /// what it started does it stop: another program's scan is not this
    /// picker's to end, and BlueZ counts discovery per client anyway.
    ///
    /// Checked against the adapter's own `Discovering` before it is relied
    /// on — see [`Worker::set_discovery`] — because a stop can leave it set
    /// with nothing behind it.
    discovering: bool,
    /// The BlueZ daemon that accepted the pairing agent, as the unique bus
    /// name it held at the time. `None` means no registration stands — never
    /// offered, refused by BlueZ, or taken down with the daemon that took it —
    /// and the next pairing offers the agent again. Attempted on the first
    /// pairing rather than at startup, so a session that never opens the
    /// picker never publishes an object on the system bus.
    agent: Option<zbus::names::OwnedUniqueName>,
    /// The pairing the agent answers for, shared with the agent object
    /// BlueZ calls. Published by [`Worker::register_agent`] the first time a
    /// pairing is actually started, and kept afterwards: the served object
    /// holds this exact `Arc`, so a registration retry must reuse it rather
    /// than publish a second, disconnected one that authorizes nothing.
    ///
    /// Normally the compositor's `Arc`, adopted from the command that
    /// pairs (see [`Command::Device`]) or from a restore; made here only
    /// when a pairing arrives on a worker that has none.
    pairing: Option<std::sync::Arc<std::sync::Mutex<SharedPairing>>>,
    /// Whether `pairing`'s agent object has been served on this worker's
    /// connection. Kept apart from `pairing` itself because the two
    /// outlive different things: the state is the compositor's and survives
    /// a restart, while the served object dies with the connection that
    /// published it. A retry after a refused `RegisterAgent` must
    /// re-register the already-served object rather than publish it again —
    /// zbus refuses a second object at one path — while a replacement
    /// worker must publish the adopted state on its own connection, which
    /// is the `pairing.is_some() && !published` case.
    published: bool,
    error: Option<String>,
}

impl Worker {
    fn new(
        connection: crate::dbus::sync::Connection,
        events: smithay::reexports::calloop::channel::Sender<Message>,
    ) -> Self {
        Self {
            connection,
            events,
            last: BluetoothSnapshot::default(),
            watching: false,
            discovering: false,
            agent: None,
            pairing: None,
            published: false,
            error: None,
        }
    }

    fn run(mut self, inbox: &mpsc::Receiver<Command>) {
        while let Ok(command) = inbox.recv() {
            // The stream that fed this worker has ended: the connection it
            // was reading is gone, so there is nothing left to answer with.
            // Checked ahead of the gate below, which would drop it like a
            // refresh with no picker open — and a feed can end while nobody
            // is looking, which is exactly when the worker has to go, or the
            // picker that opens next strands on a dead connection.
            //
            // The unavailable snapshot goes out first, so a picker that is
            // open hears "no radio" rather than keeping the stale list it
            // had — the same default the no-bus case sends. Ending the run
            // then drops the receiver, which is what makes the compositor's
            // next command start a replacement on a fresh connection (see
            // [`Bluetooth::send`]).
            if stream_ended(&command) {
                tracing::warn!(
                    "bluetooth: the bus connection is gone; the next request restarts the worker"
                );
                self.error = None;
                self.publish(BluetoothSnapshot::default());
                return;
            }
            // The gate the whole worker is behind: with no picker open only
            // the picker's own verbs, and the requests somebody sent by name,
            // are heard — see [`Command::heard_while_idle`]. Said out loud
            // rather than dropped in silence: a refresh that reached a worker
            // with no picker behind it looks like a dead button, and the debug
            // line is the only trace of why.
            //
            // A registered agent is the one exception. Reading the tree is
            // both the picker's snapshot and the agent's copy of what BlueZ
            // holds a bond for, and the agent answers with no picker open: a
            // headset that was paired yesterday reconnects when it is
            // switched on, which is exactly when nobody has the picker in
            // front of them. So the read goes on for as long as there is an
            // agent, and the snapshot is only sent while somebody is looking
            // at it — see `publish`.
            //
            // A restore is heard the same way, and for the same reason: it
            // is what stands the agent up on a replacement worker, and
            // gating it on the picker being up would leave the replacement
            // agentless in exactly the idle case it exists for.
            //
            // The coalescing bit comes back down here as well as in the
            // `Refresh` arm below: a signal dropped while no picker is up must
            // not leave it set, or the first signal after the next open would
            // be the last one ever queued.
            if !self.watching
                && self.pairing.is_none()
                && !matches!(command, Command::Restore { .. })
                && !command.heard_while_idle()
            {
                REFRESH_PENDING.store(false, Ordering::Release);
                tracing::debug!("bluetooth: {} dropped, no picker is open", command.kind());
                continue;
            }
            match command {
                Command::Restore { watching, pairing } => {
                    self.restore(watching, pairing);
                }
                Command::Watch(on) => {
                    self.watching = on;
                    if on {
                        // The list BlueZ already has, then the radio: a picker
                        // that showed nothing until discovery found something
                        // would hide the headset that is already paired.
                        //
                        // The snapshot is forgotten first, so the open always
                        // answers. A machine with no BlueZ reads as the
                        // default snapshot — `available` false and no
                        // devices — which is exactly what the last close left
                        // in `last`; a picker opening on a machine like that
                        // would otherwise be told nothing and draw its empty
                        // list as "no devices" rather than "no radio", which
                        // is the difference between waiting for a scan that
                        // cannot find anything and knowing there is nobody to
                        // ask. The network worker does the same with
                        // `known_at` for the same reason.
                        self.last = BluetoothSnapshot::default();
                        // One read for both halves. The tree that draws the
                        // list is the tree `StartDiscovery` needs an adapter
                        // from, so reading it a second time to find that
                        // adapter was a round trip spent re-learning what was
                        // already in hand.
                        let objects = self.objects();
                        let snapshot = self.snapshot(objects.as_ref());
                        self.publish(snapshot);
                        self.error = self
                            .set_discovery(Tree::of(objects.as_ref()), Some(true))
                            .err();
                        // This second read has to happen: the radio is running
                        // now, and `Discovering` — the property the picker
                        // draws as "searching" — changed with it.
                        self.refresh();
                    } else {
                        // The radio first, then the bookkeeping: a picker that
                        // closed must not leave a scan running.
                        // Ignored deliberately: the picker has gone and there
                        // is nowhere left to report a stop that failed.
                        let _ = self.set_discovery(Tree::Unread, Some(false));
                        self.last = BluetoothSnapshot::default();
                        self.error = None;
                    }
                }
                // Before the read itself and after the gate above, so the
                // coalescing bit comes back down even while no picker is open:
                // a signal that lands during the read this queues must buy the
                // next one.
                Command::Refresh => {
                    REFRESH_PENDING.store(false, Ordering::Release);
                    self.refresh();
                }
                Command::Power(enabled) => {
                    let result = self.set_power(enabled);
                    self.conclude("setting the radio", result);
                    self.refresh();
                }
                Command::Device {
                    address,
                    action,
                    pairing,
                } => {
                    // Adopted before the action runs: a pairing this command
                    // starts, on the standing worker or on a replacement,
                    // is answered from the compositor's `Arc`, and the
                    // worker keeps its own handle for the reads between
                    // device actions.
                    if pairing.is_some() {
                        self.pairing = pairing;
                    }
                    let result = self.act(&address, &action);
                    self.conclude(&format!("{action} {address}"), result);
                    self.refresh();
                }
                // Handled ahead of the gate and the match, in
                // `stream_ended`: a feed's end ends the run there, so this
                // arm is the exhaustiveness the match needs, not a second
                // place that decides it.
                Command::StreamEnded => {}
            }
        }
    }

    /// Stand this replacement worker up with what its predecessor knew.
    ///
    /// The pairing state is taken over and the agent offered again — the
    /// predecessor's registration died with its connection, exactly as a
    /// restarted bluetoothd's does, and [`Self::register_agent`] already
    /// re-offers a registration it cannot show standing. Bonds are seeded
    /// from BlueZ's own record before the object is published, the same
    /// seeding `register_agent` does for a fresh state, so a bonded device
    /// is authorized from the first request rather than the first refresh.
    ///
    /// A picker that is up gets its discovery back: the predecessor's scan
    /// was counting this process as a discoverer, and the replacement
    /// starting one is what `Watch(true)` would have done. `set_discovery`
    /// reconciles the cache against the adapter's `Discovering` before
    /// believing it, so a scan BlueZ kept is not started twice over — it
    /// issues `StartDiscovery` only when nothing is running.
    fn restore(
        &mut self,
        watching: bool,
        pairing: Option<std::sync::Arc<std::sync::Mutex<SharedPairing>>>,
    ) {
        self.watching = watching;
        if let Some(pairing) = pairing {
            self.pairing = Some(pairing);
            self.register_agent();
        }
        if watching {
            self.last = BluetoothSnapshot::default();
            let objects = self.objects();
            let snapshot = self.snapshot(objects.as_ref());
            self.publish(snapshot);
            self.error = self
                .set_discovery(Tree::of(objects.as_ref()), Some(true))
                .err();
            self.refresh();
        }
    }

    /// Read everything and send it, if it is not what was sent last.
    fn refresh(&mut self) {
        let snapshot = self.read();
        self.publish(snapshot);
    }

    /// Take a named command's outcome, and keep its failure only for a picker
    /// that is there to draw it.
    ///
    /// A power toggle and a device action are acted on with no picker open —
    /// that is what `viewport msg bluetooth.power|device` is for — and the
    /// snapshot such a command would be reported in is dropped by
    /// [`Self::publish`] while nobody is watching, which is right: there is
    /// no list on screen to redraw. What was wrong was the other half of that
    /// drop: the failure stayed in `self.error`, and the next picker open read
    /// it before it had asked BlueZ anything — `snapshot` puts it in the
    /// snapshot the open sends — so an action from an hour ago was drawn as
    /// the open's own failure, over the state of the radio in front of
    /// somebody. An idle command's failure has the log, and it is said here so
    /// that neither half is silent; a failure with a picker up is kept,
    /// because the snapshot that follows is drawn for somebody who did ask.
    ///
    /// `what` names the request in the log line, in the words the picker
    /// would have used: a verb and an address, or the radio.
    fn conclude(&mut self, what: &str, result: Result<(), String>) {
        self.error = result.err();
        if let Some(e) = self.error.as_ref() {
            tracing::info!("bluetooth: {what} failed: {e}");
        }
        if !self.watching {
            // Nobody is looking, so it is not kept: see above.
            self.error = None;
        }
    }

    /// Wake the shell, unless the snapshot is the one it was already sent.
    ///
    /// Split from [`Self::refresh`] so that refresh is the read and this is
    /// the decision: a property BlueZ repeats, or a signal for an object that
    /// did not change, must not wake the shell at all — a picker that redrew
    /// twice a second under a moving signal would reorder itself under
    /// somebody's hand.
    ///
    /// The snapshot is passed in rather than read here so that a caller that
    /// already has a tree — the picker's open, which reads one for the list it
    /// draws and the adapter it starts discovery on — assembles it once and
    /// hands it over. `None` is a read that failed — there is no BlueZ
    /// answering — which is a snapshot of its own: `available` false and
    /// whatever the last failure was.
    ///
    /// Nothing is sent with no picker open. The read behind the snapshot has
    /// already brought the agent's copy of BlueZ's bonds up to date, which is
    /// the half that matters then: there is nobody to send a snapshot to, and
    /// keeping `last` is pointless because opening a picker starts from the
    /// default one anyway (see `Command::Watch`).
    fn publish(&mut self, snapshot: BluetoothSnapshot) {
        if !self.watching {
            return;
        }
        if snapshot == self.last {
            return;
        }
        self.last = snapshot.clone();
        let _ = self.events.send(Message::Snapshot(snapshot));
    }

    /// The tree already read, turned into the two things a picker draws:
    /// [`assemble`], which is the half of reading that has rules in it.
    ///
    /// The one tree reading answers two questions — what the picker draws, and
    /// which devices the agent must authorize a profile for — so the agent's
    /// copy is brought up to date here, off the same `GetManagedObjects`, and
    /// the two cannot disagree. `None` is a bus that did not answer: there is
    /// nothing to hand the agent, and [`assemble`] makes the snapshot that
    /// says why.
    fn snapshot(&self, objects: Option<&Objects>) -> BluetoothSnapshot {
        if let Some(objects) = objects {
            self.sync_bonded(objects);
        }
        assemble(objects, self.error.as_deref())
    }

    /// The whole tree in one call, turned into the two things a picker draws.
    fn read(&self) -> BluetoothSnapshot {
        self.snapshot(self.objects().as_ref())
    }

    /// Hand the agent what BlueZ holds a bond for, so it can answer a device
    /// that asks to use a profile without the picker having opened for that
    /// device in this session.
    ///
    /// A no-op until the agent exists: a session that never pairs publishes
    /// nothing on the bus and has no requests to answer.
    fn sync_bonded(&self, objects: &Objects) {
        let Some(pairing) = self.pairing.as_ref() else {
            return;
        };
        let bonded = bonded_devices(objects);
        // `lock_unpoisoned`, not `expect`: this runs on the worker thread on
        // every read, and a panic here is the worker-death path the restart
        // in `Bluetooth::send` exists for — the agent side already recovers
        // the poisoned lock (`PairingAgent`), and the worker must not be
        // the one holder that panics on it.
        crate::dbus_util::lock_unpoisoned(pairing).replace_bonded(bonded);
    }

    /// `GetManagedObjects`, which is the only way to enumerate BlueZ.
    ///
    /// Under [`BUS_TIMEOUT`]: a wedged bluetoothd parked the sole worker on
    /// this one call, with the picker-close stop — and discovery left
    /// transmitting unseen — queued behind it. The read runs on a throwaway
    /// thread and gives up, answering `None` exactly as a refused read does:
    /// there is no tree to hand the agent and [`assemble`] makes the
    /// snapshot that says why. The abandoned thread is collected by the
    /// connection's [`CALL_TIMEOUT`].
    fn objects(&self) -> Option<Objects> {
        let connection = self.connection.clone();
        let answered = crate::dbus_util::with_deadline(BUS_TIMEOUT, "bluetooth-read", move || {
            let proxy = crate::dbus::sync::proxy::Builder::new(&connection)
                .destination(BLUEZ.to_owned())
                .path(ROOT.to_owned())
                .interface("org.freedesktop.DBus.ObjectManager".to_owned())
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build_blocking()
                .ok()?;
            proxy.method::<(), Objects>("GetManagedObjects", &()).ok()
        });
        match answered {
            Deadline::Answered(Some(objects)) => Some(objects),
            Deadline::Answered(None) => None,
            Deadline::Expired => {
                tracing::warn!(
                    "bluetooth: GetManagedObjects did not answer within {BUS_TIMEOUT:?}"
                );
                None
            }
            Deadline::Unspawned(error) => {
                tracing::warn!(
                    "bluetooth: GetManagedObjects could not be asked: no deadline thread: {error}"
                );
                None
            }
        }
    }

    /// One short bus exchange under [`BUS_TIMEOUT`], giving up rather than
    /// parking the worker.
    ///
    /// For the calls a picker waits on by the second — a property read or
    /// write, a discovery start or stop, a registration — where an honest
    /// answer is milliseconds and a wedged daemon is no answer at all. The
    /// exchange runs on a throwaway thread; a timeout is reported as the
    /// failure it is, with a word for which call timed out, so the picker
    /// shows that instead of keeping whatever it last drew. The abandoned
    /// thread is collected by the connection's [`CALL_TIMEOUT`], the same
    /// backstop that ends the pairing calls this helper is not used for —
    /// those hold [`LONG_CALL_TIMEOUT`] themselves.
    fn bounded<T: Send + 'static>(
        &self,
        what: &str,
        io: impl FnOnce(crate::dbus::sync::Connection) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let connection = self.connection.clone();
        let what = what.to_owned();
        match crate::dbus_util::with_deadline(BUS_TIMEOUT, "bluetooth-call", move || io(connection))
        {
            Deadline::Answered(result) => result,
            Deadline::Expired => Err(format!(
                "bluetooth: {what} did not answer within {BUS_TIMEOUT:?}"
            )),
            Deadline::Unspawned(error) => Err(format!(
                "bluetooth: {what} could not be asked: no deadline thread: {error}"
            )),
        }
    }

    /// The first adapter's object path, which every adapter call needs.
    fn adapter(&self) -> Option<zbus::OwnedObjectPath> {
        let objects = self.objects()?;
        first_adapter(objects.iter()).map(|(path, _)| path.clone())
    }

    /// The object path of the device with this address, and of the adapter
    /// it was found on.
    ///
    /// By address rather than by path because a path is BlueZ's spelling of an
    /// address — `/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF` — and reconstructing
    /// it would be this compositor guessing at another program's naming
    /// scheme, including which adapter the device was found on. The adapter
    /// a device was found on is the one that must forget it: `RemoveDevice`
    /// sent to any other adapter is refused, or at best forgets a device
    /// that was never on that radio.
    ///
    /// Only a device that names itself counts. `Address` absent reads as
    /// empty, and an empty requested address must not be allowed to match
    /// it: that would route an action meant for nobody to whichever
    /// addressless device the map happened to yield first.
    fn device_path(
        &self,
        address: &str,
    ) -> Option<(zbus::OwnedObjectPath, Option<zbus::OwnedObjectPath>)> {
        find_device(&self.objects()?, address)
    }

    /// Start or stop looking for devices; `None` toggles what is running now.
    ///
    /// `tree` is what the caller knows about the object tree: the picker's
    /// open reads `GetManagedObjects` to draw the list, and the adapter this
    /// goes to is in that same tree, so it hands over what it got with
    /// [`Tree::of`]; the replacement's restore does the same. A caller without
    /// a tree — the close, which has nothing to draw — passes [`Tree::Unread`]
    /// and this reads for the path and the `Discovering` the cached flag is
    /// checked against. Neither a tree handed in nor a read that failed is
    /// read again: the tree already says whether there is an adapter, and the
    /// failed read already spent [`BUS_TIMEOUT`] on a bus that did not answer.
    fn set_discovery(&mut self, tree: Tree<'_>, enabled: Option<bool>) -> Result<(), String> {
        // Only a cache that says it is discovering can be stale, so only that
        // needs the read early when the caller has not made one: the close
        // with nothing cached behind it pays for nothing, a caller that
        // passed a tree pays for nothing, and a caller whose read already
        // failed (`Tree::Unanswered`) does not pay for a second deadline.
        let read = match tree {
            Tree::Unread if self.discovering => self.objects(),
            _ => None,
        };
        // The tree in hand, and whether the adapter lookup below is still
        // allowed to go and read one: only a caller that has not read
        // anything (`Tree::Unread`) and had no read made here for the cache
        // reconciliation (`self.discovering` false) may pay for one. A tree
        // handed in with no adapter, and a read that timed out, are both
        // answers from the bus — asking `self.adapter()` there was a second
        // `GetManagedObjects` for the answer already given.
        let (objects, may_read): (Option<&Objects>, bool) = match tree {
            Tree::Known(objects) => (Some(objects), false),
            Tree::Unanswered => (None, false),
            Tree::Unread => (read.as_ref(), !self.discovering),
        };
        // The cache is reconciled with the adapter before it is believed.
        // Every way it goes stale leaves it saying "discovering" with
        // nothing behind it: a stop that found no adapter to send it to
        // returns Ok without clearing it, a stop BlueZ refused returns Err
        // and clears nothing, and the stop a picker close asks for is
        // ignored on purpose. A cache like that is what made every later
        // open find `wanted` equal to `discovering` and return Ok without
        // ever issuing `StartDiscovery` — the picker stayed empty with no
        // error until the compositor restarted.
        if discovery_stale(self.discovering, Self::discovery_in_progress(objects)) {
            self.discovering = false;
        }
        let wanted = enabled.unwrap_or(!self.discovering);
        if wanted == self.discovering {
            return Ok(());
        }
        // Nothing to stop, and nothing this compositor started: leave the
        // radio alone rather than calling StopDiscovery into an error. A
        // stop reaching this has had its cache cleared by the reconciliation
        // above, so leaving the radio alone cannot leave the picker believing
        // in a scan that is not there.
        let adapter = match objects {
            Some(objects) => first_adapter(objects.iter()).map(|(path, _)| path.clone()),
            None if may_read => self.adapter(),
            None => None,
        };
        let Some(adapter) = adapter else {
            return if wanted {
                Err("there is no Bluetooth adapter".to_owned())
            } else {
                Ok(())
            };
        };
        // Start/stop discovery under the deadline: it is a short call, and
        // the stop is the one a picker close is waiting on — a wedged
        // daemon must not be able to leave the radio transmitting unseen
        // behind it. The adapter path moves into the closure; the cache
        // below is only updated on an answer.
        let method = if wanted {
            "StartDiscovery"
        } else {
            "StopDiscovery"
        };
        let adapter_path = adapter.as_str().to_owned();
        self.bounded(method, move |connection| {
            let proxy = crate::dbus::sync::proxy::Builder::new(&connection)
                .destination(BLUEZ.to_owned())
                .path(adapter_path)
                .interface("org.bluez.Adapter1".to_owned())
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build_blocking()
                .map_err(complaint)?;
            proxy.method::<(), ()>(method, &()).map_err(complaint)
        })?;
        self.discovering = wanted;
        Ok(())
    }

    /// `Discovering` as the adapter reports it, off a tree already read.
    ///
    /// Read rather than remembered, for the reason [`Self::set_power`] reads
    /// `Powered`: a scan ends without anything here hearing about it — the
    /// radio goes away, BlueZ ends it, `rfkill` takes the adapter down — so
    /// `Discovering` is the only answer that says whether the scan
    /// `Worker::discovering` remembers still exists. A tree BlueZ will not
    /// answer and an adapter missing from it both read as nothing running: a
    /// scan cannot outlive the radio it runs on, and believing a scan is
    /// running when it is not is exactly the state that leaves the next
    /// picker open with nothing to show.
    ///
    /// The property comes off the caller's tree rather than a `GetProperties`
    /// of its own: the read `set_discovery` already made to find the adapter
    /// answers this too.
    fn discovery_in_progress(objects: Option<&Objects>) -> bool {
        objects
            .and_then(|objects| first_adapter(objects.iter()))
            .and_then(|(_, interfaces)| interfaces.get("org.bluez.Adapter1"))
            .is_some_and(|adapter| flag(adapter, "Discovering"))
    }

    /// Switch the adapter on or off; `None` toggles.
    fn set_power(&mut self, enabled: Option<bool>) -> Result<(), String> {
        let adapter = self
            .adapter()
            .ok_or_else(|| "there is no Bluetooth adapter".to_owned())?;
        // Read rather than remembered: `rfkill` and another applet both change
        // this without anything here hearing about it first. The read-toggle
        // and the write are one bounded exchange: splitting them across two
        // deadlines would let the toggle answer from a tree the write never
        // saw, and a wedged daemon parks the worker between them anyway.
        //
        // A read that fails is returned, not taken for `false`: reading
        // silence as an unpowered radio made the toggle an unconditional
        // `Powered = true` write, aimed at a daemon that had just failed to
        // answer, and reported as success.
        let adapter_path = adapter.as_str().to_owned();
        let powered = self.bounded("set Powered", move |connection| {
            let proxy = crate::dbus::sync::proxy::Builder::new(&connection)
                .destination(BLUEZ.to_owned())
                .path(adapter_path)
                .interface("org.bluez.Adapter1".to_owned())
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build_blocking()
                .map_err(complaint)?;
            let enabled = match enabled {
                Some(enabled) => enabled,
                None => !proxy.property::<bool>("Powered").map_err(complaint)?,
            };
            proxy.put_property("Powered", enabled).map_err(complaint)?;
            Ok(enabled)
        })?;
        self.discovering = discovering_after_power(self.discovering, powered);
        Ok(())
    }

    /// One verb, against one device.
    ///
    /// The verb is parsed, the device named, and the calls BlueZ is asked
    /// for are then worked through in order — see [`DeviceAction::calls`]
    /// for why `connect` is compound. An unknown verb is refused before
    /// anything is looked up, and a device that is not there any more is
    /// refused before anything is asked of BlueZ: neither reaches the bus.
    fn act(&mut self, address: &str, action: &str) -> Result<(), String> {
        // Named rather than passed through: this is a string from a page, and
        // `org.bluez.Device1` has methods a picker has no business calling.
        let action = DeviceAction::parse(action)?;

        let (path, parent) = self
            .device_path(address)
            .ok_or_else(|| "that device is not there any more".to_owned())?;
        // Everything but a pairing needs to know whether the device is
        // already paired before it can say what to ask; a pairing asks
        // `Paired` off the device itself so that a stale list cannot
        // trick it into connecting first and pairing never. A read that
        // fails is refused rather than read as unpaired: `false` here
        // would expand `connect` into Pair+Trust+Connect — or re-pair an
        // already-paired device — and that compound can fail where a
        // plain `Connect` would have worked. One bounded exchange: the
        // proxy is built on the throwaway thread rather than on this one,
        // so a wedged daemon cannot park the worker building it either.
        let device_path = path.as_str().to_owned();
        let paired = if matches!(action, DeviceAction::Pair | DeviceAction::Connect) {
            self.bounded("read Paired", move |connection| {
                let device = crate::dbus::sync::proxy::Builder::new(&connection)
                    .destination(BLUEZ.to_owned())
                    .path(device_path)
                    .interface("org.bluez.Device1".to_owned())
                    .cache_properties(zbus::proxy::CacheProperties::No)
                    .build_blocking()
                    .map_err(complaint)?;
                device.property::<bool>("Paired").map_err(complaint)
            })?
        } else {
            false
        };

        for call in action.calls(paired) {
            self.call(&path, parent.as_ref(), call)?;
        }
        Ok(())
    }

    /// One call of the ones [`DeviceAction::calls`] laid out.
    ///
    /// A failure in a pairing is fatal to the action — connecting, or
    /// claiming a pairing that BlueZ cancelled, after a refused `Pair`
    /// would be doing the second half of a sentence whose first half
    /// failed. Trusting straight after a successful pairing is the one
    /// exception: it is best-effort, because a headset that paired but
    /// could not be marked trusted still paired, and reporting the whole
    /// action as failed for it would tell somebody to pair again the thing
    /// that just paired.
    fn call(
        &mut self,
        path: &zbus::OwnedObjectPath,
        parent: Option<&zbus::OwnedObjectPath>,
        call: DeviceCall,
    ) -> Result<(), String> {
        match call {
            DeviceCall::Pair => {
                self.register_agent();
                self.begin_pairing(path);
                // Pairing waits on the device and the key exchange, so it
                // gets the long deadline rather than the read deadline —
                // but a deadline it gets: an unanswered `Pair` must not
                // park the worker with the picker-close stop queued behind
                // it. On timeout the pairing concludes as a failure below,
                // which clears the pending record so the agent stops
                // answering for a device BlueZ may still be pairing — the
                // same conclusion a refused `Pair` reaches.
                let device_path = path.as_str().to_owned();
                let connection = self.connection.clone();
                let answered = crate::dbus_util::with_deadline(
                    LONG_CALL_TIMEOUT,
                    "bluetooth-pair",
                    move || {
                        let device = crate::dbus::sync::proxy::Builder::new(&connection)
                            .destination(BLUEZ.to_owned())
                            .path(device_path)
                            .interface("org.bluez.Device1".to_owned())
                            .cache_properties(zbus::proxy::CacheProperties::No)
                            .build_blocking()
                            .map_err(complaint)?;
                        device.method::<(), ()>("Pair", &()).map_err(complaint)
                    },
                );
                let result = match answered {
                    Deadline::Answered(result) => result,
                    Deadline::Expired => Err(format!(
                        "bluetooth: Pair did not answer within {LONG_CALL_TIMEOUT:?}"
                    )),
                    Deadline::Unspawned(error) => Err(format!(
                        "bluetooth: Pair could not be asked: no deadline thread: {error}"
                    )),
                };
                // Whatever BlueZ decided, this pairing is over: the agent
                // must not go on answering for a device whose pairing has
                // concluded, and a cancellation recorded against it is
                // charged here and cleared, so it cannot be charged to the
                // next pairing instead. A pairing that succeeded is a bond,
                // and the agent must know it before the `Trust` and
                // `Connect` this action goes on to ask for: either can be
                // what makes BlueZ ask about a profile.
                let cancelled = self.end_pairing(path, result.is_ok());
                if cancelled && result.is_ok() {
                    tracing::info!("bluetooth: pairing {path} was cancelled");
                }
                // A cancelled pairing is a failed one even when `Pair`
                // itself returned Ok: returning Ok here would let [`Self::act`]
                // go on to trust and connect a device that was never paired,
                // which is the cancelled pairing's whole danger.
                pair_result(result, cancelled)
            }
            DeviceCall::Trust => {
                let device_path = path.as_str().to_owned();
                if let Err(e) = self.bounded("set Trusted", move |connection| {
                    let device = crate::dbus::sync::proxy::Builder::new(&connection)
                        .destination(BLUEZ.to_owned())
                        .path(device_path)
                        .interface("org.bluez.Device1".to_owned())
                        .cache_properties(zbus::proxy::CacheProperties::No)
                        .build_blocking()
                        .map_err(complaint)?;
                    device.put_property("Trusted", true).map_err(complaint)
                }) {
                    tracing::debug!("bluetooth: trusting {path} failed: {e}");
                }
                Ok(())
            }
            DeviceCall::Connect => {
                let device_path = path.as_str().to_owned();
                let connection = self.connection.clone();
                match crate::dbus_util::with_deadline(
                    LONG_CALL_TIMEOUT,
                    "bluetooth-connect-device",
                    move || {
                        let device = crate::dbus::sync::proxy::Builder::new(&connection)
                            .destination(BLUEZ.to_owned())
                            .path(device_path)
                            .interface("org.bluez.Device1".to_owned())
                            .cache_properties(zbus::proxy::CacheProperties::No)
                            .build_blocking()
                            .map_err(complaint)?;
                        device.method::<(), ()>("Connect", &()).map_err(complaint)
                    },
                ) {
                    Deadline::Answered(result) => result,
                    Deadline::Expired => Err(format!(
                        "bluetooth: Connect did not answer within {LONG_CALL_TIMEOUT:?}"
                    )),
                    Deadline::Unspawned(error) => Err(format!(
                        "bluetooth: Connect could not be asked: no deadline thread: {error}"
                    )),
                }
            }
            DeviceCall::Disconnect => {
                let device_path = path.as_str().to_owned();
                self.bounded("Disconnect", move |connection| {
                    let device = crate::dbus::sync::proxy::Builder::new(&connection)
                        .destination(BLUEZ.to_owned())
                        .path(device_path)
                        .interface("org.bluez.Device1".to_owned())
                        .cache_properties(zbus::proxy::CacheProperties::No)
                        .build_blocking()
                        .map_err(complaint)?;
                    device
                        .method::<(), ()>("Disconnect", &())
                        .map_err(complaint)
                })
            }
            DeviceCall::SetTrusted(trusted) => {
                let device_path = path.as_str().to_owned();
                self.bounded("set Trusted", move |connection| {
                    let device = crate::dbus::sync::proxy::Builder::new(&connection)
                        .destination(BLUEZ.to_owned())
                        .path(device_path)
                        .interface("org.bluez.Device1".to_owned())
                        .cache_properties(zbus::proxy::CacheProperties::No)
                        .build_blocking()
                        .map_err(complaint)?;
                    device.put_property("Trusted", trusted).map_err(complaint)
                })
            }
            DeviceCall::Remove => {
                // The adapter the device was found on, not whichever one
                // sorts first: `RemoveDevice` is refused on any other, and
                // the picker may be showing a device from a dongle while
                // the built-in radio is the one a sort would pick.
                let adapter = match parent {
                    Some(parent) => Some(parent.clone()),
                    None => self.adapter(),
                }
                .ok_or_else(|| "there is no Bluetooth adapter".to_owned())?;
                let adapter_path = adapter.as_str().to_owned();
                let device_path = path.as_str().to_owned();
                self.bounded("RemoveDevice", move |connection| {
                    let proxy = crate::dbus::sync::proxy::Builder::new(&connection)
                        .destination(BLUEZ.to_owned())
                        .path(adapter_path)
                        .interface("org.bluez.Adapter1".to_owned())
                        .cache_properties(zbus::proxy::CacheProperties::No)
                        .build_blocking()
                        .map_err(complaint)?;
                    proxy
                        .method::<_, ()>("RemoveDevice", &(device_path.as_str(),))
                        .map_err(complaint)
                })
            }
        }
    }

    /// Publish the pairing agent and tell BlueZ about it, once per BlueZ.
    ///
    /// Failure is logged and not returned: the pairing that follows either
    /// works — some devices need no agent at all — or fails with BlueZ's own
    /// complaint, which is a better thing to put in front of somebody than a
    /// message about agent registration.
    ///
    /// A registration is offered again whenever it cannot be shown to still
    /// stand. Two things end one: a `RegisterAgent` BlueZ refused, which
    /// registered nothing, and a bluetoothd restart, which brings up a daemon
    /// with an empty agent registry. Crediting the attempt instead — the shape
    /// this had — made both permanent: every pairing afterwards went out
    /// without an agent, which BlueZ refuses outright, for the rest of the
    /// session. The daemon a registration was made against is therefore kept
    /// by unique bus name, and `org.bluez` answering to any other name (or to
    /// none) is what says this registration is gone.
    ///
    /// Which daemon that is read after `RegisterAgent` returns, never before
    /// it: the call is itself what starts a BlueZ that was not running. The
    /// name a pre-call read sees on that path is `None`, and a registration
    /// credited to it left the daemon that had just accepted the agent
    /// unrecorded — every later pairing re-offered it and was told
    /// `AlreadyExists` for the path it already had.
    fn register_agent(&mut self) {
        let owner = self.bluez_owner();
        let stands = registration_stands(
            self.agent.as_ref().map(|name| name.as_str()),
            owner.as_ref().map(|name| name.as_str()),
        );
        if stands {
            return;
        }
        if self.agent.take().is_some() {
            tracing::info!(
                "bluetooth: the pairing agent registration no longer stands; offering it again"
            );
        }

        // Parsed once, and refused rather than panicked on. `AGENT_PATH` is a
        // constant this file can see is a path, so the error is unreachable in
        // practice — but a panic here would end the worker thread, and with it
        // Bluetooth support, where the same failure a line below is reported
        // and returned from.
        let path = match zbus::ObjectPath::try_from(AGENT_PATH) {
            Ok(path) => path,
            Err(e) => {
                tracing::warn!("bluetooth: {AGENT_PATH} is not an object path: {e}");
                return;
            }
        };

        // The object is published once and kept: BlueZ calls it by path on
        // this connection and the served interface holds the `Arc` it was
        // given, so a retry after a refused `RegisterAgent` re-registers that
        // same object. Publishing a fresh one would leave the agent BlueZ
        // reaches answering a pairing state the worker never writes to, and
        // every pairing would then be refused as unauthorized.
        //
        // The state is normally the compositor's, adopted from the command
        // that pairs (see `Command::Device`): it is the one copy a worker
        // restart cannot lose. The `None` arm is the first pairing of a
        // session whose worker was started by a watch or a power toggle —
        // a state made here serves that pairing, and the next one arrives
        // with the compositor's.
        //
        // `published` is what separates the two retries this block must not
        // confuse: a registration BlueZ refused (or lost to a restarted
        // daemon) is re-offered below with the object already served, which
        // zbus will not serve twice, while an adopted state on a fresh
        // connection has never been served anywhere and must be — seeded
        // from BlueZ's own record first, because the devices the agent
        // answers for were mostly paired before this session started and a
        // failed read leaves the set empty, which refuses rather than
        // consents, and the refresh that follows fills it in.
        if !self.published {
            let pairing = match self.pairing.clone() {
                Some(pairing) => pairing,
                None => std::sync::Arc::new(std::sync::Mutex::new(SharedPairing::default())),
            };
            if let Some(objects) = self.objects() {
                crate::dbus_util::lock_unpoisoned(&pairing)
                    .replace_bonded(bonded_devices(&objects));
            }
            if let Err(e) = self
                .connection
                .object_server()
                .at_blocking(path.clone().into(), PairingAgent(pairing.clone()))
            {
                tracing::warn!("bluetooth: the pairing agent could not be published: {e}");
                return;
            }
            self.pairing = Some(pairing);
            self.published = true;
        }
        let manager_path = AGENT_MANAGER_PATH.to_owned();
        let agent_path: zbus::ObjectPath<'_> = path.clone();
        let registered = self.bounded("RegisterAgent", move |connection| {
            let manager = crate::dbus::sync::proxy::Builder::new(&connection)
                .destination(BLUEZ.to_owned())
                .path(manager_path)
                .interface("org.bluez.AgentManager1".to_owned())
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build_blocking()
                .map_err(complaint)?;
            // See the note on `PairingAgent` for why this capability, and
            // why `RequestDefaultAgent` is not called after it.
            manager
                .method::<_, ()>("RegisterAgent", &(agent_path, "NoInputNoOutput"))
                .map_err(complaint)
        });
        if let Err(e) = registered {
            // Not credited: BlueZ took nothing, so the next pairing offers the
            // agent again rather than pairing without one forever.
            tracing::warn!("bluetooth: BlueZ refused the pairing agent: {e}");
            return;
        }
        // Credited only after BlueZ accepted it, and to the daemon that
        // answered — read *here*, after the call, rather than reused from the
        // read the standing check made above. `RegisterAgent` is also what
        // D-Bus-activates a BlueZ that was not running: the name read before
        // the call is then `None`, and crediting the registration to it left
        // `self.agent` unset for the daemon that had just accepted the agent.
        // Every pairing afterwards then compared against nothing, offered the
        // agent again, and BlueZ answered `AlreadyExists` for the path it
        // already had — a refusal logged on every pairing, and a round trip
        // spent to learn what this read says for free.
        self.agent = self.bluez_owner();
        if self.agent.is_none() {
            // The registration stands — BlueZ took it — but the daemon cannot
            // be named, so it is left unrecorded: the next pairing offers the
            // agent again rather than trusting a registration it cannot place.
            tracing::warn!(
                "bluetooth: BlueZ took the pairing agent but could not be named; \
                 the next pairing offers it again"
            );
        }
    }

    /// The unique bus name the BlueZ daemon holds right now.
    ///
    /// A well-known name is passed on to whichever daemon takes it, so the
    /// unique name is what tells a restarted bluetoothd from the one a
    /// registration was made against: the agent registry lives in the daemon,
    /// and a new one starts with none.
    fn bluez_owner(&self) -> Option<zbus::names::OwnedUniqueName> {
        let connection = self.connection.clone();
        let answered = crate::dbus_util::with_deadline(BUS_TIMEOUT, "bluetooth-owner", move || {
            let bus = crate::dbus::sync::bus_proxy(&connection).ok()?;
            crate::dbus::sync::DBusProxyExt::get_name_owner(
                &bus,
                BLUEZ.try_into().expect("a valid bus name"),
            )
            .ok()
        });
        match answered {
            Deadline::Answered(owner) => owner,
            Deadline::Expired => {
                tracing::warn!(
                    "bluetooth: naming org.bluez's owner did not answer within {BUS_TIMEOUT:?}"
                );
                None
            }
            Deadline::Unspawned(error) => {
                tracing::warn!(
                    "bluetooth: naming org.bluez's owner could not be asked: no deadline thread: {error}"
                );
                None
            }
        }
    }

    /// Record that the pairing of `path` is in flight, so the agent answers
    /// for this device and no other. Called before `Pair` is asked, which
    /// is the only moment the answer still exists: by the time BlueZ calls
    /// `RequestAuthorization` the worker is blocked in the `Pair` call.
    fn begin_pairing(&mut self, path: &zbus::OwnedObjectPath) {
        if let Some(pairing) = self.pairing.as_ref() {
            let mut state = crate::dbus_util::lock_unpoisoned(pairing);
            state.pending = Some(path.clone());
            state.cancelled = None;
        }
    }

    /// The pairing of `path` has concluded; `paired` says whether BlueZ
    /// answered `Pair` successfully. Clears the record so the agent does not
    /// go on answering a pairing that is over, records a bond for a pairing
    /// that succeeded, and reports whether BlueZ cancelled it while it was
    /// in flight.
    fn end_pairing(&mut self, path: &zbus::OwnedObjectPath, paired: bool) -> bool {
        let Some(pairing) = self.pairing.as_ref() else {
            return false;
        };
        let mut state = crate::dbus_util::lock_unpoisoned(pairing);
        let cancelled = state.was_cancelled(path);
        if state.pending.as_ref() == Some(path) {
            state.pending = None;
        }
        if paired && !cancelled {
            state.bond(path);
        }
        if cancelled {
            state.cancelled = None;
        }
        cancelled
    }
}

/// The snapshot a picker draws, assembled from one `GetManagedObjects` answer.
///
/// Pure, and split from [`Worker::read`] — the call that fetches the tree — so
/// that the rules in it (which adapter is described, which objects become
/// rows, what order they are drawn in) are tested without a bus. `objects` is
/// `None` when the bus did not answer at all, and `error` is whatever the last
/// command's failure said.
fn assemble(objects: Option<&Objects>, error: Option<&str>) -> BluetoothSnapshot {
    let mut snapshot = BluetoothSnapshot {
        error: error.map(str::to_owned),
        ..BluetoothSnapshot::default()
    };
    let Some(objects) = objects else {
        // The error still belongs in this: "there is no Bluetooth adapter" is
        // what a picker opening on a desktop with no radio should be told, and
        // dropping it here made that snapshot identical to the one the
        // previous close left — so the open answered nothing at all and the
        // picker drew "no devices" where it meant "no radio".
        return snapshot;
    };

    // The first adapter, which on every machine that has one is the only
    // machine that has two — a dongle beside a built-in radio — and a
    // picker offering both would be asking a question about hardware
    // rather than about the headset somebody wants to use.
    // The adapter the header above describes, by its object path — the
    // one the devices below belong to. A device found on a second radio
    // is not drawn under a header that says that radio is off and not
    // looking: it was never found by the scan this snapshot describes.
    let Some((adapter_path, interfaces)) = first_adapter(objects.iter()) else {
        return snapshot;
    };
    let Some(adapter) = interfaces.get("org.bluez.Adapter1") else {
        return snapshot;
    };
    snapshot.available = true;
    snapshot.powered = flag(adapter, "Powered");
    snapshot.discovering = flag(adapter, "Discovering");
    snapshot.adapter = bounded_text(adapter, "Alias", MAX_NAME, "bluetooth adapter name");

    for interfaces in objects.values() {
        let Some(device) = interfaces.get("org.bluez.Device1") else {
            continue;
        };
        // This adapter's devices only. A device that does not name its
        // adapter is kept: it is left to the first adapter, which is
        // where the picker is looking anyway — the same rule `find_device`
        // applies when an action looks one up.
        let parent = device.get("Adapter").and_then(object_path);
        if parent.as_ref().is_some_and(|parent| parent != adapter_path) {
            continue;
        }
        let address = bounded_text(device, "Address", MAX_ADDRESS, "bluetooth address");
        if address.is_empty() {
            continue;
        }
        snapshot.devices.push(BluetoothDevice {
            name: bounded_text(device, "Alias", MAX_NAME, "bluetooth device name"),
            icon: bounded_text(device, "Icon", MAX_ICON, "bluetooth device icon"),
            paired: flag(device, "Paired"),
            trusted: flag(device, "Trusted"),
            connected: flag(device, "Connected"),
            // Absent for a device BlueZ remembers but cannot hear right
            // now, which is how a picker tells "my headset, in a drawer"
            // from "my headset, switched on beside me".
            rssi: device.get("RSSI").and_then(as_i16),
            address,
        });
    }

    // What is in use, then what is known, then whatever the scan turned
    // up — and alphabetically inside each group, so that a list refreshing
    // twice a second under a moving signal does not reorder itself while
    // somebody is reaching for a row.
    snapshot.devices.sort_by(|a, b| {
        b.connected
            .cmp(&a.connected)
            .then(b.paired.cmp(&a.paired))
            .then(a.name.cmp(&b.name))
            .then(a.address.cmp(&b.address))
    });
    // Capped after the sort, so the rows kept are the ones the sort puts
    // first — in use, then known, then by name — rather than whichever
    // `GetManagedObjects` happened to iterate first. The cap sits on the
    // snapshot: the tree is already in hand, and a snapshot is what crosses
    // the socket to the shell. An advertisement flood can put thousands of
    // `Device1` objects in that tree; the picker can draw a bounded list.
    if snapshot.devices.len() > MAX_DEVICES {
        tracing::debug!(
            "bluetooth: {} devices in the tree; the snapshot keeps the first {MAX_DEVICES}",
            snapshot.devices.len()
        );
        snapshot.devices.truncate(MAX_DEVICES);
    }
    snapshot
}

/// Whether a `Pair` outcome, charged against a cancellation, should
/// stop the action here.
///
/// Pure so the decision is testable without a bus: the worker thread blocks
/// in the `Pair` call while BlueZ may call `Cancel`, and what it does with
/// the pair of outcomes is the thing that decides whether a cancelled
/// pairing is then trusted and connected as if it had succeeded.
fn pair_result(result: Result<(), String>, cancelled: bool) -> Result<(), String> {
    match (result, cancelled) {
        // Cancelled after BlueZ said Ok still failed: the pairing this
        // action trusted-and-connected-on never happened.
        (Ok(()), true) => Err("pairing was cancelled".to_owned()),
        (outcome, _) => outcome,
    }
}

/// Whether a pairing-agent registration still stands.
///
/// `registered` is the unique bus name of the daemon that accepted it, `owner`
/// the daemon that owns `org.bluez` now. Only the same daemon under both means
/// the registration is still in that daemon's agent registry: nothing recorded
/// means BlueZ refused it, and a different name — or no name at all — means the
/// daemon that took it is gone and the one running has never heard of it.
fn registration_stands(registered: Option<&str>, owner: Option<&str>) -> bool {
    matches!((registered, owner), (Some(registered), Some(owner)) if registered == owner)
}

/// What `GetManagedObjects` answers with: every object, every interface on it,
/// and every property of each.
type Objects = HashMap<zbus::OwnedObjectPath, Interfaces>;
type Interfaces = HashMap<String, HashMap<String, zbus::OwnedVariant>>;

/// The devices BlueZ holds a bond for, from a `GetManagedObjects` tree.
///
/// `Paired` is the consent a profile request is asking about: a link key was
/// exchanged, by this compositor's picker or by anything else on the bus, and
/// the device may then use the profiles it has. `Trusted` is read as well
/// because it is BlueZ's own word for "authorized" — `process_auth_queue`
/// short-circuits on it and never asks an agent about a trusted device — so a
/// device somebody trusted without pairing is authorized by the same rule that
/// BlueZ already applies, rather than by a second opinion that disagrees with
/// it.
///
/// Everything else in the tree is ignored, including a device that is merely
/// connected: an unpaired device asking for a profile is a stranger, and
/// answering it is what the refusals in [`SharedPairing`] exist to prevent.
fn bonded_devices(objects: &Objects) -> HashSet<zbus::OwnedObjectPath> {
    objects
        .iter()
        .filter_map(|(path, interfaces)| {
            let device = interfaces.get("org.bluez.Device1")?;
            if flag(device, "Paired") || flag(device, "Trusted") {
                Some(path.clone())
            } else {
                None
            }
        })
        .collect()
}

/// The device with this address in a `GetManagedObjects` tree, and the
/// adapter it was found on.
///
/// Only a device that names itself counts: `Address` absent reads as
/// empty, and an empty requested address must not be allowed to match it
/// — that would route an action meant for nobody to whichever
/// addressless device the map happened to yield first. BlueZ has always
/// carried `Adapter` on `Device1`; a device without one reports `None`
/// here and is left to the first adapter, which is where the picker is
/// looking anyway. The tree is borrowed: the lookup and the adapter it
/// carries come off the same snapshot that found the device.
///
/// The same address can appear on two adapters (a dongle beside a
/// built-in radio, the same headset seen by both), and `GetManagedObjects`
/// is a `HashMap`, so iteration order is not stable either. Pick the
/// lexicographically first matching object path, which keeps the choice
/// deterministic and on the same radio `first_adapter` would have named:
/// an action that landed on a different device on every refresh would be
/// worse than no action.
fn find_device(
    objects: &Objects,
    address: &str,
) -> Option<(zbus::OwnedObjectPath, Option<zbus::OwnedObjectPath>)> {
    objects
        .iter()
        .filter_map(|(path, interfaces)| {
            let device = interfaces.get("org.bluez.Device1")?;
            let found = bounded_text(device, "Address", MAX_ADDRESS, "bluetooth address");
            (!found.is_empty() && found.eq_ignore_ascii_case(address) && !address.is_empty()).then(
                || {
                    let parent = device.get("Adapter").and_then(object_path);
                    (path, parent)
                },
            )
        })
        .min_by(|(left, _), (right, _)| left.as_str().cmp(right.as_str()))
        .map(|(path, parent)| (path.clone(), parent))
}

/// Whether discovery this compositor started is still running after the
/// adapter's power is set: powering off takes any discovery with it —
/// the adapter going down ends it, and BlueZ does not say so on a signal
/// this would notice — while powering on neither starts nor stops one,
/// because discovery is a picker, not a property of the radio.
fn discovering_after_power(discovering: bool, powered: bool) -> bool {
    discovering && powered
}

/// Whether a cached "this compositor is discovering" has to be discarded
/// because the adapter says no scan is running.
///
/// Only this direction is corrected. `Discovering` is the adapter's state and
/// not this process's — it is true while another program scans as well — so a
/// cache that says false while the radio is busy is left alone: that scan is
/// not this picker's to stop, and `Worker::discovering` keeps its meaning of
/// "a scan this compositor started". A cache that says true with nothing
/// running behind it is the stale one, and the one that must go: it is what
/// makes the next open of the picker skip `StartDiscovery` and leave the list
/// empty without an error.
fn discovery_stale(cached: bool, running: bool) -> bool {
    cached && !running
}

/// The adapter the picker and every adapter control both use.
///
/// `GetManagedObjects` is a map, so iteration order is not stable between the
/// snapshot and a later button press. Pick the lexicographically first object
/// path instead, which keeps both halves on the same radio.
fn first_adapter<'a>(
    objects: impl IntoIterator<Item = (&'a zbus::OwnedObjectPath, &'a Interfaces)>,
) -> Option<(&'a zbus::OwnedObjectPath, &'a Interfaces)> {
    objects
        .into_iter()
        .filter(|(_, interfaces)| interfaces.contains_key("org.bluez.Adapter1"))
        .min_by(|(left, _), (right, _)| left.as_str().cmp(right.as_str()))
}

/// A boolean property, false when it is absent or of another type.
///
/// Absent is the common case rather than the error case: BlueZ omits a
/// property it has nothing to say about, so a device that has never been seen
/// has no `Connected` at all.
fn flag(properties: &HashMap<String, zbus::OwnedVariant>, name: &str) -> bool {
    properties
        .get(name)
        .and_then(|value| bool::try_from(value.clone()).ok())
        .unwrap_or(false)
}

/// A string property, empty when it is absent.
fn text(properties: &HashMap<String, zbus::OwnedVariant>, name: &str) -> String {
    properties
        .get(name)
        .and_then(|value| <&str>::try_from(value).ok())
        .unwrap_or_default()
        .to_owned()
}

/// A string property, empty when it is absent, capped at `max` bytes on a
/// character boundary.
///
/// The ceiling is in bytes because the snapshot crosses the control socket as
/// JSON and that is what [`truncate`] bounds; the cut backs off to the nearest
/// character boundary so what comes out is still text. `what` names the field
/// in the debug line [`truncate`] logs when it cuts.
fn bounded_text(
    properties: &HashMap<String, zbus::OwnedVariant>,
    name: &str,
    max: usize,
    what: &str,
) -> String {
    truncate(&text(properties, name), max, what)
}

/// `RSSI`, which is signed 16-bit and only present while a device is in range.
fn as_i16(value: &zbus::OwnedVariant) -> Option<i16> {
    i16::try_from(value.clone()).ok()
}

/// An object-path property, `None` when it is absent or of another type.
///
/// `Device1`'s `Adapter` is the one this reads: the adapter a device was
/// found on, which is the one that must be asked to forget it.
fn object_path(value: &zbus::OwnedVariant) -> Option<zbus::OwnedObjectPath> {
    zbus::OwnedObjectPath::try_from(value.clone()).ok()
}

/// The half of a bus error that was written for a person.
///
/// See [`crate::dbus_util::complaint`], which is this and which the tray and
/// the network picker share.
fn complaint<E: Into<zbus::Error>>(error: E) -> String {
    crate::dbus_util::complaint(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead as _;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    /// One command per burst, however many signals arrive while the worker is
    /// inside the previous read.
    ///
    /// BlueZ emits a `PropertiesChanged` per property per device, and a scan
    /// in progress moves `RSSI` on every device in range twice a second, so
    /// these feeds deliver bursts rather than single messages. Every
    /// `Refresh` is a full `GetManagedObjects` — the whole tree, every
    /// interface, every property — and the command channel has no bound, so a
    /// burst that arrives while the worker is reading used to buy one read per
    /// message.
    #[test]
    fn a_signal_burst_queues_one_refresh() {
        let (commands, inbox) = mpsc::channel();
        note_refresh(&commands);
        note_refresh(&commands);
        note_refresh(&commands);
        assert!(matches!(inbox.try_recv(), Ok(Command::Refresh)));
        assert!(inbox.try_recv().is_err(), "the burst must coalesce");
    }

    /// `GetManagedObjects` is a map, so its iteration order cannot decide which
    /// of two adapters the picker describes and the power/discovery buttons
    /// control. Both input orders must select the same adapter.
    #[test]
    fn adapter_selection_does_not_depend_on_object_order() {
        let adapter = || HashMap::from([("org.bluez.Adapter1".to_owned(), HashMap::new())]);
        let candidates = [
            (
                zbus::OwnedObjectPath::try_from("/org/bluez/hci1").unwrap(),
                adapter(),
            ),
            (
                zbus::OwnedObjectPath::try_from("/org/bluez/hci0").unwrap(),
                adapter(),
            ),
        ];
        for order in [[0, 1], [1, 0]] {
            let objects = order
                .iter()
                .map(|&index| (&candidates[index].0, &candidates[index].1));
            assert_eq!(
                first_adapter(objects).map(|(path, _)| path.as_str()),
                Some("/org/bluez/hci0")
            );
        }
    }

    /// A property value as `GetManagedObjects` carries it.
    fn v_text(value: &str) -> zbus::OwnedVariant {
        zbus::OwnedVariant::try_from(zbus::Variant::from(value.to_owned()))
            .expect("a string variant")
    }

    fn v_flag(value: bool) -> zbus::OwnedVariant {
        zbus::OwnedVariant::from(value)
    }

    fn v_rssi(value: i16) -> zbus::OwnedVariant {
        zbus::OwnedVariant::from(value)
    }

    /// One interface with the properties given, under the name BlueZ files it
    /// as.
    fn interface(name: &str, properties: &[(&str, zbus::OwnedVariant)]) -> Interfaces {
        let properties = properties
            .iter()
            .map(|(property, value)| ((*property).to_owned(), value.clone()))
            .collect();
        HashMap::from([(name.to_owned(), properties)])
    }

    /// One `Device1` row as the tree carries it.
    fn listed(address: &str, alias: &str, paired: bool, connected: bool) -> Interfaces {
        interface(
            "org.bluez.Device1",
            &[
                ("Address", v_text(address)),
                ("Alias", v_text(alias)),
                ("Paired", v_flag(paired)),
                ("Connected", v_flag(connected)),
            ],
        )
    }

    /// One `Device1` row that names the adapter it was found on, as BlueZ
    /// carries it on every device: the property that scopes a snapshot —
    /// and the property `forget` routes by.
    fn listed_on(
        address: &str,
        alias: &str,
        paired: bool,
        connected: bool,
        adapter: &str,
    ) -> Interfaces {
        let mut interfaces = listed(address, alias, paired, connected);
        let device = interfaces
            .get_mut("org.bluez.Device1")
            .expect("a device interface");
        device.insert(
            "Adapter".to_owned(),
            zbus::OwnedVariant::try_from(zbus::Variant::from(
                zbus::ObjectPath::from_str_unchecked(adapter),
            ))
            .expect("an object-path variant"),
        );
        interfaces
    }

    /// One `Adapter1` as the tree carries it: its name, its power, and whether
    /// a scan is running.
    fn adapter_row(alias: &str, powered: bool, discovering: bool) -> Interfaces {
        interface(
            "org.bluez.Adapter1",
            &[
                ("Alias", v_text(alias)),
                ("Powered", v_flag(powered)),
                ("Discovering", v_flag(discovering)),
            ],
        )
    }

    /// The order a picker draws devices in, which is not the order BlueZ
    /// hands them over: `GetManagedObjects` answers in whatever order the
    /// objects happen to sit in.
    ///
    /// Connected first, then paired, then alphabetically — and alphabetically
    /// inside each group rather than by signal strength, which is the one
    /// property that moves while somebody is reaching for a row. Driven
    /// through [`assemble`], so what is pinned is the sort the snapshot really
    /// uses rather than a copy of it.
    #[test]
    fn devices_are_drawn_in_use_then_known_then_found() {
        let objects: Objects = HashMap::from([
            (path("/org/bluez/hci0"), adapter_row("hci0", true, true)),
            (
                path("/org/bluez/hci0/dev_speaker"),
                listed("00:00:00:00:00:01", "speaker", false, false),
            ),
            (
                path("/org/bluez/hci0/dev_headset"),
                listed("00:00:00:00:00:02", "headset", true, false),
            ),
            (
                path("/org/bluez/hci0/dev_aaa"),
                listed("00:00:00:00:00:03", "aaa", false, false),
            ),
            (
                path("/org/bluez/hci0/dev_mouse"),
                listed("00:00:00:00:00:04", "mouse", true, true),
            ),
        ]);
        let snapshot = assemble(Some(&objects), None);
        let names: Vec<&str> = snapshot.devices.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["mouse", "headset", "aaa", "speaker"]);
    }

    /// Everything a picker draws comes out of the one tree: the adapter being
    /// described, and a row per device that names itself, with the flags the
    /// row's button is chosen by.
    #[test]
    fn the_snapshot_carries_the_adapter_and_every_device_that_names_itself() {
        let objects: Objects = HashMap::from([
            (path("/org/bluez/hci0"), adapter_row("hci0", true, true)),
            (
                path("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF"),
                interface(
                    "org.bluez.Device1",
                    &[
                        ("Address", v_text("AA:BB:CC:DD:EE:FF")),
                        ("Alias", v_text("headset")),
                        ("Icon", v_text("audio-headset")),
                        ("Paired", v_flag(true)),
                        ("Trusted", v_flag(true)),
                        ("Connected", v_flag(false)),
                        ("RSSI", v_rssi(-42)),
                    ],
                ),
            ),
            // A device that does not name itself is not a row: an action names
            // the device it means by address, so there would be no way to
            // name this one.
            (
                path("/org/bluez/hci0/dev_nameless"),
                interface("org.bluez.Device1", &[("Alias", v_text("nameless"))]),
            ),
        ]);
        let snapshot = assemble(Some(&objects), None);
        assert!(snapshot.available);
        assert!(snapshot.powered);
        assert!(snapshot.discovering);
        assert_eq!(snapshot.adapter, "hci0");
        assert_eq!(snapshot.error, None);
        assert_eq!(
            snapshot.devices,
            [BluetoothDevice {
                name: "headset".to_owned(),
                icon: "audio-headset".to_owned(),
                paired: true,
                trusted: true,
                connected: false,
                rssi: Some(-42),
                address: "AA:BB:CC:DD:EE:FF".to_owned(),
            }]
        );
    }

    /// A flood of devices is capped after the sort, so the rows kept are the
    /// ones in use and known plus the alphabetically first advertisements —
    /// not whichever `GetManagedObjects` happened to iterate first.
    #[test]
    fn a_flood_of_devices_is_capped_after_the_ones_in_use_and_known() {
        let mut objects: Objects =
            HashMap::from([(path("/org/bluez/hci0"), adapter_row("hci0", true, true))]);
        // Names that sort after every advertisement, to prove the priority
        // groups survive being alphabetically last.
        objects.insert(
            path("/org/bluez/hci0/dev_connected"),
            listed("CC:CC:CC:CC:CC:CC", "zzz-connected", false, true),
        );
        objects.insert(
            path("/org/bluez/hci0/dev_paired"),
            listed("BB:BB:BB:BB:BB:BB", "zzz-paired", true, false),
        );
        for n in 0..MAX_DEVICES + 16 {
            objects.insert(
                path(&format!("/org/bluez/hci0/dev_flood_{n:04}")),
                listed(
                    &format!("00:00:00:00:{:02X}:{:02X}", n / 256, n % 256),
                    &format!("flood-{n:04}"),
                    false,
                    false,
                ),
            );
        }

        let snapshot = assemble(Some(&objects), None);
        assert_eq!(
            snapshot.devices.len(),
            MAX_DEVICES,
            "the snapshot keeps no more device rows than the cap"
        );
        let names: Vec<&str> = snapshot.devices.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names[0], "zzz-connected", "in use comes first");
        assert_eq!(names[1], "zzz-paired", "then known");
        let last_kept = format!("flood-{:04}", MAX_DEVICES - 3);
        let first_dropped = format!("flood-{:04}", MAX_DEVICES - 2);
        assert_eq!(
            *names.last().expect("a capped list"),
            last_kept,
            "alphabetically first advertisements fill what is left"
        );
        assert!(
            !names.contains(&first_dropped.as_str()),
            "the rest of the flood is what the cap drops"
        );
    }

    /// The strings copied out of a `Device1` object are capped too, on a
    /// character boundary: an alias, icon or address a peer advertised cannot
    /// grow the snapshot without limit.
    #[test]
    fn oversized_device_strings_are_cut_on_character_boundaries() {
        let huge_alias = "é".repeat(MAX_NAME * 2);
        let huge_icon = "i".repeat(MAX_ICON * 2);
        let huge_address = "A".repeat(MAX_ADDRESS * 2);
        let objects: Objects = HashMap::from([
            (
                path("/org/bluez/hci0"),
                adapter_row(&huge_alias, true, true),
            ),
            (
                path("/org/bluez/hci0/dev_huge"),
                interface(
                    "org.bluez.Device1",
                    &[
                        ("Address", v_text(&huge_address)),
                        ("Alias", v_text(&huge_alias)),
                        ("Icon", v_text(&huge_icon)),
                    ],
                ),
            ),
        ]);

        let snapshot = assemble(Some(&objects), None);
        let cut_alias = "é".repeat(MAX_NAME / 2);
        assert_eq!(
            snapshot.adapter, cut_alias,
            "the adapter name is cut to the byte cap without splitting a character"
        );
        let device = &snapshot.devices[0];
        assert_eq!(device.name, cut_alias);
        assert_eq!(device.icon, "i".repeat(MAX_ICON));
        assert_eq!(device.address, "A".repeat(MAX_ADDRESS));
        assert!(snapshot.adapter.len() <= MAX_NAME);
        assert!(device.name.len() <= MAX_NAME);
        assert!(device.icon.len() <= MAX_ICON);
        assert!(device.address.len() <= MAX_ADDRESS);
        // What the snapshot names the device by is what an action can find:
        // lookup caps the tree's address the same way.
        assert_eq!(
            find_device(&objects, &device.address).map(|(path, _)| path),
            Some(path("/org/bluez/hci0/dev_huge"))
        );
    }

    /// The snapshot describes one adapter, so it lists that adapter's
    /// devices: the header above the rows is the described adapter's
    /// powered/discovering state, and a device found on a second radio —
    /// a dongle beside the built-in — drawn under it reads as found by a
    /// scan that never saw it, paired and connected on a radio the
    /// header says is off and not looking. A device that does not name
    /// its adapter is kept, which is the same leave-it-to-the-first rule
    /// `find_device` applies when an action looks one up.
    #[test]
    fn only_the_described_adapters_devices_are_listed() {
        let objects: Objects = HashMap::from([
            (path("/org/bluez/hci0"), adapter_row("hci0", true, true)),
            (path("/org/bluez/hci1"), adapter_row("dongle", false, false)),
            (
                path("/org/bluez/hci0/dev_on_first"),
                listed_on("11:11:11:11:11:11", "first", true, false, "/org/bluez/hci0"),
            ),
            (
                path("/org/bluez/hci1/dev_on_second"),
                listed_on("22:22:22:22:22:22", "second", true, true, "/org/bluez/hci1"),
            ),
            (
                path("/org/bluez/hci0/dev_unparented"),
                listed("33:33:33:33:33:33", "unparented", false, false),
            ),
        ]);
        let snapshot = assemble(Some(&objects), None);
        // The header is still the first adapter's, in both its words.
        assert_eq!(snapshot.adapter, "hci0");
        assert!(snapshot.powered);
        assert!(snapshot.discovering);
        let names: Vec<&str> = snapshot.devices.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["first", "unparented"]);
    }

    /// A bus that did not answer is still a snapshot a picker can draw: no
    /// radio, no devices, and — the half that took a bug to get right — the
    /// error in it, so that an open says "there is no adapter" instead of
    /// drawing the empty list it draws for a radio with nothing near it.
    #[test]
    fn a_missing_tree_still_says_why() {
        let snapshot = assemble(None, Some("there is no Bluetooth adapter"));
        assert!(!snapshot.available);
        assert!(snapshot.devices.is_empty());
        assert_eq!(
            snapshot.error.as_deref(),
            Some("there is no Bluetooth adapter")
        );

        // And no tree with nothing to complain about is the bare default:
        // `available` false is the thing that stops a picker reading "no
        // radio" as "no devices near a radio".
        assert_eq!(assemble(None, None), BluetoothSnapshot::default());
    }

    /// Objects with no adapter among them — a session whose bluetoothd answers
    /// with a device but no radio — leave the picker unavailable rather than
    /// half-populated, and the error is carried beside that.
    #[test]
    fn a_tree_with_no_adapter_is_unavailable() {
        let objects: Objects = HashMap::from([(
            path("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF"),
            listed("AA:BB:CC:DD:EE:FF", "headset", true, true),
        )]);
        let snapshot = assemble(Some(&objects), Some("there is no Bluetooth adapter"));
        assert!(!snapshot.available);
        assert!(snapshot.devices.is_empty());
        assert_eq!(
            snapshot.error.as_deref(),
            Some("there is no Bluetooth adapter")
        );
    }

    /// The gate `run` puts in front of every command: with no picker open the
    /// read BlueZ's own signals ask for is dropped — nothing is drawn, so there
    /// is nothing to redraw — while the picker's opening and closing, and every
    /// request somebody sent by name, is still heard.
    ///
    /// The named requests are the half that must not be swept up with it:
    /// `watching` starts `false`, so gating them on it made `viewport msg
    /// bluetooth.power|device` silently do nothing unless a picker happened to
    /// be open.
    #[test]
    fn the_gate_lets_the_named_requests_through_with_no_picker_open() {
        assert!(
            !Command::Refresh.heard_while_idle(),
            "a property change is the read that waits for a picker"
        );
        assert!(Command::Watch(true).heard_while_idle());
        assert!(Command::Watch(false).heard_while_idle());
        assert!(
            Command::Power(None).heard_while_idle(),
            "toggling the adapter is a request by name"
        );
        assert!(Command::Power(Some(true)).heard_while_idle());
        assert!(Command::Power(Some(false)).heard_while_idle());
        assert!(
            Command::Device {
                address: "AA:BB:CC:DD:EE:FF".to_owned(),
                action: "pair".to_owned(),
                pairing: None,
            }
            .heard_while_idle(),
            "so is a device action, whatever it asks for"
        );
        // And a restore: it is what stands the agent up on a replacement,
        // and gating it on a picker would leave the replacement agentless
        // in the idle case it exists for. It is a named request, not a
        // signal read, so the predicate lets it through on its own — the
        // run loop's gate additionally names it, which the restore test
        // below pins on the worker itself.
        assert!(
            Command::Restore {
                watching: false,
                pairing: None,
            }
            .heard_while_idle(),
            "a restore is heard with no picker open"
        );
        // The names the drop is logged under, so the line is not a blank.
        assert_eq!(Command::Refresh.kind(), "refresh");
        assert_eq!(Command::Watch(true).kind(), "watch");
        assert_eq!(
            Command::Restore {
                watching: false,
                pairing: None,
            }
            .kind(),
            "restore"
        );
        assert_eq!(Command::Power(None).kind(), "power");
        assert_eq!(
            Command::Device {
                address: String::new(),
                action: String::new(),
                pairing: None,
            }
            .kind(),
            "device"
        );
        // The feed's end report is named too, and it is not heard while idle:
        // it arrives through the gate's own check ahead of it, not through
        // the picker's verbs, and hearing it here would mean acting on a
        // dead connection as if a picker had asked.
        assert_eq!(Command::StreamEnded.kind(), "stream-ended");
        assert!(
            !Command::StreamEnded.heard_while_idle(),
            "a stream's end is acted on ahead of the gate, not through it"
        );
    }

    /// A signal feed ending ends the worker, and nothing a picker or a named
    /// request sends does.
    ///
    /// The feed reads the worker's own connection, so its stream ending is
    /// that connection gone — with no picker open just as with one — and the
    /// only useful answer is to stop, so the compositor's next command
    /// starts another worker on a fresh connection. Answering it like a
    /// refresh to drop, or going on over the dead connection, is what left
    /// the picker stale for the session.
    #[test]
    fn a_feed_end_ends_the_worker() {
        assert!(stream_ended(&Command::StreamEnded));
        assert!(!stream_ended(&Command::Refresh));
        assert!(!stream_ended(&Command::Watch(true)));
        assert!(!stream_ended(&Command::Watch(false)));
        assert!(!stream_ended(&Command::Power(None)));
        assert!(!stream_ended(&Command::Device {
            address: "AA:BB:CC:DD:EE:FF".to_owned(),
            action: "pair".to_owned(),
            pairing: None,
        }));
    }

    /// A property BlueZ did not send is not an error and not a panic. Every
    /// device answers for a different subset of `Device1` — one that has never
    /// been connected has no `Connected` property at all — so every read here
    /// has to survive its absence.
    #[test]
    fn absent_properties_read_as_nothing() {
        let properties: HashMap<String, zbus::OwnedVariant> = HashMap::new();
        assert!(!flag(&properties, "Paired"));
        assert_eq!(text(&properties, "Alias"), "");
        assert_eq!(properties.get("RSSI").and_then(as_i16), None);
        assert_eq!(properties.get("Adapter").and_then(object_path), None);
        // And a property of the wrong type reads as nothing too, rather
        // than as whatever its bytes happened to spell.
        let wrong = HashMap::from([("Adapter".to_owned(), zbus::OwnedVariant::from(true))]);
        assert_eq!(wrong.get("Adapter").and_then(object_path), None);
    }

    fn path(value: &str) -> zbus::OwnedObjectPath {
        zbus::OwnedObjectPath::try_from(value).unwrap()
    }

    /// One device as `GetManagedObjects` would carry it, with the two flags
    /// that decide whether its profiles are authorized.
    fn bond(address: &str, paired: bool, trusted: bool) -> Interfaces {
        let mut interfaces = device(address, None);
        let mut properties = interfaces
            .remove("org.bluez.Device1")
            .expect("a device interface");
        properties.insert("Paired".to_owned(), zbus::OwnedVariant::from(paired));
        properties.insert("Trusted".to_owned(), zbus::OwnedVariant::from(trusted));
        HashMap::from([("org.bluez.Device1".to_owned(), properties)])
    }

    /// One device as `GetManagedObjects` would carry it: a `Device1` with
    /// the properties an action looks at. `address` empty means the
    /// property is absent, which is how an addressless device reads.
    fn device(address: &str, adapter: Option<&str>) -> Interfaces {
        let mut device = HashMap::new();
        if !address.is_empty() {
            device.insert(
                "Address".to_owned(),
                zbus::OwnedVariant::try_from(zbus::Variant::from(address.to_owned()))
                    .expect("a string variant"),
            );
        }
        if let Some(adapter) = adapter {
            device.insert(
                "Adapter".to_owned(),
                zbus::OwnedVariant::try_from(zbus::Variant::from(
                    zbus::ObjectPath::from_str_unchecked(adapter),
                ))
                .expect("an object-path variant"),
            );
        }
        HashMap::from([("org.bluez.Device1".to_owned(), device)])
    }

    /// Every documented verb parses, and nothing else does: a string from
    /// a page is not a method name to be passed through.
    #[test]
    fn only_the_documented_actions_are_accepted() {
        for (word, action) in [
            ("pair", DeviceAction::Pair),
            ("connect", DeviceAction::Connect),
            ("disconnect", DeviceAction::Disconnect),
            ("trust", DeviceAction::Trust),
            ("untrust", DeviceAction::Untrust),
            ("forget", DeviceAction::Forget),
        ] {
            assert_eq!(DeviceAction::parse(word), Ok(action), "{word}");
        }
        for word in ["", "Pair", "CONNECT", "remove", "bogus", "pair "] {
            assert!(
                DeviceAction::parse(word).is_err(),
                "{word:?} must be refused"
            );
        }
    }

    /// What BlueZ is asked for each verb, against a device that is and is
    /// not already paired. Pairing and connecting an unpaired device is
    /// the compound form the picker relies on; pairing one that is already
    /// paired asks for nothing, because re-pairing is not what was asked.
    #[test]
    fn each_action_asks_bluez_for_the_right_calls() {
        use DeviceCall::*;
        assert_eq!(DeviceAction::Connect.calls(false), [Pair, Trust, Connect]);
        assert_eq!(DeviceAction::Connect.calls(true), [Connect]);
        assert_eq!(DeviceAction::Pair.calls(false), [Pair, Trust]);
        assert_eq!(DeviceAction::Pair.calls(true), Vec::<DeviceCall>::new());
        assert_eq!(DeviceAction::Disconnect.calls(false), [Disconnect]);
        assert_eq!(DeviceAction::Disconnect.calls(true), [Disconnect]);
        assert_eq!(DeviceAction::Trust.calls(false), [SetTrusted(true)]);
        assert_eq!(DeviceAction::Trust.calls(true), [SetTrusted(true)]);
        assert_eq!(DeviceAction::Untrust.calls(false), [SetTrusted(false)]);
        assert_eq!(DeviceAction::Untrust.calls(true), [SetTrusted(false)]);
        assert_eq!(DeviceAction::Forget.calls(false), [Remove]);
        assert_eq!(DeviceAction::Forget.calls(true), [Remove]);
    }

    /// A device is found by its address and carries the adapter it was
    /// found on, so `forget` can ask that adapter rather than the first
    /// one. Case does not matter, because BlueZ spells an address in upper
    /// case and nothing guarantees the picker echoes it that way.
    #[test]
    fn a_device_is_found_with_the_adapter_it_was_found_on() {
        let objects: Objects = HashMap::from([
            (
                path("/org/bluez/hci1/dev_AA_BB_CC_DD_EE_FF"),
                device("AA:BB:CC:DD:EE:FF", Some("/org/bluez/hci1")),
            ),
            (
                path("/org/bluez/hci0/dev_11_22_33_44_55_66"),
                device("11:22:33:44:55:66", Some("/org/bluez/hci0")),
            ),
        ]);
        let found = find_device(&objects, "aa:bb:cc:dd:ee:ff");
        assert_eq!(
            found,
            Some((
                path("/org/bluez/hci1/dev_AA_BB_CC_DD_EE_FF"),
                Some(path("/org/bluez/hci1")),
            ))
        );
    }

    /// An address nobody has is not found, and neither is an empty one:
    /// a device whose `Address` is absent reads as empty, and matching
    /// empty against empty would hand an action meant for nobody to
    /// whichever addressless device the map yielded first. That is an
    /// action routed to the wrong device, which is worse than no action.
    #[test]
    fn unknown_and_empty_addresses_match_no_device() {
        let objects: Objects = HashMap::from([
            (
                path("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF"),
                device("AA:BB:CC:DD:EE:FF", Some("/org/bluez/hci0")),
            ),
            (path("/org/bluez/hci0/dev_unknown"), device("", None)),
        ]);
        assert_eq!(find_device(&objects, "00:00:00:00:00:00"), None);
        assert_eq!(find_device(&objects, ""), None);
        assert_eq!(find_device(&objects, "AA:BB:CC:DD:EE:F"), None);
    }

    /// The same address seen on two adapters is one address in the picker
    /// but two objects on the bus, and `GetManagedObjects` is a `HashMap`:
    /// first match would route the action to whichever object iteration
    /// yielded first, which changes between refreshes. The lexicographically
    /// first matching path wins, in both insertion orders.
    #[test]
    fn a_duplicate_address_resolves_deterministically() {
        let dev_hci1 = device("AA:BB:CC:DD:EE:FF", Some("/org/bluez/hci1"));
        let dev_hci0 = device("AA:BB:CC:DD:EE:FF", Some("/org/bluez/hci0"));
        for objects in [
            HashMap::from([
                (
                    path("/org/bluez/hci1/dev_AA_BB_CC_DD_EE_FF"),
                    dev_hci1.clone(),
                ),
                (
                    path("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF"),
                    dev_hci0.clone(),
                ),
            ]),
            HashMap::from([
                (
                    path("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF"),
                    dev_hci0.clone(),
                ),
                (
                    path("/org/bluez/hci1/dev_AA_BB_CC_DD_EE_FF"),
                    dev_hci1.clone(),
                ),
            ]),
        ] {
            assert_eq!(
                find_device(&objects, "AA:BB:CC:DD:EE:FF"),
                Some((
                    path("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF"),
                    Some(path("/org/bluez/hci0")),
                ))
            );
        }
    }

    /// `forget` goes to the adapter the device was found on. With two
    /// adapters and a device on the second, the first is the wrong radio:
    /// `RemoveDevice` there is refused, or forgets the wrong thing, while
    /// the picker goes on showing the device it was asked to forget.
    #[test]
    fn forget_targets_the_devices_own_adapter_not_the_first() {
        let objects: Objects = HashMap::from([
            (path("/org/bluez/hci0"), {
                let mut m = HashMap::new();
                m.insert("org.bluez.Adapter1".to_owned(), HashMap::new());
                m
            }),
            (path("/org/bluez/hci1"), {
                let mut m = HashMap::new();
                m.insert("org.bluez.Adapter1".to_owned(), HashMap::new());
                m
            }),
            (
                path("/org/bluez/hci1/dev_AA_BB_CC_DD_EE_FF"),
                device("AA:BB:CC:DD:EE:FF", Some("/org/bluez/hci1")),
            ),
        ]);
        let (_, parent) = find_device(&objects, "AA:BB:CC:DD:EE:FF").unwrap();
        assert_eq!(parent, Some(path("/org/bluez/hci1")));
        // And the first adapter, which is what an unparented lookup would
        // have used, really is a different radio.
        let first = first_adapter(objects.iter()).map(|(p, _)| p.clone());
        assert_eq!(first, Some(path("/org/bluez/hci0")));
    }

    /// A device that carries no `Adapter` falls back to the first adapter,
    /// which is where the picker is looking anyway, rather than to
    /// nothing: forgetting it should still work on the common one-radio
    /// machine.
    #[test]
    fn a_device_without_an_adapter_falls_back_to_the_first() {
        let objects: Objects = HashMap::from([(
            path("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF"),
            device("AA:BB:CC:DD:EE:FF", None),
        )]);
        assert_eq!(
            find_device(&objects, "AA:BB:CC:DD:EE:FF").map(|(_, parent)| parent),
            Some(None)
        );
    }

    /// The agent answers yes to a pairing only for the pairing this
    /// compositor started, only for that device, and only until BlueZ
    /// cancels it. Anything else is refused: an agent that consents to every
    /// pairing BlueZ asks about is a security prompt that never shows, and
    /// one that consents after a cancellation consents to a pairing nobody
    /// chose.
    ///
    /// The last block drives the real `PairingAgent` interface methods
    /// (not just `SharedPairing`): a refusal must be the `Failed` error
    /// BlueZ reads as \"not authorized\", and an acceptance must be `Ok`.
    #[test]
    fn the_agent_only_authorizes_the_pairing_that_was_started() {
        let headset = path("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF");
        let other = path("/org/bluez/hci0/dev_11_22_33_44_55_66");
        let mut state = SharedPairing::default();

        // Nothing started: nobody is authorized.
        assert!(!state.authorize(&headset));
        assert!(!state.authorize(&other));

        state.pending = Some(headset.clone());
        assert!(state.authorize(&headset), "the device being paired");
        assert!(!state.authorize(&other), "a different device");

        // Cancelled: the same device is no longer authorized, and the
        // cancellation is recorded against it.
        state.cancel();
        assert!(!state.authorize(&headset), "no longer answerable");
        assert!(state.was_cancelled(&headset));
        assert!(!state.was_cancelled(&other));

        // A second cancel with nothing pending charges nothing.
        state.cancel();
        assert!(state.was_cancelled(&headset));

        // Through the real agent methods a picker actually triggers.
        let shared = std::sync::Arc::new(std::sync::Mutex::new(SharedPairing::default()));
        let agent = PairingAgent(shared.clone());
        assert!(matches!(
            agent.request_authorization(other.clone()),
            Err(zbus::fdo::Error::Failed(_))
        ));
        {
            shared.lock().expect("pairing state").pending = Some(headset.clone());
        }
        assert!(agent.request_authorization(headset.clone()).is_ok());
        assert!(agent
            .authorize_service(headset.clone(), "1101".to_owned())
            .is_ok());
        assert!(matches!(
            agent.authorize_service(other.clone(), "1101".to_owned()),
            Err(zbus::fdo::Error::Failed(_))
        ));
        agent.cancel();
        assert!(matches!(
            agent.request_authorization(headset.clone()),
            Err(zbus::fdo::Error::Failed(_))
        ));
    }

    /// A device paired before this agent existed still gets to use its
    /// profiles: the consent is the pairing BlueZ recorded, not the `Pair`
    /// call this process happens to have made. That is the headset paired
    /// last week reconnecting for audio, which is refused outright when only
    /// the pairing in flight counts — and a refusal is what BlueZ reads as a
    /// denial, so the profile is dropped and the headset comes back silent.
    ///
    /// Driven through the real agent methods for the same reason the test
    /// above is: the answer on the bus is `Ok` or `Failed`, and anything
    /// else is a method that never returns.
    #[test]
    fn a_bonded_device_may_use_the_profiles_it_was_paired_for() {
        let headset = path("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF");
        let other = path("/org/bluez/hci0/dev_11_22_33_44_55_66");
        let shared = std::sync::Arc::new(std::sync::Mutex::new(SharedPairing::default()));
        let agent = PairingAgent(shared.clone());

        // Neither in flight nor bonded: a stranger asking for a profile.
        assert!(matches!(
            agent.authorize_service(headset.clone(), "1101".to_owned()),
            Err(zbus::fdo::Error::Failed(_))
        ));

        // Bonded with no pairing in flight: the reconnect.
        {
            let mut state = shared.lock().expect("pairing state");
            state.replace_bonded(HashSet::from([headset.clone()]));
        }
        assert!(agent
            .authorize_service(headset.clone(), "1101".to_owned())
            .is_ok());
        assert!(matches!(
            agent.authorize_service(other.clone(), "1101".to_owned()),
            Err(zbus::fdo::Error::Failed(_))
        ));

        // A bond that is gone takes the authorization with it: the set is
        // rebuilt from BlueZ on every read, so forgetting a device there
        // must stop authorizing it here.
        {
            let mut state = shared.lock().expect("pairing state");
            state.replace_bonded(HashSet::new());
        }
        assert!(matches!(
            agent.authorize_service(headset.clone(), "1101".to_owned()),
            Err(zbus::fdo::Error::Failed(_))
        ));

        // And the pairing in flight is still answerable without a bond:
        // the first profile a device asks for arrives while it is pairing,
        // before BlueZ has written the link key down as `Paired`.
        {
            let mut state = shared.lock().expect("pairing state");
            state.pending = Some(headset.clone());
        }
        assert!(agent
            .authorize_service(headset.clone(), "1101".to_owned())
            .is_ok());
    }

    /// What counts as bonded is what BlueZ's own auth queue counts: a
    /// `Paired` device has a link key, and a `Trusted` one is never asked
    /// about at all (`process_auth_queue` short-circuits on it). A device
    /// that is only connected never exchanged one, so it is not in the set
    /// and its profile request is refused.
    #[test]
    fn only_paired_or_trusted_devices_are_bonded() {
        let objects: Objects = HashMap::from([
            (
                path("/org/bluez/hci0"),
                HashMap::from([("org.bluez.Adapter1".to_owned(), HashMap::new())]),
            ),
            (
                path("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF"),
                bond("AA:BB:CC:DD:EE:FF", true, false),
            ),
            (
                path("/org/bluez/hci0/dev_11_22_33_44_55_66"),
                bond("11:22:33:44:55:66", false, true),
            ),
            (
                path("/org/bluez/hci0/dev_99_88_77_66_55_44"),
                bond("99:88:77:66:55:44", false, false),
            ),
        ]);
        assert_eq!(
            bonded_devices(&objects),
            HashSet::from([
                path("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF"),
                path("/org/bluez/hci0/dev_11_22_33_44_55_66"),
            ])
        );
    }

    /// A cancellation is charged to the pairing it ended and then cleared,
    /// so it cannot be charged to the next one: pairing the same device
    /// again after a cancellation is a new pairing, not a cancelled one.
    ///
    /// Exercises the same `end_pairing` steps the worker runs when `Pair`
    /// returns, without a bus: `begin_pairing` / `end_pairing` are methods
    /// on `Worker`, which needs a live connection, so the state transitions
    /// they perform are reproduced here against `SharedPairing` itself.
    /// `begin_pairing` clears any stale `cancelled` when a new pairing
    /// starts, so a retry after a cancellation also authorizes again.
    #[test]
    fn a_cancellation_is_cleared_when_the_pairing_concludes() {
        let headset = path("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF");
        let mut state = SharedPairing {
            pending: Some(headset.clone()),
            ..Default::default()
        };
        state.cancel();
        assert!(state.was_cancelled(&headset));

        // The worker concludes the pairing and clears it: pending was
        // already taken by `cancel`, and `end_pairing` clears `cancelled`
        // after charging it to the `Pair` result.
        state.pending = None;
        state.cancelled = None;
        assert!(!state.was_cancelled(&headset));

        // A fresh pairing of the same device authorizes again.
        state.pending = Some(headset.clone());
        assert!(state.authorize(&headset));
        assert!(!state.was_cancelled(&headset));
    }

    /// A `RegisterAgent` that BlueZ refused and a bluetoothd restart both
    /// leave the daemon with no agent for this process, and both must make the
    /// next pairing offer it again. Crediting the attempt instead — mark it
    /// done before trying — made both permanent: every `Pair` afterwards went
    /// out without an agent, which BlueZ refuses, until the compositor
    /// restarted. The registration is therefore credited only to the daemon
    /// that accepted it, and this comparison is the whole of that decision.
    #[test]
    fn an_agent_registration_stands_only_while_its_daemon_does() {
        // Refused, or never offered: nothing to stand on.
        assert!(!registration_stands(None, Some(":1.7")));
        assert!(!registration_stands(None, None));
        // Still the daemon that took the registration.
        assert!(registration_stands(Some(":1.7"), Some(":1.7")));
        // A restart: the well-known name is the same, the daemon behind it is
        // not, and the new one's agent registry is empty.
        assert!(!registration_stands(Some(":1.7"), Some(":1.12")));
        // No daemon at all, so nothing is holding the registration.
        assert!(!registration_stands(Some(":1.7"), None));
    }

    /// A `dbus-daemon` of this test's own, killed on drop.
    ///
    /// Started the way the integration harnesses start one; `None` where there
    /// is none to start, so the test that needs it skips loudly rather than
    /// failing on a machine without it.
    struct TestBus {
        child: std::process::Child,
        address: String,
    }

    impl Drop for TestBus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    impl TestBus {
        fn start() -> Option<Self> {
            use std::io::BufRead as _;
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

        fn connect(&self) -> zbus::Connection {
            zbus::block_on(async {
                zbus::connection::Builder::address(self.address.as_str())
                    .build()
                    .await
                    .expect("connecting to the private bus")
            })
        }
    }

    /// Wait until nobody owns `org.bluez` on the private bus.
    ///
    /// Dropping the fake daemon's connection is noticed by the bus a moment
    /// later, and the replacement must take the well-known name rather than
    /// queue behind one that is on its way out.
    fn wait_for_bluez_to_be_free(bus: &TestBus) {
        let connection = bus.connect();
        let name = zbus::names::BusName::try_from(BLUEZ).expect("a valid bus name");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let owner = crate::dbus::sync::bus_proxy(&connection)
                .ok()
                .and_then(|bus| {
                    crate::dbus::sync::DBusProxyExt::get_name_owner(&bus, name.clone()).ok()
                });
            if owner.is_none() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("org.bluez was never released on the private bus");
    }

    /// The next snapshot the worker sent, waiting for it rather than taking
    /// whatever happens to be there: the worker is a thread of its own, so a
    /// `try_recv` right after a command is a race. Fails rather than waiting
    /// for ever, so a broken worker is a failed test and not a hung suite.
    fn next_snapshot(messages: &smithay::reexports::calloop::channel::Channel<Message>) -> Message {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            match messages.try_recv() {
                Ok(message) => return message,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the worker never sent the snapshot"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    panic!("the worker's event channel ended before a snapshot")
                }
            }
        }
    }

    /// The one `org.bluez.AgentManager1` method these tests need: what BlueZ
    /// does with an agent. Counts what it was offered and what it accepted, and
    /// can refuse the first offer so the failure path is exercised without a
    /// real BlueZ.
    struct AgentManager {
        attempts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        accepted: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        refuse_first: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    #[zbus::interface(name = "org.bluez.AgentManager1")]
    impl AgentManager {
        fn register_agent(
            &self,
            _agent: zbus::OwnedObjectPath,
            _capability: String,
        ) -> zbus::fdo::Result<()> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            if self.refuse_first.swap(false, Ordering::SeqCst) {
                return Err(zbus::fdo::Error::Failed("no agent for you".to_owned()));
            }
            self.accepted.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    /// A stand-in for the BlueZ daemon: it owns `org.bluez` and answers
    /// `AgentManager1` at the path the worker registers against.
    struct FakeBlueZ {
        _connection: zbus::Connection,
        /// The unique bus name it holds, which is what a registration is
        /// credited to and compared against on the next pairing.
        unique: String,
        attempts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        accepted: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl FakeBlueZ {
        fn start(bus: &TestBus, refuse_first: bool) -> Self {
            Self::start_with_adapter(bus, refuse_first, None)
        }

        /// The same stand-in, also answering the object tree and one
        /// adapter — the halves a restore reads and starts discovery on.
        /// (`FakeTree`/`FakeAdapter` are defined further down; one owner
        /// for `org.bluez` is what makes the calls between peers real.)
        fn start_with_adapter(
            bus: &TestBus,
            refuse_first: bool,
            adapter: Option<Arc<AdapterState>>,
        ) -> Self {
            let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let manager = AgentManager {
                attempts: attempts.clone(),
                accepted: accepted.clone(),
                refuse_first: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(refuse_first)),
            };
            let connection = zbus::block_on(async {
                let mut builder =
                    zbus::connection::Builder::address(bus.address.as_str()).name(BLUEZ);
                builder = builder.serve_at(AGENT_MANAGER_PATH, manager);
                if let Some(state) = adapter.clone() {
                    // Both served objects share the one adapter state, the
                    // way `GetManagedObjects` and `Adapter1` describe the
                    // same radio in the real daemon.
                    builder = builder
                        .serve_at("/", FakeTree(state.clone()))
                        .serve_at("/org/bluez/hci0", FakeAdapter(state));
                }
                builder.build().await
            })
            .expect("a fake BlueZ on the private bus");
            let unique = connection
                .unique_name()
                .expect("the fake owns a unique name")
                .as_str()
                .to_owned();
            Self {
                _connection: connection,
                unique,
                attempts,
                accepted,
            }
        }
    }

    /// A pairing agent BlueZ refused, and one a restarted bluetoothd has
    /// forgotten, must both be offered again on the next pairing.
    ///
    /// Neither used to be: the attempt was marked done before it was made, so
    /// one refusal — or one `systemctl restart bluetooth`, whose agent registry
    /// starts empty — left every later `Pair` going out without an agent, which
    /// BlueZ refuses, for the rest of the session. This drives the real
    /// `Worker::register_agent` against a fake `org.bluez` on a private bus,
    /// with the refusal and the restart as the two failures.
    #[test]
    fn a_refused_or_forgotten_agent_registration_is_offered_again() {
        let Some(bus) = TestBus::start() else {
            eprintln!("skipped: no dbus-daemon to start a private bus with");
            return;
        };
        let count = |n: &std::sync::Arc<std::sync::atomic::AtomicUsize>| n.load(Ordering::SeqCst);

        let daemon = FakeBlueZ::start(&bus, true);
        let (events, _channel) = smithay::reexports::calloop::channel::channel();
        let mut worker = Worker::new(bus.connect(), events);

        // BlueZ refuses the first registration. The attempt must not be
        // remembered as if something had been registered.
        worker.register_agent();
        assert_eq!(count(&daemon.attempts), 1, "the agent was offered once");
        assert_eq!(count(&daemon.accepted), 0, "and refused");

        // The next pairing offers it again, and this time BlueZ takes it.
        worker.register_agent();
        assert_eq!(
            count(&daemon.attempts),
            2,
            "a refused registration is offered again"
        );
        assert_eq!(count(&daemon.accepted), 1);
        // Credited to the daemon that answered, and read after the call: on a
        // bus where `org.bluez` has to be D-Bus-activated, the name read
        // before `RegisterAgent` is `None`, and crediting that left every
        // later pairing offering an agent BlueZ already held. The activation
        // itself needs a real activatable service, but the contract it turns
        // on — the daemon that accepted the registration is the one recorded
        // — is what is pinned here.
        assert_eq!(
            worker.agent.as_ref().map(|name| name.as_str()),
            Some(daemon.unique.as_str()),
            "the registration is credited to the daemon that accepted it"
        );

        // A registration that stands is left alone: picking a second device
        // must not spend a bus round trip re-registering.
        worker.register_agent();
        assert_eq!(
            count(&daemon.attempts),
            2,
            "a standing registration is not offered again"
        );

        // A restarted bluetoothd: the same well-known name, a new daemon, and
        // an agent registry that has never heard of this compositor.
        drop(daemon);
        wait_for_bluez_to_be_free(&bus);
        let restarted = FakeBlueZ::start(&bus, false);
        worker.register_agent();
        assert_eq!(
            count(&restarted.attempts),
            1,
            "a restarted daemon is told about the agent again"
        );
        assert_eq!(count(&restarted.accepted), 1);
        assert_eq!(
            worker.agent.as_ref().map(|name| name.as_str()),
            Some(restarted.unique.as_str()),
            "and the replacement daemon is the one recorded"
        );
    }

    /// A cancellation that arrives while `Pair` is in flight must stop the
    /// action, not be reported as success: `act`'s loop would otherwise go
    /// on to trust and connect a device that was never paired, surfacing a
    /// cancelled pairing to the picker as a connected device.
    ///
    /// The other combinations pass through unchanged: a clean `Pair`
    /// succeeds, and a refused `Pair` fails with BlueZ's own complaint
    /// whether or not it was also cancelled.
    #[test]
    fn a_cancelled_pairing_is_not_a_successful_one() {
        assert_eq!(
            pair_result(Ok(()), true),
            Err("pairing was cancelled".to_owned())
        );
        assert_eq!(pair_result(Ok(()), false), Ok(()));
        assert_eq!(
            pair_result(Err("refused".to_owned()), false),
            Err("refused".to_owned())
        );
        assert_eq!(
            pair_result(Err("refused".to_owned()), true),
            Err("refused".to_owned())
        );
    }

    /// Wrong-device routing regression list. The actions above pin what
    /// verb means which call; these pin that the call names the device the
    /// picker tapped and no other:
    ///
    /// - a device found on the second adapter forgets on the second
    ///   adapter (see `forget_targets_the_devices_own_adapter_not_the_first`);
    /// - an unknown or empty address matches nothing, even with an
    ///   addressless device present (see `unknown_and_empty_addresses_match_no_device`);
    /// - lookup is case-insensitive but not prefix-insensitive, so a
    ///   truncated address cannot reach a device whose address it is a
    ///   prefix of (pinned below);
    /// - the agent authorizes a pairing only for the pending device's path,
    ///   never a device on another adapter that merely shares the address
    ///   spelling (pinned in `the_agent_only_authorizes_the_pairing_that_was_started`);
    /// - a service request is answered for a bonded device by the path BlueZ
    ///   asked about, so a bond on one adapter does not authorize the same
    ///   address on another (pinned in
    ///   `a_bonded_device_may_use_the_profiles_it_was_paired_for`).
    #[test]
    fn a_truncated_address_cannot_reach_its_longer_namesake() {
        let objects: Objects = HashMap::from([(
            path("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF"),
            device("AA:BB:CC:DD:EE:FF", Some("/org/bluez/hci0")),
        )]);
        assert_eq!(find_device(&objects, "AA:BB:CC:DD:EE:F"), None);
        assert_eq!(find_device(&objects, "AA:BB:CC:DD:EE:FF0"), None);
        assert_eq!(find_device(&objects, "AA BB CC DD EE FF"), None);
        // The exact address, in either case, still reaches it.
        assert!(find_device(&objects, "AA:BB:CC:DD:EE:FF").is_some());
        assert!(find_device(&objects, "aa:bb:cc:dd:ee:ff").is_some());
    }

    /// Powering the adapter off ends any discovery this compositor
    /// started, and powering it on does not restart one: discovery is a
    /// picker, not a property of the radio.
    #[test]
    fn power_transitions_end_discovery_only_when_turned_off() {
        assert!(
            !discovering_after_power(true, false),
            "off takes discovery with it"
        );
        assert!(
            discovering_after_power(true, true),
            "on leaves discovery alone"
        );
        assert!(
            !discovering_after_power(false, true),
            "on does not start a scan"
        );
        assert!(!discovering_after_power(false, false));
    }

    /// The gate that keeps a BlueZ signal from reading a tree nobody is
    /// looking at must not swallow the verbs somebody sent by name.
    ///
    /// `watching` starts `false` and only `bluetooth.scan` sets it, so gating
    /// Power and Device on it along with Refresh made every `viewport msg
    /// bluetooth.power|device` silently do nothing unless a picker happened to
    /// be open — the picker's own buttons worked, and the CLI was inert with no
    /// sign that it had been ignored.
    #[test]
    fn only_the_signal_driven_refresh_waits_for_a_picker() {
        assert!(
            Command::Refresh.is_signal_read(),
            "a property change is the read that waits for a picker"
        );
        assert!(
            !Command::Power(None).is_signal_read(),
            "toggling the adapter is a request by name"
        );
        assert!(!Command::Power(Some(true)).is_signal_read());
        assert!(!Command::Power(Some(false)).is_signal_read());
        assert!(
            !Command::Device {
                address: "00:00:00:00:00:00".to_owned(),
                action: "forget".to_owned(),
                pairing: None,
            }
            .is_signal_read(),
            "so is a device action, whatever it asks for"
        );
        assert!(
            !Command::Restore {
                watching: false,
                pairing: None,
            }
            .is_signal_read(),
            "and so is a restore, which stands the agent up"
        );
    }

    /// A panic under the pairing lock must not make the next call panic too.
    ///
    /// The state is shared between the worker thread and the agent object
    /// BlueZ calls, so a panic while either holds it poisons the mutex — and
    /// an `expect` on that lock turns the following `RequestAuthorization`
    /// into a second panic on the bus thread rather than the plain refusal it
    /// should be. Driven through the real agent methods, which is what BlueZ
    /// reaches.
    #[test]
    fn a_poisoned_pairing_lock_refuses_rather_than_panicking() {
        let shared = std::sync::Arc::new(std::sync::Mutex::new(SharedPairing::default()));
        // Poisoned the way a panicking holder poisons it: a panic while the
        // guard is alive, caught here so it does not end the test.
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = shared.lock().expect("an unpoisoned lock");
            panic!("a holder died with the pairing state locked");
        }));
        assert!(died.is_err(), "the holder panicked");
        assert!(shared.is_poisoned(), "and left the lock poisoned");

        let headset = path("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF");
        let agent = PairingAgent(shared.clone());
        assert!(matches!(
            agent.request_authorization(headset.clone()),
            Err(zbus::fdo::Error::Failed(_))
        ));
        assert!(matches!(
            agent.authorize_service(headset, "1101".to_owned()),
            Err(zbus::fdo::Error::Failed(_))
        ));
        // And a cancellation through the same lock returns rather than
        // panicking on its way out.
        agent.cancel();
    }

    /// What a replacement worker is told, and when it needs telling at all.
    ///
    /// The dead thread took three things with it that `Watch(true)` does not
    /// bring back: the agent registration, the pairing state it answered
    /// from, and — when no picker was up — nothing at all, which must not
    /// cost a restore. A picker that is up and no agent yet is the old
    /// `Watch(true)` in new clothes. And a `Watch(true)` that found the
    /// corpse is the picker half itself, so no second one follows it. The
    /// `Arc` identity is the point: the replacement must answer from the
    /// state BlueZ is already calling, not a copy of it.
    #[test]
    fn a_restarted_worker_is_told_what_its_predecessor_knew() {
        let pairing = std::sync::Arc::new(std::sync::Mutex::new(SharedPairing::default()));
        // Agent standing, picker up: both halves, one command.
        let standing = Bluetooth {
            watching: true,
            pairing: Some(pairing.clone()),
            ..Default::default()
        };
        match standing.restore(&Command::Power(None)) {
            Some(Command::Restore {
                watching,
                pairing: sent,
            }) => {
                assert!(watching, "the picker is up");
                let sent = sent.expect("the agent stands");
                assert!(
                    std::sync::Arc::ptr_eq(&sent, &pairing),
                    "the same Arc, not a copy of its contents"
                );
            }
            other => panic!(
                "expected a restore, got {}",
                match other {
                    Some(command) => command.kind().to_owned(),
                    None => "none".to_owned(),
                }
            ),
        }

        // Agent standing, no picker: the restore still goes — it is what
        // stands the agent up, and the idle refreshes that keep its bonds
        // current follow from `pairing.is_some()` on the worker.
        let idle_with_agent = Bluetooth {
            watching: false,
            pairing: Some(pairing.clone()),
            ..Default::default()
        };
        assert!(matches!(
            idle_with_agent.restore(&Command::Power(None)),
            Some(Command::Restore {
                watching: false,
                ..
            })
        ));

        // No agent, picker up: the old watch replay, and only for a command
        // that is not itself the watch.
        let watching_only = Bluetooth {
            watching: true,
            ..Default::default()
        };
        assert!(matches!(
            watching_only.restore(&Command::Power(None)),
            Some(Command::Watch(true))
        ));
        assert!(
            watching_only.restore(&Command::Watch(true)).is_none(),
            "the watch that found the corpse is the restore itself"
        );
        assert!(
            watching_only.restore(&Command::Watch(false)).is_none(),
            "and a close is the stop itself, not a reason to replay a watch"
        );

        // A standing agent found by a `Watch(true)` still gets its agent back,
        // but not the watching half: the `Watch(true)` queued right behind the
        // restore is that half, and doing both opened the picker twice — two
        // `GetManagedObjects`, two snapshots and a second `StartDiscovery`.
        match standing.restore(&Command::Watch(true)) {
            Some(Command::Restore {
                watching,
                pairing: sent,
            }) => {
                assert!(
                    !watching,
                    "the watch itself is the open; the restore must not run it too"
                );
                assert!(sent.is_some(), "the standing agent is still restored");
            }
            other => panic!(
                "expected a restore, got {}",
                match other {
                    Some(command) => command.kind().to_owned(),
                    None => "none".to_owned(),
                }
            ),
        }

        // Nothing to restore: no picker, no agent.
        let quiet = Bluetooth::default();
        assert!(quiet.restore(&Command::Power(None)).is_none());
        assert!(quiet.restore(&Command::Watch(true)).is_none());
    }

    /// The pairing state is made once, here, and never by an action that
    /// cannot pair.
    ///
    /// Made by the worker it would die with the worker — which is the bug
    /// this test pins the absence of: a `pair` or a `connect` (the compound
    /// one, which pairs first) makes it, every later action carries the
    /// same `Arc`, and `forget`/`disconnect`/an unknown verb make none, so
    /// a session that never pairs publishes nothing on the bus.
    #[test]
    fn pairing_state_is_made_once_and_only_by_an_action_that_pairs() {
        let (worker, inbox) = mpsc::channel();
        let mut bluetooth = Bluetooth {
            worker: Some(worker),
            ..Default::default()
        };
        // An action that cannot pair does not make it.
        bluetooth.device("AA:BB:CC:DD:EE:FF".to_owned(), "forget".to_owned());
        match inbox.try_recv() {
            Ok(Command::Device { pairing, .. }) => {
                assert!(pairing.is_none(), "forget does not stand an agent up");
            }
            Ok(other) => panic!("expected the forget, got a {}", other.kind()),
            Err(e) => panic!("expected the forget, got an error: {e}"),
        }
        assert!(bluetooth.pairing.is_none());

        // The first pairing action makes it, and carries it with the command.
        bluetooth.device("AA:BB:CC:DD:EE:FF".to_owned(), "pair".to_owned());
        let made = bluetooth.pairing.clone().expect("pair made the state");
        match inbox.try_recv() {
            Ok(Command::Device { pairing, .. }) => {
                let carried = pairing.expect("the state travels with the command");
                assert!(std::sync::Arc::ptr_eq(&carried, &made));
            }
            Ok(other) => panic!("expected the pair, got a {}", other.kind()),
            Err(e) => panic!("expected the pair, got an error: {e}"),
        }

        // And every later pairing action carries the same one.
        bluetooth.device("11:22:33:44:55:66".to_owned(), "connect".to_owned());
        match inbox.try_recv() {
            Ok(Command::Device { pairing, .. }) => {
                let carried = pairing.expect("the state travels with the command");
                assert!(
                    std::sync::Arc::ptr_eq(&carried, &made),
                    "one state for the session, not one per action"
                );
            }
            Ok(other) => panic!("expected the connect, got a {}", other.kind()),
            Err(e) => panic!("expected the connect, got an error: {e}"),
        }
    }

    /// The worker's own read of the tree must survive the same poison.
    ///
    /// `sync_bonded` runs on every snapshot the worker takes — the picker
    /// refreshes, and every signal while an agent is registered — so an
    /// `expect` there panicked the worker on the first read after the
    /// poisoning and the picker never updated again. Driven through
    /// `Worker::snapshot` with a private bus the read never touches, so
    /// the poisoned lock is the only thing between the call and a snapshot.
    #[test]
    fn a_poisoned_pairing_lock_syncs_rather_than_panicking() {
        let Some(bus) = TestBus::start() else {
            eprintln!("skipped: no dbus-daemon to start a private bus with");
            return;
        };
        let shared = std::sync::Arc::new(std::sync::Mutex::new(SharedPairing::default()));
        // Poisoned the way a panicking holder poisons it: a panic while the
        // guard is alive, caught here so it does not end the test.
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = shared.lock().expect("an unpoisoned lock");
            panic!("a holder died with the pairing state locked");
        }));
        assert!(died.is_err(), "the holder panicked");
        assert!(shared.is_poisoned(), "and left the lock poisoned");

        let (events, _receiver) = smithay::reexports::calloop::channel::channel::<Message>();
        let mut worker = Worker::new(bus.connect(), events);
        worker.pairing = Some(shared.clone());

        let headset = path("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF");
        let objects: Objects =
            HashMap::from([(headset.clone(), bond("AA:BB:CC:DD:EE:FF", true, false))]);
        let _snapshot = worker.snapshot(Some(&objects));

        // The sync recovered the inner value and handed the agent the bond,
        // so a service request for the headset is answered for it.
        let agent = PairingAgent(shared);
        assert!(matches!(
            agent.authorize_service(headset, "1101".to_owned()),
            Ok(())
        ));
    }

    /// A worker that has gone is not kept.
    ///
    /// The sender a dead thread left behind can never deliver anything, so
    /// keeping it made every later picker action a no-op — Bluetooth support
    /// ending for the session with nothing in front of anybody to say so. A
    /// channel with a live receiver must still get the command it was handed,
    /// and the watching state the replacement is told from is remembered even
    /// when there is no worker to tell yet.
    #[test]
    fn a_dead_worker_is_dropped_and_a_live_one_is_kept() {
        let (worker, inbox) = mpsc::channel();
        let mut bluetooth = Bluetooth {
            worker: Some(worker),
            events: None,
            watching: false,
            pairing: None,
        };
        bluetooth.send(Command::Power(Some(true)));
        assert!(matches!(inbox.try_recv(), Ok(Command::Power(Some(true)))));
        assert!(bluetooth.worker.is_some(), "a live worker is kept");

        drop(inbox);
        bluetooth.send(Command::Power(Some(false)));
        assert!(
            bluetooth.worker.is_none(),
            "a worker that had ended must not be kept"
        );

        // A picker that opens and closes without a worker standing up still
        // leaves the state a replacement would be given.
        let mut idle = Bluetooth::default();
        idle.watch(true);
        assert!(idle.watching);
        idle.watch(false);
        assert!(!idle.watching);
    }

    /// The discovery cache is only as good as the adapter behind it. A stop
    /// that found no adapter, or that BlueZ refused, leaves it saying
    /// "discovering"; believing that is what made every later picker open
    /// skip `StartDiscovery` and draw an empty list with no error until the
    /// compositor restarted. So the cache is kept only while the adapter
    /// reports a scan, and dropped in that direction alone: the radio being
    /// busy with another program's scan is not this picker's scan to stop,
    /// and clearing the cache for it would have this compositor claiming a
    /// scan it never started.
    #[test]
    fn a_cached_discovery_is_dropped_when_the_adapter_has_none_running() {
        assert!(
            discovery_stale(true, false),
            "a stop that failed or found no adapter leaves nothing behind"
        );
        assert!(
            !discovery_stale(true, true),
            "a scan that is really there is kept"
        );
        assert!(
            !discovery_stale(false, true),
            "another program's scan is not this compositor's"
        );
        assert!(!discovery_stale(false, false));
    }

    /// A BlueZ of this test's own: a private bus, an adapter that answers as
    /// the real one does, and a worker talking to both.
    ///
    /// A bus of its own, for the reason `tests/remote_desktop.rs` gives: a
    /// test that claimed `org.bluez` on the developer's bus would be fighting
    /// the desktop it is running on. `None` where there is no `dbus-daemon` to
    /// start, which the caller reports rather than passing quietly.
    struct FakeBluez {
        /// Served objects die with this connection, and the worker's
        /// connection dies with the bus: all three are held only for their
        /// lifetimes, hence the names.
        _serve: crate::dbus::sync::Connection,
        worker: Worker,
        /// What the fake was asked to do, across the two served objects and
        /// the assertions.
        state: Arc<AdapterState>,
        _bus: Bus,
    }

    /// A private message bus, killed on drop: these run in one process, and a
    /// failed test unwinds through here rather than leaving a daemon behind.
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
        /// Start one, or say why not. The address is the first line the daemon
        /// prints, which it does as soon as it is listening — so reading it is
        /// also the wait for the socket to exist.
        fn start() -> Option<Self> {
            let mut child = std::process::Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .ok()?;
            let stdout = child.stdout.take()?;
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
    }

    /// What the fake adapter has been asked to do, and what it claims to be
    /// doing. Shared by the served objects rather than owned by any one of
    /// them: `GetManagedObjects` describes the adapter, `Adapter1` is the
    /// adapter, and `Device1` is asked about the device the worker acts on.
    #[derive(Default)]
    struct AdapterState {
        discovering: AtomicBool,
        starts: AtomicUsize,
        stops: AtomicUsize,
        /// How many `GetManagedObjects` calls reached the fake. The tree is
        /// one bus round trip, so a count pins the paths that must not spend
        /// a second one (a duplicate fetch behind a tree already in hand or a
        /// read that failed).
        fetches: AtomicUsize,
        /// What `Adapter1.Powered` reads and writes; false until a test says
        /// otherwise, which is the same as the property being absent from a
        /// snapshot.
        powered: AtomicBool,
        /// Refuse the `Powered` property read the way a daemon that vanished
        /// or wedged does: a toggle must report that rather than read it as
        /// an unpowered radio.
        refuse_powered_read: AtomicBool,
        /// Refuse `StopDiscovery` without clearing the scan, the way BlueZ
        /// refuses one for a discovery that has already ended.
        refuse_stop: AtomicBool,
        /// Whether `GetManagedObjects` still lists an adapter at all — an
        /// unplugged radio, or one `rfkill` has taken away.
        plugged: AtomicBool,
        /// The fake device `Worker::act` talks to, which has to be in the
        /// tree or `find_device` has nothing to route to. `None` is a
        /// machine with a radio and nothing near it.
        device: Option<DeviceState>,
        /// Asks of the fake device, in the order they arrived: a pair, a
        /// connect, a forget, a trust set. The act/call routing under test
        /// is exactly this order, counted from the far side of the bus.
        calls: std::sync::Mutex<Vec<String>>,
    }

    /// The one device the fake pretends BlueZ knows: the headset the
    /// picker tapped. `address` is what the picker named it by, `paired`
    /// what `act` reads off the device itself before it lays out the calls.
    struct DeviceState {
        address: &'static str,
        alias: &'static str,
        path: &'static str,
        paired: AtomicBool,
        trusted: AtomicBool,
        connected: AtomicBool,
        refuse_pair: AtomicBool,
    }

    impl DeviceState {
        /// A device BlueZ has never heard of pairing with, so `connect`
        /// expands to the compound Pair + Trust + Connect.
        fn unpaired() -> Self {
            Self {
                address: "AA:BB:CC:DD:EE:FF",
                alias: "headset",
                path: "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF",
                paired: AtomicBool::new(false),
                trusted: AtomicBool::new(false),
                connected: AtomicBool::new(false),
                refuse_pair: AtomicBool::new(false),
            }
        }
    }

    struct FakeAdapter(Arc<AdapterState>);

    #[zbus::interface(name = "org.bluez.Adapter1")]
    impl FakeAdapter {
        fn start_discovery(&self) {
            self.0.starts.fetch_add(1, Ordering::Relaxed);
            self.0.discovering.store(true, Ordering::Relaxed);
        }

        fn stop_discovery(&self) -> zbus::fdo::Result<()> {
            self.0.stops.fetch_add(1, Ordering::Relaxed);
            if self.0.refuse_stop.load(Ordering::Relaxed) {
                return Err(zbus::fdo::Error::Failed("Not Ready".to_owned()));
            }
            self.0.discovering.store(false, Ordering::Relaxed);
            Ok(())
        }

        #[zbus(property)]
        fn discovering(&self) -> bool {
            self.0.discovering.load(Ordering::Relaxed)
        }

        #[zbus(property)]
        fn powered(&self) -> zbus::fdo::Result<bool> {
            if self.0.refuse_powered_read.load(Ordering::Relaxed) {
                return Err(zbus::fdo::Error::Failed(
                    "Powered could not be read".to_owned(),
                ));
            }
            Ok(self.0.powered.load(Ordering::Relaxed))
        }

        #[zbus(property)]
        fn set_powered(&self, powered: bool) -> zbus::fdo::Result<()> {
            self.0.powered.store(powered, Ordering::Relaxed);
            Ok(())
        }
    }

    struct FakeTree(Arc<AdapterState>);

    #[zbus::interface(name = "org.freedesktop.DBus.ObjectManager")]
    impl FakeTree {
        /// The whole tree the worker reads: one adapter, and the fake
        /// device when this BlueZ has one.
        fn get_managed_objects(&self) -> Objects {
            self.0.fetches.fetch_add(1, Ordering::Relaxed);
            let mut objects = Objects::new();
            if !self.0.plugged.load(Ordering::Relaxed) {
                return objects;
            }
            let mut properties = HashMap::new();
            properties.insert(
                "Discovering".to_owned(),
                zbus::OwnedVariant::from(self.0.discovering.load(Ordering::Relaxed)),
            );
            properties.insert(
                "Powered".to_owned(),
                zbus::OwnedVariant::from(self.0.powered.load(Ordering::Relaxed)),
            );
            objects.insert(
                path("/org/bluez/hci0"),
                HashMap::from([("org.bluez.Adapter1".to_owned(), properties)]),
            );
            if let Some(device) = &self.0.device {
                objects.insert(path(device.path), device.interfaces());
            }
            objects
        }
    }

    impl DeviceState {
        /// This device as `GetManagedObjects` carries it: the `Device1`
        /// properties the worker reads — the address the picker named it
        /// by, the adapter it was found on, and the flags a row is drawn
        /// from.
        fn interfaces(&self) -> Interfaces {
            interface(
                "org.bluez.Device1",
                &[
                    ("Address", v_text(self.address)),
                    ("Alias", v_text(self.alias)),
                    ("Adapter", v_object_path("/org/bluez/hci0")),
                    ("Paired", v_flag(self.paired.load(Ordering::Relaxed))),
                    ("Trusted", v_flag(self.trusted.load(Ordering::Relaxed))),
                    ("Connected", v_flag(self.connected.load(Ordering::Relaxed))),
                ],
            )
        }
    }

    /// An object-path property as `GetManagedObjects` carries it.
    fn v_object_path(value: &str) -> zbus::OwnedVariant {
        zbus::OwnedVariant::try_from(zbus::Variant::from(zbus::ObjectPath::from_str_unchecked(
            value,
        )))
        .expect("an object-path variant")
    }

    /// The fake `Device1`: every call the worker can be asked to make,
    /// counted in arrival order in the shared state, with `Pair` able to
    /// be refused the way BlueZ refuses one that went wrong.
    struct FakeDevice(Arc<AdapterState>);

    #[zbus::interface(name = "org.bluez.Device1")]
    impl FakeDevice {
        fn pair(&self) -> zbus::fdo::Result<()> {
            self.0.note("pair");
            let device = self.0.device.as_ref().expect("a fake device");
            if device.refuse_pair.load(Ordering::Relaxed) {
                return Err(zbus::fdo::Error::Failed("pairing refused".to_owned()));
            }
            device.paired.store(true, Ordering::Relaxed);
            Ok(())
        }

        fn connect(&self) -> zbus::fdo::Result<()> {
            self.0.note("connect");
            self.0
                .device
                .as_ref()
                .expect("a fake device")
                .connected
                .store(true, Ordering::Relaxed);
            Ok(())
        }

        fn disconnect(&self) -> zbus::fdo::Result<()> {
            self.0.note("disconnect");
            self.0
                .device
                .as_ref()
                .expect("a fake device")
                .connected
                .store(false, Ordering::Relaxed);
            Ok(())
        }

        #[zbus(property)]
        fn paired(&self) -> bool {
            self.0
                .device
                .as_ref()
                .expect("a fake device")
                .paired
                .load(Ordering::Relaxed)
        }

        #[zbus(property)]
        fn trusted(&self) -> bool {
            self.0
                .device
                .as_ref()
                .expect("a fake device")
                .trusted
                .load(Ordering::Relaxed)
        }

        #[zbus(property)]
        fn set_trusted(&self, trusted: bool) -> zbus::fdo::Result<()> {
            self.0.note(&format!("set-trusted:{trusted}"));
            self.0
                .device
                .as_ref()
                .expect("a fake device")
                .trusted
                .store(trusted, Ordering::Relaxed);
            Ok(())
        }
    }

    impl AdapterState {
        fn note(&self, call: &str) {
            self.calls
                .lock()
                .expect("the call log")
                .push(call.to_owned());
        }

        /// The device calls, in the order they arrived on the bus.
        fn calls(&self) -> Vec<String> {
            self.calls.lock().expect("the call log").clone()
        }
    }

    struct FakeBluezDevice {
        _serve: crate::dbus::sync::Connection,
        worker: Worker,
        state: Arc<AdapterState>,
        _bus: Bus,
    }

    fn fake_bluez() -> Option<FakeBluez> {
        use crate::dbus::sync::connection::BuildBlocking as _;
        use crate::dbus::sync::ObjectServerExt as _;

        let bus = Bus::start()?;
        let state = Arc::new(AdapterState {
            plugged: AtomicBool::new(true),
            ..AdapterState::default()
        });

        // The fake is served on a connection of its own, so the worker's calls
        // are real calls between two peers on the bus rather than ones zbus
        // could answer without it.
        let serve = crate::dbus::sync::connection::Builder::address(bus.address.as_str())
            .build_blocking()
            .ok()?;
        zbus::block_on(serve.request_name("org.bluez")).ok()?;
        serve
            .object_server()
            .at_blocking(path("/"), FakeTree(state.clone()))
            .ok()?;
        serve
            .object_server()
            .at_blocking(path("/org/bluez/hci0"), FakeAdapter(state.clone()))
            .ok()?;

        // The client is built the way the worker builds its own: under a
        // method timeout, so the abandoned thread this test leaves inside
        // the hanging call is collected by it rather than living for the
        // rest of the suite.
        let client = crate::dbus::sync::connection::Builder::address(bus.address.as_str())
            .method_timeout(CALL_TIMEOUT)
            .build_blocking()
            .ok()?;
        // Nothing here is sent a snapshot, and a sender with no receiver is
        // allowed to send into nothing.
        let (events, _) = smithay::reexports::calloop::channel::channel::<Message>();
        Some(FakeBluez {
            _serve: serve,
            worker: Worker::new(client, events),
            state,
            _bus: bus,
        })
    }

    /// A BlueZ of this test's own with the one device served on it as a
    /// real `Device1` object, so `Worker::act`'s routing — which address
    /// becomes which object, which calls in which order — is exercised
    /// over the bus rather than decided on paper. `device` is the one
    /// device the tree carries.
    fn fake_bluez_with_device(device: DeviceState) -> Option<FakeBluezDevice> {
        use crate::dbus::sync::connection::BuildBlocking as _;
        use crate::dbus::sync::ObjectServerExt as _;

        let bus = Bus::start()?;
        let device_path = device.path;
        let state = Arc::new(AdapterState {
            plugged: AtomicBool::new(true),
            device: Some(device),
            ..AdapterState::default()
        });

        let serve = crate::dbus::sync::connection::Builder::address(bus.address.as_str())
            .build_blocking()
            .ok()?;
        zbus::block_on(serve.request_name("org.bluez")).ok()?;
        serve
            .object_server()
            .at_blocking(path("/"), FakeTree(state.clone()))
            .ok()?;
        serve
            .object_server()
            .at_blocking(path("/org/bluez/hci0"), FakeAdapter(state.clone()))
            .ok()?;
        serve
            .object_server()
            .at_blocking(path(device_path), FakeDevice(state.clone()))
            .ok()?;

        let client = crate::dbus::sync::connection::Builder::address(bus.address.as_str())
            .build_blocking()
            .ok()?;
        let (events, _) = smithay::reexports::calloop::channel::channel::<Message>();
        Some(FakeBluezDevice {
            _serve: serve,
            worker: Worker::new(client, events),
            state,
            _bus: bus,
        })
    }

    /// The act/call routing, counted from the far side of the bus.
    ///
    /// `Worker::act` had no fake `Device1` to talk to: the verbs were pinned
    /// as a table (`each_action_asks_bluez_for_the_right_calls`) and the
    /// pairing permission pinned on `SharedPairing`, but nothing between
    /// them — that `act` actually finds the device by the address the
    /// picker sent, reads `Paired` off the device itself, and issues the
    /// calls in the order `calls` lays out, stopping at a refused `Pair`
    /// rather than going on to trust and connect.
    #[test]
    fn act_reaches_the_device_the_picker_named() {
        let Some(mut fake) = fake_bluez_with_device(DeviceState::unpaired()) else {
            eprintln!("skipped: no dbus-daemon to start");
            return;
        };
        let device = fake.state.device.as_ref().expect("a fake device");

        // `connect` on an unpaired device is the compound form: pair,
        // trust so BlueZ brings it back on its own, then connect — in
        // that order, or connecting first fails and trusting after
        // connecting leaves a headset to re-pair tomorrow.
        assert_eq!(fake.worker.act("AA:BB:CC:DD:EE:FF", "connect"), Ok(()));
        assert_eq!(
            fake.state.calls(),
            ["pair", "set-trusted:true", "connect"],
            "an unpaired connect pairs, trusts, then connects"
        );
        assert!(device.paired.load(Ordering::Relaxed));
        assert!(device.trusted.load(Ordering::Relaxed));
        assert!(device.connected.load(Ordering::Relaxed));

        // `disconnect` asks for nothing but the disconnect.
        assert_eq!(fake.worker.act("AA:BB:CC:DD:EE:FF", "disconnect"), Ok(()));
        assert_eq!(
            fake.state.calls(),
            ["pair", "set-trusted:true", "connect", "disconnect"]
        );
        assert!(!device.connected.load(Ordering::Relaxed));

        // A verb that is not in the documented set never reaches the bus.
        let before = fake.state.calls().len();
        assert!(fake.worker.act("AA:BB:CC:DD:EE:FF", "bogus").is_err());
        assert_eq!(
            fake.state.calls().len(),
            before,
            "an undocumented verb must not reach Device1"
        );

        // An address nobody has is refused before anything is asked.
        assert!(fake.worker.act("00:00:00:00:00:00", "connect").is_err());
        assert_eq!(fake.state.calls().len(), before);
    }

    /// A refused `Pair` ends the action: no trust, no connect afterwards.
    ///
    /// The compound `connect` asks in order, and a failure in the pairing
    /// is fatal to the action — connecting, or claiming a pairing BlueZ
    /// refused, after it would be doing the second half of a sentence
    /// whose first half failed. Counted on the fake device, so what is
    /// pinned is that the calls stop, not just that the result is an Err.
    #[test]
    fn a_refused_pair_stops_the_connect_before_it_starts() {
        let mut device = DeviceState::unpaired();
        device.refuse_pair = AtomicBool::new(true);
        let Some(mut fake) = fake_bluez_with_device(device) else {
            eprintln!("skipped: no dbus-daemon to start");
            return;
        };

        assert!(fake.worker.act("AA:BB:CC:DD:EE:FF", "connect").is_err());
        assert_eq!(
            fake.state.calls(),
            ["pair"],
            "a refused Pair reaches no Trust and no Connect"
        );
        let device = fake.state.device.as_ref().expect("a fake device");
        assert!(!device.paired.load(Ordering::Relaxed));
        assert!(!device.connected.load(Ordering::Relaxed));
    }

    /// A stop that leaves nothing running must not cost the next open its
    /// scan: `set_discovery` used to return early on `self.discovering` alone,
    /// so a close whose stop BlueZ refused — or whose adapter had gone — left
    /// the cache saying "discovering" and every later open skipped
    /// `StartDiscovery` without an error, drawing an empty list until the
    /// compositor restarted.
    ///
    /// The calls are counted on a BlueZ of this test's own, so this is the
    /// sequence of calls issued rather than a decision read back to itself.
    #[test]
    fn a_stop_that_left_nothing_running_does_not_cost_the_next_open_its_scan() {
        let Some(mut fake) = fake_bluez() else {
            eprintln!("skipped: no dbus-daemon to start");
            return;
        };

        // Open: the first scan is this compositor's.
        assert_eq!(fake.worker.set_discovery(Tree::Unread, Some(true)), Ok(()));
        assert_eq!(fake.state.starts.load(Ordering::Relaxed), 1);
        assert!(fake.state.discovering.load(Ordering::Relaxed));

        // A stop BlueZ refuses — the scan ended between the read that said it
        // was running and the call that would have ended it — returns Err and
        // clears nothing. The scan is gone all the same.
        fake.state.refuse_stop.store(true, Ordering::Relaxed);
        assert!(fake
            .worker
            .set_discovery(Tree::Unread, Some(false))
            .is_err());
        assert_eq!(fake.state.stops.load(Ordering::Relaxed), 1);
        fake.state.discovering.store(false, Ordering::Relaxed);
        fake.state.refuse_stop.store(false, Ordering::Relaxed);

        // So the reopen has to start a scan of its own instead of believing
        // the cache: that belief is the bug, and the empty list it draws has
        // nothing on it to say why.
        assert_eq!(fake.worker.set_discovery(Tree::Unread, Some(true)), Ok(()));
        assert_eq!(
            fake.state.starts.load(Ordering::Relaxed),
            2,
            "the reopened picker must issue StartDiscovery"
        );

        // The other way a stop leaves nothing behind: the radio was unplugged
        // between the open and the close, so there was no adapter to send the
        // stop to at all.
        fake.state.plugged.store(false, Ordering::Relaxed);
        fake.state.discovering.store(false, Ordering::Relaxed);
        assert_eq!(fake.worker.set_discovery(Tree::Unread, Some(false)), Ok(()));
        fake.state.plugged.store(true, Ordering::Relaxed);
        assert_eq!(fake.worker.set_discovery(Tree::Unread, Some(true)), Ok(()));
        assert_eq!(
            fake.state.starts.load(Ordering::Relaxed),
            3,
            "the reopen after the adapter came back must scan"
        );
    }

    /// The tree is read once per action: a tree already in hand with no
    /// adapter, and a read that did not answer, are both answers from the bus
    /// — neither is worth a second `GetManagedObjects` through `self.adapter()`.
    #[test]
    fn set_discovery_does_not_refetch_a_tree_it_has_or_a_read_that_failed() {
        let Some(mut fake) = fake_bluez() else {
            eprintln!("skipped: no dbus-daemon to start");
            return;
        };
        let fetches = |state: &AdapterState| state.fetches.load(Ordering::Relaxed);

        // A tree the caller passed that has no adapter in it: the call already
        // has its answer.
        let no_adapter: Objects = HashMap::new();
        assert_eq!(
            fake.worker
                .set_discovery(Tree::Known(&no_adapter), Some(true)),
            Err("there is no Bluetooth adapter".to_owned())
        );
        assert_eq!(fetches(&fake.state), 0, "the tree in hand is believed");

        // The caller's read failed or timed out: the bus has already been
        // asked and gave no tree.
        assert_eq!(
            fake.worker.set_discovery(Tree::Unanswered, Some(true)),
            Err("there is no Bluetooth adapter".to_owned())
        );
        assert_eq!(
            fetches(&fake.state),
            0,
            "a read that did not answer is not asked again"
        );

        // With nothing read yet, the adapter lookup may still read once.
        assert_eq!(fake.worker.set_discovery(Tree::Unread, Some(true)), Ok(()));
        assert_eq!(fetches(&fake.state), 1, "one read, when there is no tree");
    }

    /// A `Powered` read that fails is a failure, not `false`: taking silence
    /// for an unpowered radio turned `set_power(None)` into an unconditional
    /// `Powered = true` write, reported as success.
    #[test]
    fn a_failed_powered_read_is_not_taken_for_off() {
        let Some(mut fake) = fake_bluez() else {
            eprintln!("skipped: no dbus-daemon to start");
            return;
        };

        // An honest toggle reads what the adapter says and writes the reverse.
        fake.state.powered.store(false, Ordering::Relaxed);
        assert_eq!(fake.worker.set_power(None), Ok(()));
        assert!(fake.state.powered.load(Ordering::Relaxed), "off toggles on");

        // A read that fails says nothing about the radio. Before the fix it
        // read as `false`, so the toggle wrote `Powered = true` and returned
        // `Ok` for a request no daemon had answered.
        fake.state.powered.store(false, Ordering::Relaxed);
        fake.state
            .refuse_powered_read
            .store(true, Ordering::Relaxed);
        assert!(
            fake.worker.set_power(None).is_err(),
            "the failed read is the toggle's failure"
        );
        assert!(
            !fake.state.powered.load(Ordering::Relaxed),
            "and no Powered = true write is made on its back"
        );
    }

    /// The connection's `method_timeout` is a backstop, not a deadline of its
    /// own.
    ///
    /// zbus applies it to every call made on the connection, so a value
    /// shorter than a deadline the worker sets is what actually ends that
    /// call. Fifteen seconds sat under the pairing deadline of sixty: `Pair`
    /// and `Connect` were cut off while the worker was still waiting, the
    /// sixty was unreachable, and every pairing that legitimately took longer
    /// than a read failed with the abandoned thread killed before BlueZ
    /// answered.
    #[test]
    fn the_connection_bound_outlasts_every_deadline_the_worker_sets() {
        assert!(
            CALL_TIMEOUT > LONG_CALL_TIMEOUT,
            "the connection must not end a pairing before the worker's own deadline does: \
             CALL_TIMEOUT {CALL_TIMEOUT:?}, LONG_CALL_TIMEOUT {LONG_CALL_TIMEOUT:?}"
        );
        assert!(
            CALL_TIMEOUT > BUS_TIMEOUT,
            "nor a short call before its four seconds are up"
        );
    }

    /// A BlueZ that accepts the call and never answers must not park the
    /// sole worker: the picker-close stop queued behind the hung call, and
    /// discovery kept transmitting unseen for as long as it lasted.
    ///
    /// The fake adapter's `StartDiscovery` blocks until released, so the
    /// worker's call is in flight when the deadline fires. Driven through
    /// `set_discovery` itself, since that is where a picker open and close
    /// both reach the bus: without the deadline this test does not fail,
    /// it hangs, which is the bug. The release is told to the fake only
    /// after the join below, so its handler is still waiting when the
    /// deadline fires and finishes afterwards, landing its late answer
    /// nowhere harmful.
    #[test]
    fn a_bluez_that_never_answers_times_out_instead_of_parking_the_worker() {
        use crate::dbus::sync::connection::BuildBlocking as _;
        use crate::dbus::sync::ObjectServerExt as _;

        // A hanging stand-in for the adapter: entered, then waiting.
        struct HangState {
            entered: AtomicBool,
            release: AtomicBool,
        }

        struct HangAdapter(Arc<HangState>);

        #[zbus::interface(name = "org.bluez.Adapter1")]
        impl HangAdapter {
            fn start_discovery(&self) {
                self.0.entered.store(true, Ordering::Relaxed);
                while !self.0.release.load(Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }

            #[zbus(property)]
            fn discovering(&self) -> bool {
                true
            }
        }

        struct HangTree;

        #[zbus::interface(name = "org.freedesktop.DBus.ObjectManager")]
        impl HangTree {
            fn get_managed_objects(&self) -> Objects {
                let properties =
                    HashMap::from([("Discovering".to_owned(), zbus::OwnedVariant::from(true))]);
                HashMap::from([(
                    path("/org/bluez/hci0"),
                    HashMap::from([("org.bluez.Adapter1".to_owned(), properties)]),
                )])
            }
        }

        let Some(bus) = Bus::start() else {
            eprintln!("skipped: no dbus-daemon to start");
            return;
        };
        let hang = Arc::new(HangState {
            entered: AtomicBool::new(false),
            release: AtomicBool::new(false),
        });

        let serve = crate::dbus::sync::connection::Builder::address(bus.address.as_str())
            .build_blocking()
            .expect("the fake's connection");
        zbus::block_on(serve.request_name("org.bluez")).expect("the fake owns org.bluez");
        serve
            .object_server()
            .at_blocking(path("/"), HangTree)
            .expect("the tree is served");
        serve
            .object_server()
            .at_blocking(path("/org/bluez/hci0"), HangAdapter(hang.clone()))
            .expect("the adapter is served");

        let client = crate::dbus::sync::connection::Builder::address(bus.address.as_str())
            .method_timeout(CALL_TIMEOUT)
            .build_blocking()
            .expect("the worker's connection");
        let (events, _) = smithay::reexports::calloop::channel::channel::<Message>();
        let mut worker = Worker::new(client, events);

        // The hanging call is driven from a side thread: the assertion is
        // that it is still bounded, not that it returns on this thread.
        let started = std::time::Instant::now();
        let result = std::thread::scope(|scope| {
            let worker_ref = &mut worker;
            let handle = scope.spawn(move || worker_ref.set_discovery(Tree::Unread, Some(true)));
            // Wait until the fake is inside the call, so the timeout runs
            // against a call that is genuinely in flight.
            let entered_by = started + std::time::Duration::from_secs(5);
            while !hang.entered.load(Ordering::Relaxed) {
                assert!(
                    std::time::Instant::now() < entered_by,
                    "the hanging call was never entered"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            // Join first, release second: the fake is still waiting when
            // the deadline fires, so the bounded call genuinely times out
            // rather than finding a willing answer the moment it arrives.
            let joined = handle.join();
            hang.release.store(true, Ordering::Relaxed);
            joined.expect("the bounded call returns")
        });
        let elapsed = started.elapsed();

        assert!(
            result.is_err(),
            "an unanswered StartDiscovery is a failure, not a success: {result:?}"
        );
        assert!(
            elapsed < BUS_TIMEOUT + std::time::Duration::from_secs(5),
            "the worker gave up promptly rather than parking: {elapsed:?}"
        );
        assert!(
            !worker.discovering,
            "a timed-out start must not be cached as discovering"
        );
    }

    /// A page that dies never sends the stop, so the compositor has to send it
    /// for them.
    ///
    /// `forget_picker` is the compositor's half of what `bluetooth.scan
    /// enabled=false` is: the worker hears exactly the command the picker's
    /// own close would have delivered. And a session that never opened a
    /// picker must not stand a bus connection up to have nothing stopped —
    /// nor must a stop that finds its worker already gone: a dead worker is
    /// not scanning, so a replacement started for the stop would be a whole
    /// thread and system bus connection delivering a command that acted on
    /// nothing. The events channel is a live one, so a restart here would be
    /// made rather than skipped for want of somewhere to send snapshots.
    #[test]
    fn forgetting_a_picker_sends_the_stop_without_starting_a_worker() {
        let (commands, inbox) = mpsc::channel();
        let mut running = Bluetooth {
            worker: Some(commands),
            events: None,
            watching: true,
            pairing: None,
        };
        running.forget_picker();
        assert!(
            matches!(inbox.try_recv(), Ok(Command::Watch(false))),
            "the worker must be told to stop the scan it is running"
        );

        let mut never_started = Bluetooth::default();
        never_started.forget_picker();
        assert!(
            never_started.worker.is_none(),
            "a scan nobody started must not be what stands a worker up"
        );

        // The worker died while a picker was open, and now the page that
        // opened it has gone too. There is nothing left to stop.
        let (dead, dead_inbox) = mpsc::channel();
        drop(dead_inbox);
        let (events, _messages) = smithay::reexports::calloop::channel::channel::<Message>();
        let mut gone = Bluetooth {
            worker: Some(dead),
            events: Some(events),
            watching: true,
            pairing: None,
        };
        gone.forget_picker();
        assert!(
            gone.worker.is_none(),
            "a stop is not worth a worker thread and a bus connection of its own"
        );
        assert!(
            !gone.watching,
            "and the stop is still remembered for the worker that comes next"
        );
    }

    /// What a replacement worker is worth starting for.
    ///
    /// Every command the compositor sends by name is somebody's request —
    /// a picker opening, a power toggle, a device action — except the stop,
    /// which has nothing to do on a worker that has already ended. The
    /// pairing state is not part of this: [`Bluetooth::send`] treats a
    /// `restore` of `Some` as reason enough on its own, because a standing
    /// agent is work a replacement has to pick up whatever brought it here.
    #[test]
    fn only_the_stop_has_nothing_for_a_replacement_to_do() {
        assert!(
            !worth_a_replacement(&Command::Watch(false)),
            "a worker that ended is not scanning anything to stop"
        );
        assert!(
            worth_a_replacement(&Command::Watch(true)),
            "an opening picker is waiting on a scan"
        );
        assert!(
            worth_a_replacement(&Command::Power(None)),
            "a radio toggle is somebody's request"
        );
        assert!(
            worth_a_replacement(&Command::Device {
                address: "AA:BB:CC:DD:EE:FF".to_owned(),
                action: "pair".to_owned(),
                pairing: None,
            }),
            "so is a device action"
        );
    }

    /// A named command's failure with no picker open is said in the log and
    /// nowhere else.
    ///
    /// It used to sit in the worker's `error` until the next picker open read
    /// it — `snapshot` puts it in the snapshot the open sends — so a refusal
    /// of an action from earlier was drawn as that open's own failure, before
    /// the open had asked BlueZ anything. The two are told apart by what the
    /// open's snapshot says: the fake radio is there and discovered, and the
    /// only error it may carry is one of its own.
    #[test]
    fn an_idle_commands_failure_does_not_haunt_the_next_open() {
        let Some(bus) = TestBus::start() else {
            eprintln!("skipped: no dbus-daemon to start a private bus with");
            return;
        };
        let state = Arc::new(AdapterState {
            plugged: AtomicBool::new(true),
            ..AdapterState::default()
        });
        let _daemon = FakeBlueZ::start_with_adapter(&bus, false, Some(state.clone()));
        let (events, messages) = smithay::reexports::calloop::channel::channel::<Message>();
        let (commands, inbox) = mpsc::channel();

        std::thread::scope(|scope| {
            let worker = Worker::new(bus.connect(), events);
            scope.spawn(move || worker.run(&inbox));
            // A verb no picker may send, refused on the worker before the bus
            // is touched — with no picker open to draw the refusal.
            let _ = commands.send(Command::Device {
                address: "AA:BB:CC:DD:EE:FF".to_owned(),
                action: "levitate".to_owned(),
                pairing: None,
            });
            // Then the picker opens. Dropping the last sender is what ends
            // the worker's run, so the scope can join it below.
            let _ = commands.send(Command::Watch(true));
            drop(commands);
        });

        // The list the open draws, from the read it makes before anything is
        // asked of the adapter: the idle refusal must not be in it.
        let Message::Snapshot(opened) = next_snapshot(&messages);
        assert!(opened.available, "the fake radio is there to draw");
        assert_eq!(
            opened.error, None,
            "an idle command's failure must not be drawn as the open's own"
        );

        // Then the read that follows `StartDiscovery`, which is this open's
        // own state — and still carries no failure, since it had none.
        let Message::Snapshot(scanning) = next_snapshot(&messages);
        assert!(scanning.discovering, "the open's scan is running");
        assert_eq!(scanning.error, None);
        assert_eq!(
            state.starts.load(Ordering::Relaxed),
            1,
            "the open reached the adapter"
        );
    }

    /// A dead worker replaced by the picker opening runs the open once, even
    /// with a pairing agent standing: the restore stands the agent up and the
    /// `Watch(true)` that found the corpse does the read, snapshot and
    /// `StartDiscovery` — not the restore's watching half as well as the watch.
    #[test]
    fn a_replacement_opened_by_the_watch_runs_the_open_once() {
        let Some(bus) = TestBus::start() else {
            eprintln!("skipped: no dbus-daemon to start a private bus with");
            return;
        };
        let state = Arc::new(AdapterState {
            plugged: AtomicBool::new(true),
            ..AdapterState::default()
        });
        let _daemon = FakeBlueZ::start_with_adapter(&bus, false, Some(state.clone()));
        let (events, messages) = smithay::reexports::calloop::channel::channel::<Message>();
        let (commands, inbox) = mpsc::channel();
        let pairing = Arc::new(std::sync::Mutex::new(SharedPairing::default()));

        // What `Bluetooth::send` queues for a dead worker found by a
        // `Watch(true)` with an agent standing: the restore first, then the
        // command itself.
        let restore = Bluetooth {
            watching: true,
            pairing: Some(pairing.clone()),
            ..Default::default()
        }
        .restore(&Command::Watch(true))
        .expect("a standing agent gets a restore");

        std::thread::scope(|scope| {
            let worker = Worker::new(bus.connect(), events);
            scope.spawn(move || worker.run(&inbox));
            let _ = commands.send(restore);
            let _ = commands.send(Command::Watch(true));
            drop(commands);
        });

        // The open's first snapshot, then the one the scan changed.
        let Message::Snapshot(opened) = next_snapshot(&messages);
        assert!(opened.available, "the fake radio is there to draw");
        assert!(!opened.discovering, "the open before StartDiscovery");
        let Message::Snapshot(scanning) = next_snapshot(&messages);
        assert!(scanning.discovering, "and the scan the open started");
        assert_eq!(
            state.starts.load(Ordering::Relaxed),
            1,
            "the open starts discovery once"
        );
        // One read seeds the agent's bonds and two are the open's (the list,
        // and the state after StartDiscovery). A restore that also ran the
        // watching half would add two more reads and two snapshots before the
        // watch's own.
        assert_eq!(
            state.fetches.load(Ordering::Relaxed),
            3,
            "the replacement's open reads the tree once, not twice"
        );
    }

    /// A replacement worker stands the agent up again, republishes it, and
    /// restores a watching picker's discovery — all from the one pairing
    /// `Arc` the compositor kept.
    ///
    /// Driven against a private bus whose fake BlueZ counts what it was
    /// offered, so the sequence is the calls issued rather than a decision
    /// read back to itself. Two fresh workers stand in for the two deaths:
    /// the first is the standing worker registering, the second the
    /// replacement registering the same state on its own connection. The
    /// refusal in between is the retry the `published` flag exists for: a
    /// registration BlueZ refused must re-offer without re-publishing, which
    /// zbus would refuse outright.
    #[test]
    fn a_replacement_worker_restores_the_agent_and_the_scan() {
        let Some(bus) = TestBus::start() else {
            eprintln!("skipped: no dbus-daemon to start a private bus with");
            return;
        };
        let count = |n: &std::sync::Arc<std::sync::atomic::AtomicUsize>| n.load(Ordering::SeqCst);

        // One fake owning `org.bluez`, answering the manager, the tree and
        // the adapter the restore reads and scans on.
        let state = Arc::new(AdapterState {
            plugged: AtomicBool::new(true),
            ..AdapterState::default()
        });
        let daemon = FakeBlueZ::start_with_adapter(&bus, true, Some(state.clone()));

        let (events, _) = smithay::reexports::calloop::channel::channel::<Message>();
        let pairing = std::sync::Arc::new(std::sync::Mutex::new(SharedPairing::default()));

        // The standing worker: registers (refused once), then stands.
        let mut first = Worker::new(bus.connect(), events.clone());
        first.pairing = Some(pairing.clone());
        first.register_agent();
        assert_eq!(count(&daemon.attempts), 1, "the agent was offered once");
        assert_eq!(count(&daemon.accepted), 0, "and refused");
        assert!(first.published, "the object is served, refusal or not");
        first.register_agent();
        assert_eq!(
            count(&daemon.attempts),
            2,
            "a refused registration is offered again, without re-publishing"
        );
        assert_eq!(count(&daemon.accepted), 1);

        // The replacement: a fresh worker, the same state. It must publish
        // the adopted `Arc` on its own connection and offer it again, and
        // the bonds it seeds are BlueZ's own — this fake lists none, so the
        // set it was handed is replaced by the read, which is the seeding
        // `register_agent` already does for a fresh state.
        let mut replacement = Worker::new(bus.connect(), events);
        replacement.restore(true, Some(pairing.clone()));
        assert!(
            replacement.published,
            "the adopted state is served here too"
        );
        assert_eq!(
            count(&daemon.attempts),
            3,
            "a replacement offers the agent its predecessor registered"
        );
        assert_eq!(count(&daemon.accepted), 2);
        assert_eq!(
            state.starts.load(Ordering::Relaxed),
            1,
            "a watching picker's discovery is restored"
        );
        assert!(replacement.discovering);
        assert!(replacement.watching);

        // And it is the same state: a bond recorded through the
        // compositor's `Arc` is the one the replacement's agent answers
        // from — the identity `Bluetooth::restore` preserves.
        let headset = path("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF");
        crate::dbus_util::lock_unpoisoned(&pairing).bond(&headset);
        assert!(crate::dbus_util::lock_unpoisoned(&pairing).authorize_service(&headset));
    }

    /// The dead pumps' coalescing bit must not silence the replacement's
    /// signals.
    ///
    /// A signal burst coalesced into a `Refresh` queued to the dead worker's
    /// channel leaves `REFRESH_PENDING` set, because nothing will ever take
    /// that command; a signal the replacement's pumps then see folds into
    /// that phantom and is never queued. Bringing the bit down on the
    /// restart path — which is what `Bluetooth::send` does before queueing
    /// the restore — is what lets the next signal queue against the
    /// replacement's own channel.
    #[test]
    fn a_stuck_refresh_bit_does_not_silence_the_replacement() {
        let (dead_commands, _dead_inbox) = mpsc::channel();
        let (commands, inbox) = mpsc::channel();
        REFRESH_PENDING.store(false, Ordering::Release);
        note_refresh(&dead_commands);
        assert!(
            REFRESH_PENDING.load(Ordering::Acquire),
            "the burst coalesced into the dead worker's channel"
        );
        // The restart brings the bit down (see `Bluetooth::send`), and the
        // replacement's first signal queues against its own channel.
        REFRESH_PENDING.store(false, Ordering::Release);
        note_refresh(&commands);
        assert!(
            matches!(inbox.try_recv(), Ok(Command::Refresh)),
            "a signal after the restart must queue a read"
        );
        assert!(
            REFRESH_PENDING.load(Ordering::Acquire),
            "the bit is set by the replacement's own signal now"
        );
        REFRESH_PENDING.store(false, Ordering::Release);
    }
}
